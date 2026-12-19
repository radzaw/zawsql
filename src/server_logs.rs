//! Host tab › Error log and InnoDB: the server's error log as MySQL 8 keeps it in performance_schema.error_log, and
//! the full SHOW ENGINE INNODB STATUS text (split into sections in the UI). Both are polled, so nothing is written to
//! the SQL log.

use crate::db::Conn;
use crate::error::{Error, Result};
use crate::server_info::{kind, try_scalar};
use serde_json::{Value, json};

const MAX_ERROR_LOG_ROWS: i64 = 10_000;

const NOT_ON_MARIADB: &str = "MariaDB doesn't make its error log readable through SQL. It is written to the file named by log_error (or to the system journal when that is empty); open it on the server.";
const NO_ERROR_LOG_TABLE: &str = "This server has no performance_schema.error_log table: MySQL 8.0.22 or later is needed to read the error log through SQL. It is written to the file named by log_error.";

pub async fn error_log(c: &mut Conn, limit: i64) -> Result<Value> {
    let server = kind(c);
    let file = try_scalar(c, "SELECT @@global.log_error").await?;
    let verbosity = if c.is_mariadb() { "SELECT @@global.log_warnings" } else { "SELECT @@global.log_error_verbosity" };
    let verbosity = try_scalar(c, verbosity).await?;
    let unavailable =
        |reason: &str| json!({ "available": false, "reason": reason, "file": file, "verbosity": verbosity, "server": server, "rows": [] });
    if c.is_mariadb() {
        return Ok(unavailable(NOT_ON_MARIADB));
    }

    let sql = "SELECT LOGGED AS logged, PRIO AS prio, ERROR_CODE AS code, SUBSYSTEM AS subsystem, DATA AS data FROM performance_schema.error_log ORDER BY LOGGED DESC LIMIT @p0";
    let rows = match c.rows(None, sql, &[limit.clamp(1, MAX_ERROR_LOG_ROWS).into()]).await {
        Err(e) if e.db_code() == Some(1146) => return Ok(unavailable(NO_ERROR_LOG_TABLE)),
        Err(e) if matches!(e.db_code(), Some(1142 | 1044 | 1227)) => {
            return Ok(unavailable(&format!("Reading the error log needs the SELECT privilege on performance_schema.error_log: {e}")));
        }
        r => r?,
    };
    let now = c.scalar(None, "SELECT NOW(6)", &[]).await?; // in the time zone LOGGED is shown in, for "last hour"
    Ok(json!({ "available": true, "reason": null, "file": file, "verbosity": verbosity, "server": server, "rows": rows, "now": now }))
}

pub async fn innodb_status(c: &mut Conn) -> Result<Value> {
    let rows = c.rows(None, "SHOW ENGINE INNODB STATUS", &[]).await.map_err(|e| match e.db_code() {
        Some(1227 | 1044) => Error::api(format!("SHOW ENGINE INNODB STATUS needs the PROCESS privilege: {e}")),
        _ => e,
    })?;
    Ok(json!({ "status": rows.first().and_then(|r| r.get("Status")).unwrap_or_default(), "server": kind(c) }))
}
