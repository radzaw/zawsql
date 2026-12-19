//! Writes SQL with the Claude Code command line (`claude -p`), so it runs on the user's own Claude subscription
//! login rather than an API key. Only the request, the server version and, when asked, table and column names (never
//! row data) are sent. The SQL is returned for the editor; nothing generated is ever run here.

use crate::db::Conn;
use crate::error::{Error, Result};
use crate::util::{self, contains_ignore_case, cut_utf16, plural, utf16_len};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlRequest {
    /// What the user wants.
    #[serde(default)]
    pub prompt: String,
    pub database: Option<String>,
    /// The editor's text (or selection) to change, if they chose to include it.
    pub sql: Option<String>,
    /// Send the table and column names of `database` along.
    #[serde(default = "yes")]
    pub schema: bool,
    /// A Claude Code model alias or name; empty for the CLI's default.
    pub model: Option<String>,
    /// The claude executable, empty to look it up.
    pub claude_path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TableRef {
    pub db: Option<String>,
    #[serde(default)]
    pub table: String,
}

/// "Ask Claude to explain" a failed statement or a query plan.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExplainRequest {
    /// "error" (`sql` failed with `error` / `error_code`) or "plan".
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub sql: String,
    pub database: Option<String>,
    pub error: Option<String>,
    pub error_code: Option<String>,
    /// The statement's EXPLAIN FORMAT=JSON.
    pub plan_json: Option<String>,
    /// EXPLAIN ANALYZE text.
    pub analyze_tree: Option<String>,
    /// What ZawSQL's own checks of the plan found.
    pub findings: Option<Vec<String>>,
    /// The plan's tables, whose CREATE TABLE is sent along.
    pub tables: Option<Vec<TableRef>>,
    /// For an error, send the table and column names of `database`.
    #[serde(default = "yes")]
    pub schema: bool,
    /// An optional follow-up.
    pub question: Option<String>,
    pub model: Option<String>,
    pub claude_path: Option<String>,
}

fn yes() -> bool {
    true
}

/// Larger schemas, plans and table definitions are cut off with a note, so the prompt stays a reasonable size.
const MAX_SCHEMA_CHARS: usize = 60_000;
const MAX_PLAN_CHARS: usize = 40_000;
const MAX_CREATE_CHARS: usize = 8_000;
pub const MAX_PLAN_TABLES: usize = 12;

const TIMEOUT: Duration = Duration::from_secs(3 * 60);

/// The text, unless it is missing or blank.
fn given(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.trim().is_empty())
}

// ---- finding the executable

/// The claude executable: the configured path, else the first one on PATH or in the installers' usual places.
pub fn find(configured: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = given(configured) {
        return Some(PathBuf::from(expand_variables(path.trim().trim_matches('"')).into_owned())).filter(|p| p.is_file());
    }
    let names: &[&str] = if cfg!(windows) { &["claude.exe", "claude.cmd"] } else { &["claude"] };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    dirs.retain(|d| !d.as_os_str().is_empty());
    // The native installer, the older local install and npm's global folder; a GUI app may not see the shell's PATH.
    if let Some(home) = util::home_dir() {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".claude").join("local"));
    }
    if cfg!(windows) {
        dirs.extend(std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("npm")));
    } else {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    }
    dirs.iter().flat_map(|d| names.iter().map(move |n| d.join(n))).find(|p| p.is_file())
}

/// Replaces %NAME% by the environment variable's value; unknown names stay as they are.
fn expand_variables(s: &str) -> Cow<'_, str> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new("%([^%]+)%").unwrap());
    NAME.replace_all(s, |m: &regex::Captures| std::env::var(&m[1]).unwrap_or_else(|_| m[0].to_string()))
}

/// Whether Claude Code is installed, and its version.
pub async fn status(configured: Option<&str>, ct: &CancellationToken) -> Result<Value> {
    let Some(exe) = find(configured) else { return Ok(json!({ "found": false, "path": null, "version": null })) };
    let out = execute(&exe, &["--version"], "", Duration::from_secs(20), ct).await?;
    let ok = out.code == 0;
    Ok(json!({
        "found": true,
        "path": exe.to_string_lossy(),
        "version": ok.then(|| out.stdout.trim()),
        "error": (!ok).then(|| out.stderr.trim()),
    }))
}

// ---- prompts

struct SchemaColumn {
    name: String,
    type_name: String,
    /// "PRI", "UNI", "MUL" or empty.
    key: String,
    nullable: bool,
}

struct SchemaTable {
    name: String,
    is_view: bool,
    columns: Vec<SchemaColumn>,
}

/// Foreign keys: (table, column) → the columns they point at ("customers.id").
type References = HashMap<(String, String), Vec<String>>;

/// The table and column names (with types, keys and foreign keys) of one database, as compact text, and the number of tables.
pub async fn schema(c: &mut Conn, db: &str) -> Result<(String, usize)> {
    let columns = "SELECT c.TABLE_NAME, c.COLUMN_NAME, c.COLUMN_TYPE, c.COLUMN_KEY, c.IS_NULLABLE, t.TABLE_TYPE FROM information_schema.COLUMNS c \
                   JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
                   WHERE c.TABLE_SCHEMA = @p0 ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION";
    let mut tables: Vec<SchemaTable> = vec![];
    for r in c.rows(None, columns, &[db.into()]).await? {
        let name = r.str("TABLE_NAME");
        let column = SchemaColumn {
            name: r.str("COLUMN_NAME"),
            type_name: r.str("COLUMN_TYPE"),
            key: r.str("COLUMN_KEY"),
            nullable: r.get("IS_NULLABLE") == Some("YES"),
        };
        match tables.last_mut() {
            Some(t) if t.name == name => t.columns.push(column),
            _ => tables.push(SchemaTable { name, is_view: contains_ignore_case(&r.str("TABLE_TYPE"), "view"), columns: vec![column] }),
        }
    }
    let keys = "SELECT TABLE_NAME, COLUMN_NAME, REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE \
                WHERE TABLE_SCHEMA = @p0 AND REFERENCED_TABLE_NAME IS NOT NULL";
    let mut references = References::new();
    for r in c.rows(None, keys, &[db.into()]).await? {
        let of = format!("{}.{}", r.str("REFERENCED_TABLE_NAME"), r.str("REFERENCED_COLUMN_NAME"));
        let target = if r.get("REFERENCED_TABLE_SCHEMA") == Some(db) { of } else { format!("{}.{of}", r.str("REFERENCED_TABLE_SCHEMA")) };
        references.entry((r.str("TABLE_NAME"), r.str("COLUMN_NAME"))).or_default().push(target);
    }
    Ok((format_schema(&tables, &references, MAX_SCHEMA_CHARS), tables.len()))
}

/// One line per table: `orders(id int PK, customer_id int → customers.id, note text NULL)`.
fn format_schema(tables: &[SchemaTable], references: &References, max_chars: usize) -> String {
    let mut out = String::new();
    let mut chars = 0;
    for (i, t) in tables.iter().enumerate() {
        let columns: Vec<String> = t
            .columns
            .iter()
            .map(|c| {
                let mut s = format!("{} {}", c.name, c.type_name);
                match c.key.as_str() {
                    "PRI" => s += " PK",
                    "UNI" => s += " UNIQUE",
                    _ => {}
                }
                for target in references.get(&(t.name.clone(), c.name.clone())).into_iter().flatten() {
                    s += &format!(" → {target}");
                }
                if c.nullable {
                    s += " NULL";
                }
                s
            })
            .collect();
        let line = format!("{}{}({})\n", if t.is_view { "view " } else { "" }, t.name, columns.join(", "));
        chars += utf16_len(&line);
        if chars > max_chars + 1 {
            let more = tables.len() - i;
            out += &format!("… and {more} more table{} not listed.\n", plural(more as i64));
            break;
        }
        out += &line;
    }
    out
}

fn product(server_version: &str) -> &'static str {
    if contains_ignore_case(server_version, "mariadb") { "MariaDB" } else { "MySQL" }
}

/// The server's database and schema, as both prompts describe them.
fn context(database: Option<&str>, schema: Option<&str>) -> String {
    let mut p = String::new();
    if let Some(db) = database.filter(|d| !d.is_empty()) {
        p += &format!("Current database: {db}\n");
    }
    if let Some(schema) = given(schema) {
        p += "\nSchema (table(column type …); PK = primary key, → = foreign key, NULL = nullable):\n";
        p += schema.trim_end();
        p += "\n";
    }
    p
}

/// The whole prompt sent on stdin: instructions, the server, the schema, the SQL to change and the request.
pub fn build_prompt(request: &str, server_version: &str, database: Option<&str>, schema: Option<&str>, sql: Option<&str>, read_only: bool) -> String {
    let mut p = String::from(
        "You write SQL for the ZawSQL database client. Answer with one ```sql code block holding the SQL and nothing else: \
         no explanation before or after it. Short comments inside the SQL (-- …) are fine where they help. \
         End every statement with a semicolon. Quote identifiers with backticks only where needed. \
         Use only tables and columns from the schema below; if the request needs something that isn't there, say so in a -- comment. \
         Do not use tools or read files: everything you need is in this message.\n\n",
    );
    p += &format!("Server: {} {server_version}. Write SQL this server accepts.\n", product(server_version));
    if read_only {
        p += "The connection is read-only: write only SELECT (or WITH … SELECT, SHOW, EXPLAIN) statements.\n";
    }
    p += &context(database, schema);
    if let Some(sql) = given(sql) {
        p += &format!(
            "\nThe SQL currently in the editor. Change it as requested and return the whole new version:\n```sql\n{}\n```\n",
            sql.trim_end()
        );
    }
    p + &format!("\nRequest:\n{}\n", request.trim())
}

/// The prompt for explaining a failed statement or a query plan. `creates`: names and definitions of the plan's tables.
pub fn build_explain_prompt(
    req: &ExplainRequest,
    server_version: &str,
    schema: Option<&str>,
    creates: &[(String, String)],
    read_only: bool,
) -> String {
    let is_plan = req.kind == "plan";
    let mut p = String::from(if is_plan {
        "You help a user of the ZawSQL database client understand the execution plan of a SQL statement. "
    } else {
        "You help a user of the ZawSQL database client understand why a SQL statement failed. "
    });
    p += "Answer in plain text: short paragraphs and \"- \" bullet lists, no headings, no tables, no bold. \
          Be specific to this statement and schema rather than general, and keep it under about 250 words. ";
    p += if is_plan {
        "First describe in plain words how the server runs the statement, step by step. Then say what is slow or risky and why. \
         Then give concrete improvements (indexes, rewrites, ANALYZE TABLE), the most effective first; say when the plan is already fine. \
         If you suggest SQL (an index or a rewritten statement), put it in one ```sql code block at the very end, statements ending with a semicolon. "
    } else {
        "First say in one or two sentences what the error means here, then the likely cause in this statement, then how to fix it. \
         If a corrected statement helps, put the whole corrected statement in one ```sql code block at the very end, ending with a semicolon. "
    };
    p += "Do not use tools or read files: everything you need is in this message.\n\n";
    p += &format!("Server: {} {server_version}.\n", product(server_version));
    if read_only {
        p += "The session is read-only: the user can't change data or structure through it.\n";
    }
    p += &context(req.database.as_deref(), schema);
    for (name, create) in creates {
        p += &format!("\nDefinition of {name}:\n```sql\n{}\n```\n", cut(create.trim_end(), MAX_CREATE_CHARS));
    }
    p += &format!("\nThe statement:\n```sql\n{}\n```\n", req.sql.trim());
    if is_plan {
        if let Some(plan) = given(req.plan_json.as_deref()) {
            p += &format!("\nEXPLAIN FORMAT=JSON:\n```json\n{}\n```\n", cut(plan.trim(), MAX_PLAN_CHARS));
        }
        if let Some(tree) = given(req.analyze_tree.as_deref()) {
            p += &format!("\nEXPLAIN ANALYZE (it ran; actual rows and times):\n```\n{}\n```\n", cut(tree.trim(), MAX_PLAN_CHARS));
        }
        if let Some(findings) = req.findings.as_ref().filter(|f| !f.is_empty()) {
            p += "\nZawSQL's own checks flagged:\n";
            for f in findings.iter().take(20) {
                p += &format!("- {f}\n");
            }
        }
    } else {
        let code = req.error_code.as_deref().filter(|c| !c.is_empty()).map(|c| format!("error {c}: ")).unwrap_or_default();
        p += &format!("\nThe server answered: {code}{}\n", req.error.as_deref().unwrap_or_default().trim());
    }
    if let Some(question) = given(req.question.as_deref()) {
        p += &format!("\nThe user also asks:\n{}\n", question.trim());
    }
    p
}

fn cut(s: &str, max: usize) -> Cow<'_, str> {
    let start = cut_utf16(s, max);
    if start.len() < s.len() { format!("{start}\n… (cut off)").into() } else { s.into() }
}

// ---- answers

/// The answer's code blocks that aren't empty: their language (lower case) and contents.
fn code_blocks(answer: &str) -> Vec<(String, String)> {
    static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)```[ \t]*([A-Za-z]*)[^\n]*\n(.*?)```").unwrap());
    let blocks = FENCE.captures_iter(answer).map(|m| (m[1].to_lowercase(), m[2].trim().to_string()));
    blocks.filter(|(_, body)| !body.is_empty()).collect()
}

/// Only the contents of sql code blocks (a suggested fix or index), or `None` when the answer has none.
fn suggested_sql(answer: &str) -> Option<String> {
    let blocks: Vec<String> =
        code_blocks(answer).into_iter().filter(|(language, _)| matches!(language.as_str(), "sql" | "mysql")).map(|(_, body)| body).collect();
    (!blocks.is_empty()).then(|| blocks.join("\n\n"))
}

/// The SQL in Claude's answer: the contents of its code blocks (sql ones first), else the whole text.
fn extract_sql(answer: &str) -> String {
    suggested_sql(answer).unwrap_or_else(|| {
        let blocks: Vec<String> = code_blocks(answer).into_iter().map(|(_, body)| body).collect();
        if blocks.is_empty() { answer.trim().to_string() } else { blocks.join("\n\n") }
    })
}

/// What Claude Code answered, with the cost and duration it reports.
#[derive(Debug)]
struct Answer {
    text: String,
    cost_usd: Option<f64>,
    duration_ms: Option<i64>,
}

impl Answer {
    fn with_sql(self, sql: Option<String>) -> Value {
        json!({ "sql": sql, "answer": self.text, "costUsd": self.cost_usd, "durationMs": self.duration_ms })
    }
}

/// Asks Claude Code for SQL. Returns the SQL, the full answer and what it cost (as the CLI reports it).
pub async fn ask(req: &SqlRequest, prompt: &str, ct: &CancellationToken) -> Result<Value> {
    let a = run_prompt(req.model.as_deref(), req.claude_path.as_deref(), prompt, ct).await?;
    let sql = extract_sql(&a.text);
    Ok(a.with_sql(Some(sql)))
}

/// Asks Claude Code to explain; the answer is text, plus the SQL it suggests (if any) to put into the editor.
pub async fn explain(req: &ExplainRequest, prompt: &str, ct: &CancellationToken) -> Result<Value> {
    let a = run_prompt(req.model.as_deref(), req.claude_path.as_deref(), prompt, ct).await?;
    let sql = suggested_sql(&a.text);
    Ok(a.with_sql(sql))
}

async fn run_prompt(model: Option<&str>, claude_path: Option<&str>, prompt: &str, ct: &CancellationToken) -> Result<Answer> {
    static MODEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._\-\[\]]{1,80}$").unwrap());
    let model = model.filter(|m| !m.is_empty());
    if model.is_some_and(|m| !MODEL.is_match(m)) {
        return Err(Error::api("The Claude model name isn't valid."));
    }
    let exe = find(claude_path).ok_or_else(|| match given(claude_path) {
        None => Error::api(
            "Claude Code isn't installed, or ZawSQL can't find it. Install it (https://claude.com/claude-code), sign in once by running \"claude\" in a terminal, or set its path in Preferences.",
        ),
        Some(path) => Error::api(format!("Claude Code wasn't found at \"{path}\". Check the path in Preferences.")),
    })?;
    // No tools: the answer comes from the prompt alone, and nothing is read or run on this machine.
    let mut args = vec!["-p", "--output-format", "json", "--tools", ""];
    if let Some(m) = model {
        args.extend(["--model", m]);
    }
    parse_answer(&execute(&exe, &args, prompt, TIMEOUT, ct).await?)
}

/// Reads `--output-format json` output: {"type":"result","is_error":…,"result":"…","total_cost_usd":…}.
fn parse_answer(out: &Output) -> Result<Answer> {
    // The JSON result is the last line that parses; anything printed before it is ignored.
    let root = out.stdout.lines().rev().map(str::trim).filter(|l| l.starts_with('{')).find_map(|l| serde_json::from_str::<Value>(l).ok());
    let Some((root, result)) = root.as_ref().and_then(|r| Some((r, r.get("result")?))) else {
        let code = if out.code != 0 { format!(" (exit code {})", out.code) } else { String::new() };
        let message = given(Some(&out.stderr)).unwrap_or(&out.stdout).trim();
        return Err(Error::api(format!("Claude Code failed{code}: {}", if message.is_empty() { "no answer".into() } else { shorten(message) })));
    };
    let text = result.as_str().map_or_else(|| result.to_string(), str::to_string);
    if out.code != 0 || root["is_error"] == true {
        let message = shorten(if text.is_empty() { out.stderr.trim() } else { &text });
        let about_login = ["login", "log in", "API key", "authenticat"].iter().any(|s| contains_ignore_case(&format!("{text}{}", out.stderr), s));
        let hint = if about_login { " Run \"claude\" in a terminal once and sign in with your Claude account." } else { "" };
        return Err(Error::api(format!("Claude Code: {message}{hint}")));
    }
    Ok(Answer { text, cost_usd: root["total_cost_usd"].as_f64(), duration_ms: root["duration_ms"].as_i64() })
}

fn shorten(s: &str) -> Cow<'_, str> {
    let start = cut_utf16(s, 600);
    if start.len() < s.len() { format!("{start}…").into() } else { s.into() }
}

// ---- the process

#[derive(Debug)]
struct Output {
    code: i32,
    stdout: String,
    stderr: String,
}

/// An empty folder to run in, so no project's CLAUDE.md or settings are picked up. The name is fixed because Claude
/// Code remembers the folders it ran in; on a shared /tmp it must not be one that somebody else prepared.
fn working_folder() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join("zawsql-claude");
    #[cfg(windows)]
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        unsafe extern "C" {
            safe fn geteuid() -> u32; // always succeeds
        }
        if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(&dir)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(e.into());
        }
        let found = std::fs::symlink_metadata(&dir)?;
        if !found.is_dir() || found.uid() != geteuid() {
            return Err(Error::api(format!("Claude Code can't be started: {} belongs to another user.", dir.display())));
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// Runs the program with `input` on stdin until it ends, the time limit is reached or the request is cancelled.
async fn execute(exe: &Path, args: &[&str], input: &str, limit: Duration, ct: &CancellationToken) -> Result<Output> {
    let failed = |e: std::io::Error| Error::api(format!("Claude Code couldn't be started ({}): {e}", exe.display()));
    // An absolute path: a relative one would be looked up from the working folder.
    let mut command = Command::new(std::path::absolute(exe).map_err(failed)?);
    command
        .args(args)
        .current_dir(working_folder()?)
        // With an API key in the environment the CLI would bill that key; the point here is the subscription login.
        .env_remove("ANTHROPIC_API_KEY")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    #[cfg(unix)]
    command.process_group(0); // so that the programs it starts can be ended with it
    let mut child = command.spawn().map_err(failed)?;

    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let write = async {
        if let Some(mut stdin) = stdin {
            // A program that ends without reading its input says why in its output.
            let _ = stdin.write_all(input.as_bytes()).await;
        }
    };
    let work = async { tokio::join!(write, read_all(stdout), read_all(stderr), child.wait()) };
    let end = tokio::select! {
        r = tokio::time::timeout(limit, work) => r.map_err(|_| Error::api(format!("Claude Code didn't answer within {}.", duration(limit)))),
        _ = ct.cancelled() => Err(Error::Cancelled),
    };
    let end = end.and_then(|((), stdout, stderr, status)| Ok((stdout?, stderr?, status?)).map_err(stopped));
    match end {
        Ok((stdout, stderr, status)) => Ok(Output { code: exit_code(status), stdout, stderr }),
        Err(e) => {
            kill_tree(&mut child).await;
            Err(e)
        }
    }
}

fn stopped(e: std::io::Error) -> Error {
    Error::api(format!("Claude Code stopped unexpectedly: {e}"))
}

fn duration(d: Duration) -> String {
    match d.as_secs() {
        s @ ..60 => format!("{s} seconds"),
        s => format!("{} minutes", s / 60),
    }
}

async fn read_all(pipe: Option<impl AsyncReadExt + Unpin>) -> std::io::Result<String> {
    let mut bytes = vec![];
    if let Some(mut p) = pipe {
        p.read_to_end(&mut bytes).await?;
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(-1)
}

/// Ends the program and the ones it started (claude.cmd runs node, for example).
async fn kill_tree(child: &mut Child) {
    let Some(id) = child.id() else { return }; // it has ended already
    #[cfg(unix)]
    {
        unsafe extern "C" {
            safe fn kill(pid: i32, signal: i32) -> i32; // no pointers involved; failing is fine
        }
        const SIGKILL: i32 = 9;
        if let Ok(group) = i32::try_from(id) {
            kill(-group, SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        // Before the program itself is killed: the others are found through it.
        let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let mut taskkill = Command::new(system.join("System32").join("taskkill.exe"));
        taskkill.args(["/F", "/T", "/PID", &id.to_string()]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        taskkill.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let _ = tokio::time::timeout(Duration::from_secs(10), taskkill.status()).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), child.kill()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, type_name: &str, key: &str, nullable: bool) -> SchemaColumn {
        SchemaColumn { name: name.into(), type_name: type_name.into(), key: key.into(), nullable }
    }

    fn table(name: &str, is_view: bool, columns: Vec<SchemaColumn>) -> SchemaTable {
        SchemaTable { name: name.into(), is_view, columns }
    }

    #[test]
    fn schema_lists_each_table_with_types_keys_and_references() {
        let tables = [
            table("customers", false, vec![column("id", "int", "PRI", false), column("email", "varchar(200)", "UNI", false)]),
            table(
                "orders",
                false,
                vec![column("id", "int", "PRI", false), column("customer_id", "int", "MUL", false), column("note", "text", "", true)],
            ),
            table("v_totals", true, vec![column("total", "decimal(10,2)", "", true)]),
        ];
        let references = References::from([(("orders".into(), "customer_id".into()), vec!["customers.id".into()])]);
        assert_eq!(
            format_schema(&tables, &references, MAX_SCHEMA_CHARS),
            "customers(id int PK, email varchar(200) UNIQUE)\n\
             orders(id int PK, customer_id int → customers.id, note text NULL)\n\
             view v_totals(total decimal(10,2) NULL)\n"
        );
    }

    #[test]
    fn a_large_schema_is_cut_off_with_a_note() {
        let tables: Vec<_> = (1..=50).map(|i| table(&format!("table_{i:02}"), false, vec![column("id", "int", "PRI", false)])).collect();
        let text = format_schema(&tables, &References::new(), 100);
        assert!(text.len() < 160);
        assert!(text.starts_with("table_01(id int PK)\n"));
        assert!(text.ends_with("more tables not listed.\n"));
    }

    #[test]
    fn prompt_carries_server_schema_editor_sql_and_request() {
        let p = build_prompt("  top 10 customers  ", "10.11.6-MariaDB", Some("shop"), Some("customers(id int PK)\n"), Some("SELECT 1"), true);
        for part in ["Server: MariaDB 10.11.6-MariaDB", "read-only", "Current database: shop", "customers(id int PK)", "```sql\nSELECT 1\n```"] {
            assert!(p.contains(part), "{part}");
        }
        assert!(p.ends_with("Request:\ntop 10 customers\n"));
    }

    #[test]
    fn prompt_without_schema_or_sql_leaves_those_parts_out() {
        let p = build_prompt("count users", "8.4.3", None, None, Some("  "), false);
        assert!(p.contains("Server: MySQL 8.4.3"));
        for part in ["Schema (", "currently in the editor", "read-only"] {
            assert!(!p.contains(part), "{part}");
        }
    }

    #[test]
    fn sql_is_taken_from_the_code_blocks() {
        for (answer, sql) in [
            ("```sql\nSELECT 1;\n```", "SELECT 1;"),
            ("Here you go:\n\n```sql\nSELECT 1;\n```\nThis selects one.", "SELECT 1;"),
            ("```\nSELECT 2;\n```", "SELECT 2;"),
            ("```text\nnote\n```\n```sql\nSELECT 3;\n```", "SELECT 3;"),
            ("```sql\nSELECT 1;\n```\n```sql\nSELECT 2;\n```", "SELECT 1;\n\nSELECT 2;"),
            ("  SELECT 4;  ", "SELECT 4;"),
        ] {
            assert_eq!(extract_sql(answer), sql);
        }
    }

    #[test]
    fn only_sql_code_blocks_count_as_suggested_sql() {
        assert_eq!(suggested_sql("The column is misspelt. Use `name` instead."), None);
        assert_eq!(suggested_sql("```json\n{}\n```"), None);
        let two = "Fix:\n```sql\nSELECT name FROM t;\n```\nand\n```mysql\nCREATE INDEX i ON t (a);\n```";
        assert_eq!(suggested_sql(two).as_deref(), Some("SELECT name FROM t;\n\nCREATE INDEX i ON t (a);"));
    }

    fn parse(code: i32, stdout: &str, stderr: &str) -> Result<Answer> {
        parse_answer(&Output { code, stdout: stdout.into(), stderr: stderr.into() })
    }

    #[test]
    fn result_json_gives_the_sql() {
        let stdout = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":2100,"result":"```sql\nSELECT * FROM t;\n```","total_cost_usd":0.01}"#;
        let a = parse(0, &format!("some banner\n{stdout}\n"), "").unwrap();
        assert_eq!((extract_sql(&a.text).as_str(), a.duration_ms, a.cost_usd), ("SELECT * FROM t;", Some(2100), Some(0.01)));
    }

    #[test]
    fn an_error_result_suggests_signing_in() {
        let stdout = r#"{"type":"result","is_error":true,"result":"Invalid API key · Please run /login"}"#;
        let e = parse(1, stdout, "").unwrap_err().to_string();
        assert!(e.contains("Invalid API key") && e.contains("sign in"), "{e}");
    }

    #[test]
    fn output_without_a_result_reports_stderr() {
        let e = parse(1, "", "error: unknown option '--tools'").unwrap_err().to_string();
        assert!(e.contains("exit code 1") && e.contains("unknown option"), "{e}");
        assert_eq!(parse(0, "", "").unwrap_err().to_string(), "Claude Code failed: no answer");
    }

    fn explain_request(v: Value) -> ExplainRequest {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn explaining_an_error_sends_the_statement_the_error_and_the_schema() {
        let req = explain_request(json!({"kind": "error", "sql": "SELECT nam FROM customers;", "database": "shop",
                                         "error": "Unknown column 'nam' in 'field list'", "errorCode": "1054"}));
        let p = build_explain_prompt(&req, "8.4.3", Some("customers(id int PK, name varchar(100))\n"), &[], false);
        for part in [
            "why a SQL statement failed",
            "Server: MySQL 8.4.3",
            "customers(id int PK, name varchar(100))",
            "SELECT nam FROM customers;",
            "error 1054: Unknown column 'nam'",
        ] {
            assert!(p.contains(part), "{part}");
        }
        assert!(!p.contains("EXPLAIN FORMAT=JSON") && !p.contains("read-only"));
    }

    #[test]
    fn explaining_a_plan_sends_the_plans_findings_and_table_definitions() {
        let mut req = explain_request(json!({"kind": "plan", "sql": "SELECT * FROM orders WHERE total > 5", "database": "shop",
            "planJson": "{\"query_block\":{}}", "analyzeTree": "-> Filter (actual rows=3)",
            "findings": ["orders: full table scan"], "question": "Would an index help?"}));
        let creates = [("shop.orders".to_string(), "CREATE TABLE `orders` (`id` int)".to_string())];
        let p = build_explain_prompt(&req, "10.11.6-MariaDB", None, &creates, true);
        for part in [
            "execution plan",
            "Server: MariaDB",
            "Definition of shop.orders:",
            "CREATE TABLE `orders`",
            "{\"query_block\":{}}",
            "-> Filter (actual rows=3)",
            "- orders: full table scan",
            "Would an index help?",
            "read-only",
        ] {
            assert!(p.contains(part), "{part}");
        }
        // A huge plan is cut off.
        req.plan_json = Some("x".repeat(MAX_PLAN_CHARS + 500));
        let big = build_explain_prompt(&req, "8.0.36", None, &[], false);
        assert!(big.contains("… (cut off)") && big.len() < MAX_PLAN_CHARS + 5000);
    }

    #[test]
    fn a_configured_path_that_does_not_exist_is_not_found() {
        let path = std::env::temp_dir().join(util::new_id()).join("claude.exe");
        assert_eq!(find(path.to_str()), None);
    }

    #[test]
    fn variables_in_a_configured_path_are_expanded() {
        let path = std::env::var("PATH").unwrap();
        assert_eq!(expand_variables("%PATH%/x%NO_SUCH_VARIABLE%100%"), format!("{path}/x%NO_SUCH_VARIABLE%100%"));
    }

    /// Runs a shell script in place of claude.
    #[cfg(unix)]
    async fn fake(script: &str, limit: Duration, ct: &CancellationToken) -> Result<Output> {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("zawsql-test-{}", util::new_id()));
        // Written by another process: a file this one has just written may count as busy while other tests start programs.
        let quoted = script.replace('\'', r"'\''");
        let write = format!("printf '#!/bin/sh\n%s\n' '{quoted}' > {}", path.display());
        assert!(std::process::Command::new("sh").args(["-c", &write]).status().unwrap().success());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let out = execute(&path, &["-p", "--tools", ""], "the prompt", limit, ct).await;
        std::fs::remove_file(path).unwrap();
        out
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_in_an_empty_folder_with_the_prompt_on_stdin() {
        let script = r#"echo "$#:$3:$(cat):$(pwd):$(ls -A | wc -l | tr -d ' '):$CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"; echo oops >&2; exit 3"#;
        let out = fake(script, TIMEOUT, &CancellationToken::new()).await.unwrap();
        assert!(out.stdout.starts_with("3::the prompt:") && out.stdout.trim().ends_with("/zawsql-claude:0:1"), "{}", out.stdout);
        assert_eq!((out.code, out.stderr.as_str()), (3, "oops\n"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_program_and_what_it_started_are_ended_on_timeout_and_cancellation() {
        let marker = std::env::temp_dir().join(format!("zawsql-test-{}", util::new_id()));
        let script = format!("(sleep 1; touch {}) & sleep 30", marker.display());
        let e = fake(&script, Duration::from_millis(300), &CancellationToken::new()).await.unwrap_err();
        assert!(e.to_string().contains("didn't answer within"), "{e}");
        let ct = CancellationToken::new();
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            ct.cancel();
        };
        let (r, ()) = tokio::join!(fake(&script, TIMEOUT, &ct), cancel);
        assert!(matches!(r, Err(Error::Cancelled)));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!marker.exists());
    }
}
