//! Host tab › Fragmentation: the free (allocated but unused) space of every table, from information_schema.TABLES.
//! MySQL 8 caches those statistics for information_schema_stats_expiry seconds (a day by default); `fresh` reads them
//! from the storage engine instead. MariaDB always reads them live. Read-only; not logged. Which tables to optimize,
//! and the thresholds, are decided in the UI (fraglogic.js); the rebuild itself goes through /maintenance.

use crate::db::Conn;
use crate::error::Result;
use crate::server_info::{SYSTEM_SCHEMAS, is_on, kind, try_scalar};
use crate::util;
use serde_json::{Value, json};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

const MAX_TABLES: usize = 20_000;

pub async fn collect(c: &mut Conn, fresh: bool) -> Result<Value> {
    let start = Instant::now();
    let expiry = if c.is_mariadb() { None } else { try_scalar(c, "SELECT @@session.information_schema_stats_expiry").await? };
    let file_per_table = try_scalar(c, "SELECT @@global.innodb_file_per_table").await?;
    let cached = expiry.as_deref().is_some_and(|e| e != "0");
    let forced = fresh && cached;
    if forced {
        c.exec(None, "SET SESSION information_schema_stats_expiry = 0", &[]).await?;
    }
    let sql = format!(
        "\
SELECT TABLE_SCHEMA, TABLE_NAME, ENGINE, TABLE_ROWS, DATA_LENGTH, INDEX_LENGTH, DATA_FREE, ROW_FORMAT, CREATE_OPTIONS
FROM information_schema.TABLES
WHERE TABLE_TYPE = 'BASE TABLE' AND TABLE_SCHEMA NOT IN ({SYSTEM_SCHEMAS})
ORDER BY DATA_FREE DESC, TABLE_SCHEMA, TABLE_NAME
LIMIT {MAX_TABLES}"
    );
    let rows = c.rows(None, &sql, &[]).await;
    if forced {
        // The connection goes back to the pool: don't leave the setting behind, even when the request was cancelled.
        c.bind(CancellationToken::new());
        c.exec(None, "SET SESSION information_schema_stats_expiry = DEFAULT", &[]).await?;
    }
    let rows = rows?;

    let tables: Vec<Value> = rows
        .iter()
        .map(|r| {
            let n = |name: &str| r.num::<i64>(name).unwrap_or(0);
            json!({
                "schema": r.get("TABLE_SCHEMA"),
                "name": r.get("TABLE_NAME"),
                "engine": r.get("ENGINE"),
                "rows": n("TABLE_ROWS"),
                "dataBytes": n("DATA_LENGTH"),
                "indexBytes": n("INDEX_LENGTH"),
                "freeBytes": n("DATA_FREE"),
                "rowFormat": r.get("ROW_FORMAT"),
                "partitioned": util::contains_ignore_case(r.get("CREATE_OPTIONS").unwrap_or_default(), "partitioned"),
            })
        })
        .collect();
    Ok(json!({
        "server": kind(c),
        "fresh": !cached || fresh,
        "statsExpiry": expiry.map(|e| e.parse::<i64>().unwrap_or(0)),
        "filePerTable": file_per_table.map(|v| is_on(Some(&v))),
        "truncated": rows.len() >= MAX_TABLES,
        "ms": start.elapsed().as_millis() as u64,
        "tables": tables,
    }))
}
