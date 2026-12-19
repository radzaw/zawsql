//! The user manager: accounts, their privileges parsed from SHOW GRANTS, and running the account statements the UI
//! builds.

use crate::db::{Conn, RowMap};
use crate::error::{Error, Result};
use crate::sqllog::SqlLog;
use crate::values::quote;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Stands for the password in the statements of an [`ApplyRequest`].
const PASSWORD_TOKEN: &str = "{{PASSWORD}}";

/// One privilege target of an account: global, database, table, column or routine.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct GrantObject {
    /// "global", "db", "table", "column" or "routine".
    level: &'static str,
    db: Option<String>,
    table: Option<String>,
    column: Option<String>,
    /// PROCEDURE or FUNCTION for routine grants.
    routine_type: Option<&'static str>,
    privs: Vec<String>,
    /// The grant said ALL [PRIVILEGES]; the UI expands it to the level's privileges.
    all: bool,
    grant_option: bool,
}

impl GrantObject {
    fn same_target(&self, o: &GrantObject) -> bool {
        (self.level, &self.db, &self.table, &self.column, self.routine_type) == (o.level, &o.db, &o.table, &o.column, o.routine_type)
    }

    fn add(&mut self, privilege: String) {
        if !self.privs.contains(&privilege) {
            self.privs.push(privilege);
        }
    }
}

/// An account's privileges and roles.
#[derive(Debug, Default, Serialize)]
struct Grants {
    grants: Vec<GrantObject>,
    roles: Vec<String>,
    /// Grant lines the editor doesn't model (e.g. PROXY); shown read-only.
    other: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserDetail {
    user: String,
    host: String,
    plugin: Option<String>,
    locked: bool,
    password_expired: bool,
    limits: IndexMap<&'static str, i64>,
    #[serde(flatten)]
    grants: Grants,
}

const LIMIT_COLUMNS: &[(&str, &str)] = &[
    ("maxQueries", "max_questions"),
    ("maxUpdates", "max_updates"),
    ("maxConnections", "max_connections"),
    ("maxUserConnections", "max_user_connections"),
];

fn yes(r: &RowMap, column: &str) -> bool {
    r.get(column) == Some("Y")
}

pub async fn list(c: &mut Conn, log: &SqlLog) -> Result<Vec<Value>> {
    let rows = c.rows(Some(log), "SELECT * FROM mysql.user ORDER BY User, Host", &[]).await?;
    let account = |r: &RowMap| {
        json!({
            "user": r.str("User"),
            "host": r.str("Host"),
            "plugin": r.get("plugin"),
            "locked": yes(r, "account_locked"),
            "expired": yes(r, "password_expired"),
        })
    };
    Ok(rows.iter().map(account).collect())
}

pub async fn load(c: &mut Conn, log: &SqlLog, user: &str, host: &str) -> Result<UserDetail> {
    let rows = c.rows(Some(log), "SELECT * FROM mysql.user WHERE User = @p0 AND Host = @p1", &[user.into(), host.into()]).await?;
    let row = rows.first().ok_or_else(|| Error::api(format!("Account {user}@{host} was not found.")))?;
    let lines = c.column(Some(log), &format!("SHOW GRANTS FOR {}@{}", quote(user, false), quote(host, false)), &[]).await?;
    Ok(UserDetail {
        user: user.into(),
        host: host.into(),
        plugin: row.opt("plugin"),
        locked: yes(row, "account_locked"),
        password_expired: yes(row, "password_expired"),
        limits: LIMIT_COLUMNS.iter().map(|(key, column)| (*key, row.num(column).unwrap_or(0))).collect(),
        grants: Grants::parse(&lines),
    })
}

impl Grants {
    /// Parses SHOW GRANTS output (MySQL and MariaDB) into grant objects, roles and unsupported lines.
    fn parse<S: AsRef<str>>(lines: &[S]) -> Grants {
        let mut g = Grants::default();
        for line in lines {
            let line = line.as_ref();
            if g.parse_line(line).is_none() {
                g.other.push(line.to_string());
            }
        }
        // A table line that only carried column privileges leaves an empty table object behind.
        g.grants.retain(|g| g.level != "table" || !g.privs.is_empty() || g.all || g.grant_option);
        g
    }

    /// `None` when the editor doesn't model this line.
    fn parse_line(&mut self, line: &str) -> Option<()> {
        let rest = strip_keyword(line, "GRANT ")?;
        let to = find_top_level(rest, " TO ");
        let on = find_top_level(rest, " ON ").filter(|on| to.is_none_or(|to| *on < to));
        let Some(on) = on else {
            // Role grant: GRANT `role`@`%`, `r2` TO `user`@`host`
            let to = to.filter(|to| *to > 0)?;
            self.roles.extend(split_top_level(&rest[..to], ',').into_iter().map(str::to_string));
            return Some(());
        };
        let privileges = rest[..on].trim();
        if strip_keyword(privileges, "PROXY").is_some() {
            return None;
        }

        let after = &rest[on + " ON ".len()..];
        let (target, account) = after.split_at(find_top_level(after, " TO ").unwrap_or(after.len()));
        let target = parse_target(target.trim());
        self.object(target.clone()).grant_option |= account.to_uppercase().contains("WITH GRANT OPTION");

        for privilege in split_top_level(privileges, ',') {
            let (name, columns) = match privilege.split_once('(') {
                Some((name, rest)) => (name, Some(rest.rsplit_once(')').map_or(rest, |(columns, _)| columns))),
                None => (privilege, None),
            };
            let name = name.trim().to_uppercase();
            match (name.as_str(), columns) {
                ("USAGE", _) => {}
                ("ALL" | "ALL PRIVILEGES", _) => self.object(target.clone()).all = true,
                (_, Some(columns)) if target.level == "table" => {
                    for column in split_top_level(columns, ',') {
                        self.object(GrantObject { level: "column", column: Some(unquote(column)), ..target.clone() }).add(name.clone());
                    }
                }
                _ => self.object(target.clone()).add(name),
            }
        }
        Some(())
    }

    /// The entry with the same target as `o`, which is added when there is none.
    fn object(&mut self, o: GrantObject) -> &mut GrantObject {
        let i = self.grants.iter().position(|g| g.same_target(&o)).unwrap_or_else(|| {
            self.grants.push(o);
            self.grants.len() - 1
        });
        &mut self.grants[i]
    }
}

/// What a grant is ON: *.*, `db`.*, [TABLE] `db`.`table`, or PROCEDURE / FUNCTION `db`.`name`.
fn parse_target(mut target: &str) -> GrantObject {
    let mut routine_type = None;
    for (keyword, routine) in [("PROCEDURE ", Some("PROCEDURE")), ("FUNCTION ", Some("FUNCTION")), ("TABLE ", None)] {
        if let Some(rest) = strip_keyword(target, keyword) {
            target = rest.trim();
            routine_type = routine;
        }
    }
    let mut parts = split_top_level(target, '.').into_iter().map(unquote);
    let mut part = || parts.next().filter(|p| p != "*");
    let (db, table) = (part(), part());
    let level = match (&db, &table) {
        (None, None) => "global",
        (_, None) => "db",
        _ if routine_type.is_some() => "routine",
        _ => "table",
    };
    GrantObject { level, db, routine_type: routine_type.filter(|_| table.is_some()), table, ..Default::default() }
}

#[derive(Deserialize)]
pub struct ApplyRequest {
    /// With [`PASSWORD_TOKEN`] in place of the password.
    statements: Vec<String>,
    password: Option<String>,
}

/// Executes account statements; the password is substituted for the token and never logged.
pub async fn apply(c: &mut Conn, log: &SqlLog, r: &ApplyRequest) -> Result<Value> {
    // A backslash in the password must reach the server as typed, whatever the session's sql_mode.
    let password = r.password.as_deref().map(|p| (p, quote(p, c.no_backslash_escapes())));
    for (i, statement) in r.statements.iter().enumerate() {
        let sql = match &password {
            Some((_, literal)) => statement.replace(PASSWORD_TOKEN, literal),
            None if statement.contains(PASSWORD_TOKEN) => return Err(Error::api("A password is required.")),
            None => statement.clone(),
        };
        let line = log.add(statement.replace(PASSWORD_TOKEN, "'***'"));
        match c.exec(None, &sql, &[]).await {
            Ok(_) => log.finish(line),
            Err(Error::Db { code, mut message }) => {
                // A syntax error quotes the statement text near the problem, which can be the password.
                if let Some((plain, literal)) = password.as_ref().filter(|(p, _)| !p.is_empty()) {
                    let escaped = literal.strip_prefix('\'').and_then(|l| l.strip_suffix('\'')).unwrap_or(literal);
                    message = message.replace(escaped, "***").replace(plain, "***");
                }
                log.add(format!("/* SQL Error ({code}): {message} */"));
                return Ok(json!({ "executed": i, "error": { "statement": i, "message": message, "code": code } }));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(json!({ "executed": r.statements.len(), "error": null }))
}

// ---- lexical helpers (respect quotes, backticks and parentheses) ----

/// The text after `keyword` (ASCII, case ignored) at the start of `s`.
fn strip_keyword<'a>(s: &'a str, keyword: &str) -> Option<&'a str> {
    let (head, tail) = s.split_at_checked(keyword.len())?;
    head.eq_ignore_ascii_case(keyword).then_some(tail)
}

/// The characters outside quotes and parentheses, with their byte positions.
fn top_level(s: &str) -> impl Iterator<Item = (usize, char)> {
    let mut depth = 0;
    let mut quoted = None;
    let mut escaped = false;
    s.char_indices().filter(move |(_, ch)| {
        if let Some(q) = quoted {
            if escaped {
                escaped = false;
            } else if *ch == '\\' && q != '`' {
                escaped = true;
            } else if *ch == q {
                quoted = None;
            }
            return false;
        }
        match ch {
            '`' | '\'' | '"' => quoted = Some(*ch),
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => return depth == 0,
        }
        false
    })
}

/// The byte position of `token` (ASCII, case ignored).
fn find_top_level(s: &str, token: &str) -> Option<usize> {
    top_level(s).map(|(i, _)| i).find(|i| strip_keyword(&s[*i..], token).is_some())
}

/// The trimmed parts; an empty last one is left out.
fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut parts = vec![];
    let mut start = 0;
    for (end, _) in top_level(s).filter(|(_, ch)| *ch == sep) {
        parts.push(s[start..end].trim());
        start = end + sep.len_utf8();
    }
    parts.extend(Some(s[start..].trim()).filter(|last| !last.is_empty()));
    parts
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    let inside = |q: char| s.strip_prefix(q)?.strip_suffix(q);
    if let Some(name) = inside('`') {
        return name.replace("``", "`");
    }
    match inside('\'').or_else(|| inside('"')) {
        Some(text) => text.replace(r"\'", "'").replace("''", "'"),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The only entry with this target ("" = none).
    fn find<'a>(g: &'a Grants, level: &str, db: &str, table: &str, column: &str) -> &'a GrantObject {
        let is = |v: &Option<String>, s: &str| v.as_deref().unwrap_or_default() == s;
        let found: Vec<_> = g.grants.iter().filter(|g| g.level == level && is(&g.db, db) && is(&g.table, table) && is(&g.column, column)).collect();
        assert_eq!(found.len(), 1, "{level} {db} {table} {column}: {g:?}");
        found[0]
    }

    #[test]
    fn parses_mysql_grant_levels() {
        let g = Grants::parse(&[
            "GRANT USAGE ON *.* TO `app`@`%`",
            "GRANT BACKUP_ADMIN,AUDIT_ADMIN ON *.* TO `app`@`%`",
            "GRANT SELECT, INSERT ON `shop`.* TO `app`@`%`",
            "GRANT SELECT ON `other`.* TO `app`@`%` WITH GRANT OPTION",
            "GRANT SELECT (`id`), UPDATE (`name`, `email`) ON `shop`.`customers` TO `app`@`%`",
            "GRANT DELETE ON `shop`.`logs` TO `app`@`%`",
            "GRANT EXECUTE ON PROCEDURE `shop`.`top_customers` TO `app`@`%`",
            "GRANT `reader`@`%` TO `app`@`%`",
        ]);
        assert_eq!(find(&g, "global", "", "", "").privs, ["BACKUP_ADMIN", "AUDIT_ADMIN"]);
        assert_eq!(find(&g, "db", "shop", "", "").privs, ["SELECT", "INSERT"]);
        assert!(find(&g, "db", "other", "", "").grant_option);
        assert_eq!(find(&g, "column", "shop", "customers", "id").privs, ["SELECT"]);
        assert_eq!(find(&g, "column", "shop", "customers", "email").privs, ["UPDATE"]);
        assert!(!g.grants.iter().any(|g| g.level == "table" && g.table.as_deref() == Some("customers")));
        assert_eq!(find(&g, "table", "shop", "logs", "").privs, ["DELETE"]);
        let routine = find(&g, "routine", "shop", "top_customers", "");
        assert_eq!(routine.routine_type, Some("PROCEDURE"));
        assert_eq!(routine.privs, ["EXECUTE"]);
        assert_eq!(g.roles, ["`reader`@`%`"]);
        assert!(g.other.is_empty());
    }

    #[test]
    fn parses_mariadb_specifics() {
        let g = Grants::parse(&[
            "GRANT ALL PRIVILEGES ON *.* TO `root`@`localhost` IDENTIFIED VIA mysql_native_password USING '*ABC' OR unix_socket WITH GRANT OPTION",
            "GRANT USAGE ON *.* TO `u`@`%` IDENTIFIED BY PASSWORD '*94BDCEBE19083CE2A1F959FD02F964C7AF4CFC29'",
            r"GRANT SELECT ON `my\_db`.* TO `u`@`%`",
            "GRANT `reader` TO `u`@`%`",
            "GRANT PROXY ON ''@'%' TO 'root'@'localhost' WITH GRANT OPTION",
            "SET DEFAULT ROLE `reader` FOR `u`@`%`",
        ]);
        let global = find(&g, "global", "", "", "");
        assert!(global.all && global.grant_option);
        assert_eq!(find(&g, "db", r"my\_db", "", "").privs, ["SELECT"]);
        assert_eq!(g.roles, ["`reader`"]);
        assert_eq!(g.other.len(), 2); // PROXY and SET DEFAULT ROLE are shown read-only
    }

    #[test]
    fn quoted_names_with_special_characters() {
        let g = Grants::parse(&["GRANT SELECT ON `we``ird.db`.`t a` TO 'o''brien'@'10.%'", "GRANT INSERT (`ü)x`) ON `é`.`ß TO ` TO `ž`@`%`"]);
        assert_eq!(find(&g, "table", "we`ird.db", "t a", "").privs, ["SELECT"]);
        assert_eq!(find(&g, "column", "é", "ß TO ", "ü)x").privs, ["INSERT"]);
    }
}
