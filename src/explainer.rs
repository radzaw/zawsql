//! Visual EXPLAIN: the JSON plan (parsed in the UI), the classic tabular EXPLAIN and the optimizer's notes for one
//! statement. With `analyze`, the statement is executed to measure it (ANALYZE FORMAT=JSON on MariaDB, EXPLAIN ANALYZE
//! on MySQL 8.0.18+), so that is offered for read-only statements only.

use crate::db::Conn;
use crate::error::{Error, Result};
use crate::read_only_guard;
use crate::sqllog::SqlLog;
use crate::values::ResultSet;
use regex::Regex;
use serde::Serialize;
use std::sync::LazyLock;

/// The statement itself: comments, a trailing ";" and an EXPLAIN / ANALYZE prefix removed.
pub fn statement(sql: &str) -> String {
    static LEADING_COMMENTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^(?:\s|/\*(?:\*/|[^!].*?\*/)|--[^\n]*\n|#[^\n]*\n)*").unwrap());
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        let format = r"FORMAT\s*=\s*\w+";
        let explain = format!(r"(?:EXPLAIN|DESCRIBE|DESC)(?:\s+(?:EXTENDED|PARTITIONS|ANALYZE|{format}))*");
        Regex::new(&format!(r"(?i)^(?:{explain}|ANALYZE(?:\s+{format})?)\s+")).unwrap()
    });
    let s = LEADING_COMMENTS.replace(sql, "");
    PREFIX.replace(s.trim().trim_end_matches(';').trim_end(), "").into_owned()
}

pub fn is_explainable(stmt: &str) -> bool {
    static EXPLAINABLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^\(*\s*(SELECT|WITH|INSERT|UPDATE|DELETE|REPLACE|TABLE|VALUES)\b").unwrap());
    EXPLAINABLE.is_match(stmt)
}

/// ANALYZE executes the statement: only plain reads qualify.
pub fn can_analyze(stmt: &str) -> bool {
    static READ: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\(*\s*(SELECT|WITH|TABLE|VALUES)\b").unwrap());
    READ.is_match(stmt) && read_only_guard::check(stmt).is_none()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Explanation {
    server: &'static str,
    statement: String,
    database: String,
    json: Option<String>,
    table: ResultSet,
    notes: Vec<Note>,
    analyzed: bool,
    /// EXPLAIN ANALYZE's text (MySQL).
    analyze_tree: Option<String>,
    can_analyze: bool,
}

#[derive(Serialize)]
struct Note {
    level: Option<String>,
    code: Option<String>,
    message: Option<String>,
}

pub async fn explain(c: &mut Conn, log: &SqlLog, sql: &str, analyze: bool) -> Result<Explanation> {
    let stmt = statement(sql);
    if stmt.is_empty() {
        return Err(Error::api("There is no statement to explain."));
    }
    // "EXPLAIN SELECT 1; DROP TABLE t" would run the DROP.
    if read_only_guard::has_several_statements(&stmt) {
        return Err(Error::api("Select a single statement to explain."));
    }
    if !is_explainable(&stmt) {
        return Err(Error::api("Only SELECT, INSERT, UPDATE, DELETE, REPLACE and TABLE statements can be explained."));
    }
    if analyze && !can_analyze(&stmt) {
        return Err(Error::api("Analyze runs the statement to measure it, so it is only available for SELECT statements."));
    }
    read_plan(c, log, stmt, analyze).await.map_err(|e| match e.db_code() {
        // ER_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION
        Some(1792) => Error::api(
            "This session is read-only, and the server refuses to explain data changes in a read-only transaction. SELECT statements can be explained.",
        ),
        _ => e,
    })
}

async fn read_plan(c: &mut Conn, log: &SqlLog, stmt: String, analyze: bool) -> Result<Explanation> {
    let mariadb = c.is_mariadb();
    let log = Some(log);
    // MariaDB puts estimates and measurements (r_rows, r_total_time_ms …) in one JSON document.
    let verb = if analyze && mariadb { "ANALYZE" } else { "EXPLAIN" };
    let json = c.scalar(log, &format!("{verb} FORMAT=JSON {stmt}"), &[]).await?;
    let warnings = c.rows(None, "SHOW WARNINGS", &[]).await?;
    let notes = warnings.iter().map(|r| Note { level: r.opt("Level"), code: r.opt("Code"), message: r.opt("Message") }).collect();
    let table = c.query_limit(log, &format!("EXPLAIN {stmt}"), &[], 1000).await?;
    let analyze_tree = if analyze && !mariadb {
        c.scalar(log, &format!("EXPLAIN ANALYZE {stmt}"), &[]).await.map_err(|e| match e.db_code() {
            Some(1064) => Error::api("This server doesn't support EXPLAIN ANALYZE (MySQL 8.0.18 or later is needed)."),
            _ => e,
        })?
    } else {
        None
    };
    Ok(Explanation {
        server: if mariadb { "mariadb" } else { "mysql" },
        database: c.database().unwrap_or_default().to_string(),
        json,
        table,
        notes,
        analyzed: analyze,
        analyze_tree,
        can_analyze: can_analyze(&stmt),
        statement: stmt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_prefixes_are_removed() {
        for (sql, expected) in [
            ("EXPLAIN FORMAT=JSON SELECT 1;", "SELECT 1"),
            ("explain analyze select 1", "select 1"),
            ("ANALYZE FORMAT=JSON SELECT 1", "SELECT 1"),
            ("/* x */ DESC SELECT * FROM t", "SELECT * FROM t"),
            ("WITH a AS (SELECT 1) SELECT * FROM a", "WITH a AS (SELECT 1) SELECT * FROM a"),
            ("/**/ -- a\n# b\n/***/ SELECT 1 ; ", "SELECT 1"),
            ("/*! SELECT 1 */", "/*! SELECT 1 */"),
            ("EXPLAIN", "EXPLAIN"),
            ("  ;  ", ""),
        ] {
            assert_eq!(statement(sql), expected, "{sql}");
        }
    }

    #[test]
    fn explainable_and_analyzable() {
        for (stmt, explainable, analyzable) in [
            ("SELECT 1", true, true),
            ("(SELECT 1) UNION (SELECT 2)", true, true),
            ("UPDATE t SET a = 1", true, false),
            ("SELECT * FROM t INTO OUTFILE '/tmp/x'", true, false),
            ("SHOW TABLES", false, false),
        ] {
            assert_eq!((is_explainable(stmt), can_analyze(stmt)), (explainable, analyzable), "{stmt}");
        }
    }
}
