//! Collects the facts for the server health report in one go: variables, status counters, tables, indexes,
//! auto-increment headroom, unused indexes and statements without an index (performance_schema), accounts and the
//! replication status. The checks themselves (what is a problem, how bad, how to fix it) run in the UI
//! (healthlogic.js), so they are unit-tested without a server. Read-only; not logged.

use crate::db::{Conn, RowMap};
use crate::error::Result;
use crate::replication;
use crate::server_info::{SYSTEM_SCHEMAS, is_on, kind, pairs};
use crate::util;
use chrono::{SecondsFormat, Utc};
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::time::Instant;

const MAX_TABLES: usize = 20_000;
const MAX_INDEX_COLUMNS: usize = 100_000;
const MAX_UNUSED_INDEXES: usize = 1_000;

pub async fn collect(c: &mut Conn) -> Result<Value> {
    let start = Instant::now();
    let mut notes = vec![];
    let variables = pairs(c.rows(None, "SHOW GLOBAL VARIABLES", &[]).await?);
    let status = pairs(c.rows(None, "SHOW GLOBAL STATUS", &[]).await?);
    let version = c.scalar(None, "SELECT VERSION()", &[]).await?;
    let sql = format!("SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME NOT IN ({SYSTEM_SCHEMAS}) ORDER BY 1");
    let schemas = c.column(None, &sql, &[]).await?;
    let tables = tables(c, &mut notes).await?;
    let indexes = indexes(c, &mut notes).await?;
    let auto_increment = auto_increment(c).await?;

    // performance_schema: indexes not read since the server started, and statements that ran without an index.
    let ps_on = is_on(variables.get("performance_schema"));
    let (unused_indexes, no_index_statements) =
        if ps_on { (unused_indexes(c, &mut notes).await?, no_index_statements(c, &mut notes).await?) } else { (None, None) };

    let what = "Accounts can't be checked (needs SELECT on mysql.user)";
    let accounts = list_or_note(c, "SELECT * FROM mysql.user ORDER BY User, Host", &mut notes, what, account).await?;
    let replication = match replication::status(c).await {
        Err(e) if e.is_db() => {
            notes.push(format!("Replication can't be checked: {e}"));
            Value::Null
        }
        r => r?,
    };

    Ok(json!({
        "server": kind(c),
        "version": version,
        "collectedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true),
        "tookMs": start.elapsed().as_millis() as u64,
        "variables": variables,
        "status": status,
        "schemas": schemas,
        "tables": tables,
        "indexes": indexes,
        "autoIncrement": auto_increment,
        "performanceSchema": ps_on,
        "unusedIndexes": unused_indexes,
        "noIndexStatements": no_index_statements,
        "accounts": accounts,
        "replication": replication,
        "notes": notes,
    }))
}

/// Runs a query; a missing privilege or table becomes a note (and null in the report) instead of failing it all.
async fn list_or_note(c: &mut Conn, sql: &str, notes: &mut Vec<String>, what: &str, item: fn(&RowMap) -> Value) -> Result<Option<Vec<Value>>> {
    match c.rows(None, sql, &[]).await {
        Err(e) if matches!(e.db_code(), Some(1142 | 1143 | 1044 | 1227 | 1146 | 1054 | 1109)) => {
            notes.push(format!("{what}: {e}"));
            Ok(None)
        }
        r => Ok(Some(r?.iter().map(item).collect())),
    }
}

async fn tables(c: &mut Conn, notes: &mut Vec<String>) -> Result<Vec<Value>> {
    let sql = format!(
        "\
SELECT TABLE_SCHEMA, TABLE_NAME, ENGINE, TABLE_ROWS, DATA_LENGTH, INDEX_LENGTH, DATA_FREE, TABLE_COLLATION, CREATE_OPTIONS
FROM information_schema.TABLES
WHERE TABLE_SCHEMA NOT IN ({SYSTEM_SCHEMAS}) AND TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED')
ORDER BY DATA_LENGTH + INDEX_LENGTH DESC LIMIT {}",
        MAX_TABLES + 1
    );
    let mut rows = c.rows(None, &sql, &[]).await?;
    if rows.len() > MAX_TABLES {
        notes.push(format!("Only the {} largest tables are checked.", grouped(MAX_TABLES)));
        rows.truncate(MAX_TABLES);
    }
    let table = |r: &RowMap| {
        let n = |name: &str| r.num::<i64>(name).unwrap_or(0);
        json!({
            "schema": r.get("TABLE_SCHEMA"),
            "name": r.get("TABLE_NAME"),
            "engine": r.get("ENGINE"),
            "rows": n("TABLE_ROWS"),
            "dataBytes": n("DATA_LENGTH"),
            "indexBytes": n("INDEX_LENGTH"),
            "freeBytes": n("DATA_FREE"),
            "collation": r.get("TABLE_COLLATION"),
            "partitioned": util::contains_ignore_case(r.get("CREATE_OPTIONS").unwrap_or_default(), "partitioned"),
        })
    };
    Ok(rows.iter().map(table).collect())
}

/// Index columns in order, grouped into indexes here so the UI gets one entry per index.
async fn indexes(c: &mut Conn, notes: &mut Vec<String>) -> Result<Vec<Value>> {
    struct Index {
        unique: bool,
        kind: Option<String>,
        columns: Vec<String>,
    }
    let sql = format!(
        "\
SELECT TABLE_SCHEMA, TABLE_NAME, INDEX_NAME, NON_UNIQUE, SEQ_IN_INDEX, COLUMN_NAME, SUB_PART, INDEX_TYPE
FROM information_schema.STATISTICS
WHERE TABLE_SCHEMA NOT IN ({SYSTEM_SCHEMAS})
ORDER BY TABLE_SCHEMA, TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX LIMIT {}",
        MAX_INDEX_COLUMNS + 1
    );
    let mut rows = c.rows(None, &sql, &[]).await?;
    if rows.len() > MAX_INDEX_COLUMNS {
        notes.push(format!("Only the first {} index columns are checked for redundant indexes.", grouped(MAX_INDEX_COLUMNS)));
        rows.truncate(MAX_INDEX_COLUMNS);
    }
    // Not just neighbouring rows: names that differ only in case sort as equal, so their rows can come mixed.
    let mut indexes: IndexMap<[Option<String>; 3], Index> = IndexMap::new();
    for r in &rows {
        let column = match (r.get("COLUMN_NAME"), r.num::<i64>("SUB_PART")) {
            (Some(name), Some(len)) => format!("{name}({len})"),
            (Some(name), None) => name.to_string(),
            // A functional index part (MySQL 8) has no column name; it never matches another index.
            (None, _) => format!("(expression {})", r.str("SEQ_IN_INDEX")),
        };
        indexes
            .entry(["TABLE_SCHEMA", "TABLE_NAME", "INDEX_NAME"].map(|n| r.opt(n)))
            .or_insert_with(|| Index { unique: r.get("NON_UNIQUE") == Some("0"), kind: r.opt("INDEX_TYPE"), columns: vec![] })
            .columns
            .push(column);
    }
    let index = |([schema, table, name], i): ([Option<String>; 3], Index)| json!({ "schema": schema, "table": table, "name": name, "unique": i.unique, "type": i.kind, "columns": i.columns });
    Ok(indexes.into_iter().map(index).collect())
}

async fn auto_increment(c: &mut Conn) -> Result<Vec<Value>> {
    let sql = format!(
        "\
SELECT t.TABLE_SCHEMA, t.TABLE_NAME, col.COLUMN_NAME, col.COLUMN_TYPE, col.DATA_TYPE, t.AUTO_INCREMENT
FROM information_schema.TABLES t
JOIN information_schema.COLUMNS col ON col.TABLE_SCHEMA = t.TABLE_SCHEMA AND col.TABLE_NAME = t.TABLE_NAME AND col.EXTRA LIKE '%auto_increment%'
WHERE t.TABLE_SCHEMA NOT IN ({SYSTEM_SCHEMAS}) AND t.AUTO_INCREMENT IS NOT NULL
ORDER BY t.AUTO_INCREMENT DESC LIMIT {MAX_TABLES}"
    );
    let column = |r: &RowMap| {
        json!({
            "schema": r.get("TABLE_SCHEMA"),
            "table": r.get("TABLE_NAME"),
            "column": r.get("COLUMN_NAME"),
            "type": r.get("DATA_TYPE"),
            "unsigned": util::contains_ignore_case(r.get("COLUMN_TYPE").unwrap_or_default(), "unsigned"),
            "next": r.num::<u64>("AUTO_INCREMENT").unwrap_or(0),
        })
    };
    Ok(c.rows(None, &sql, &[]).await?.iter().map(column).collect())
}

async fn unused_indexes(c: &mut Conn, notes: &mut Vec<String>) -> Result<Option<Vec<Value>>> {
    let sql = format!(
        "\
SELECT OBJECT_SCHEMA, OBJECT_NAME, INDEX_NAME FROM performance_schema.table_io_waits_summary_by_index_usage
WHERE INDEX_NAME IS NOT NULL AND INDEX_NAME <> 'PRIMARY' AND COUNT_STAR = 0 AND OBJECT_SCHEMA NOT IN ({SYSTEM_SCHEMAS})
ORDER BY OBJECT_SCHEMA, OBJECT_NAME, INDEX_NAME LIMIT {MAX_UNUSED_INDEXES}"
    );
    let index = |r: &RowMap| json!({ "schema": r.get("OBJECT_SCHEMA"), "table": r.get("OBJECT_NAME"), "index": r.get("INDEX_NAME") });
    list_or_note(c, &sql, notes, "Unused indexes can't be read", index).await
}

async fn no_index_statements(c: &mut Conn, notes: &mut Vec<String>) -> Result<Option<Vec<Value>>> {
    let sql = format!(
        "\
SELECT SCHEMA_NAME, DIGEST_TEXT, COUNT_STAR, ROUND(SUM_TIMER_WAIT / 1000000000, 1) AS total_ms, SUM_ROWS_EXAMINED, SUM_ROWS_SENT
FROM performance_schema.events_statements_summary_by_digest
WHERE (SUM_NO_INDEX_USED > 0 OR SUM_NO_GOOD_INDEX_USED > 0) AND SCHEMA_NAME IS NOT NULL AND SCHEMA_NAME NOT IN ({SYSTEM_SCHEMAS})
  AND (DIGEST_TEXT LIKE 'SELECT%' OR DIGEST_TEXT LIKE 'UPDATE%' OR DIGEST_TEXT LIKE 'DELETE%' OR DIGEST_TEXT LIKE 'WITH%')
  AND DIGEST_TEXT NOT LIKE '%information_schema%' AND DIGEST_TEXT NOT LIKE '%performance_schema%'
ORDER BY SUM_TIMER_WAIT DESC LIMIT 10"
    );
    let statement = |r: &RowMap| {
        let n = |name: &str| r.num::<i64>(name).unwrap_or(0);
        json!({
            "schema": r.get("SCHEMA_NAME"),
            "query": r.get("DIGEST_TEXT"),
            "count": n("COUNT_STAR"),
            "totalMs": r.num::<f64>("total_ms").unwrap_or(0.0),
            "rowsExamined": n("SUM_ROWS_EXAMINED"),
            "rowsSent": n("SUM_ROWS_SENT"),
        })
    };
    list_or_note(c, &sql, notes, "Statement statistics can't be read", statement).await
}

/// Global privileges that make an account an administrator, and their names.
const ADMIN_PRIVILEGES: &[(&str, &str)] = &[
    ("Super_priv", "SUPER"),
    ("Grant_priv", "GRANT"),
    ("Shutdown_priv", "SHUTDOWN"),
    ("File_priv", "FILE"),
    ("Create_user_priv", "CREATE USER"),
    ("Process_priv", "PROCESS"),
];

/// Authentication plugins that check a password (as opposed to the OS user, PAM, LDAP, Kerberos …).
const PASSWORD_PLUGINS: &[&str] = &["", "mysql_native_password", "caching_sha2_password", "sha256_password", "mysql_old_password", "ed25519"];

/// One mysql.user row (MySQL table or MariaDB view) as the facts the checks need.
fn account(r: &RowMap) -> Value {
    let is_yes = |v: Option<&str>| v.is_some_and(|v| v.eq_ignore_ascii_case("Y"));
    let yes = |name: &str| is_yes(r.get(name));
    let empty = |name: &str| r.get(name).is_none_or(str::is_empty);
    let plugin = r.str("plugin");
    let by_password = PASSWORD_PLUGINS.iter().any(|p| p.eq_ignore_ascii_case(&plugin));
    let privileges: Vec<bool> = r.0.iter().filter(|(k, _)| k.to_lowercase().ends_with("_priv")).map(|(_, v)| is_yes(v.as_deref())).collect();
    let admin: Vec<&str> = ADMIN_PRIVILEGES.iter().filter(|(column, _)| yes(column)).map(|(_, name)| *name).collect();
    json!({
        "user": r.str("User"),
        "host": r.str("Host"),
        "plugin": plugin,
        // MariaDB keeps old-style hashes in Password; MySQL only has authentication_string.
        "emptyPassword": by_password && empty("authentication_string") && empty("Password"),
        "locked": yes("account_locked"),
        "isRole": yes("is_role"),
        "allPrivileges": !privileges.is_empty() && privileges.iter().all(|granted| *granted),
        "admin": admin,
        "passwordExpired": yes("password_expired"),
    })
}

/// A number of thousands as "20,000".
fn grouped(n: usize) -> String {
    format!("{},{:03}", n / 1000, n % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(cols: &[(&str, Option<&str>)]) -> Value {
        super::account(&RowMap(cols.iter().map(|(k, v)| (k.to_string(), v.map(str::to_string))).collect()))
    }

    #[test]
    fn password_accounts_without_a_password_are_flagged() {
        let a = account(&[
            ("User", Some("app")),
            ("Host", Some("%")),
            ("plugin", Some("caching_sha2_password")),
            ("authentication_string", Some("")),
            ("Select_priv", Some("N")),
            ("Super_priv", Some("N")),
        ]);
        assert_eq!((&a["emptyPassword"], &a["allPrivileges"], &a["admin"]), (&json!(true), &json!(false), &json!([])));

        for cols in [
            // MariaDB keeps old-style hashes in the Password column of its mysql.user view.
            [("plugin", Some("")), ("authentication_string", Some("")), ("Password", Some("*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19"))],
            // Accounts that authenticate through the OS, PAM or LDAP have no password by design.
            [("User", Some("root")), ("plugin", Some("unix_socket")), ("authentication_string", Some(""))],
            [("User", Some("ops")), ("plugin", Some("auth_socket")), ("authentication_string", None)],
        ] {
            assert_eq!(account(&cols)["emptyPassword"], false, "{cols:?}");
        }
    }

    #[test]
    fn administrators_roles_and_locked_accounts() {
        let root = account(&[
            ("User", Some("root")),
            ("Host", Some("%")),
            ("plugin", Some("mysql_native_password")),
            ("authentication_string", Some("*ABC")),
            ("Select_priv", Some("Y")),
            ("Super_priv", Some("Y")),
            ("Grant_priv", Some("Y")),
            ("Create_user_priv", Some("Y")),
            ("account_locked", Some("N")),
        ]);
        assert_eq!((&root["allPrivileges"], &root["locked"]), (&json!(true), &json!(false)));
        assert_eq!(root["admin"], json!(["SUPER", "GRANT", "CREATE USER"]));

        let role = account(&[
            ("User", Some("reporting")),
            ("Host", Some("")),
            ("is_role", Some("Y")),
            ("account_locked", Some("Y")),
            ("Select_priv", Some("N")),
        ]);
        assert_eq!((&role["isRole"], &role["locked"], &role["host"]), (&json!(true), &json!(true), &json!("")));
    }

    #[test]
    fn limits_are_shown_with_a_thousands_separator() {
        assert_eq!((grouped(MAX_TABLES), grouped(MAX_INDEX_COLUMNS)), ("20,000".to_string(), "100,000".to_string()));
    }
}
