//! Helpers shared by the modules that read server status and settings.

use crate::db::{Conn, RowMap};
use crate::error::Result;

/// The server's own schemas, as an SQL list.
pub const SYSTEM_SCHEMAS: &str = "'mysql', 'information_schema', 'performance_schema', 'sys'";

/// What the UI calls the server: "mariadb" or "mysql".
pub fn kind(c: &Conn) -> &'static str {
    if c.is_mariadb() { "mariadb" } else { "mysql" }
}

/// Whether a boolean variable is on; servers write it as ON or 1.
pub fn is_on(v: Option<&str>) -> bool {
    matches!(v, Some("ON" | "1"))
}

/// The value of the first of these columns the row has (servers name them differently); `None` when it is empty.
pub fn first_of<'a>(r: &'a RowMap, names: &[&str]) -> Option<&'a str> {
    names.iter().find(|n| r.has(n)).and_then(|n| r.get(n)).filter(|v| !v.is_empty())
}

/// Like [`first_of`], as a number.
pub fn first_i64(r: &RowMap, names: &[&str]) -> Option<i64> {
    first_of(r, names)?.trim().parse().ok()
}

/// The rows of SHOW VARIABLES / SHOW STATUS as one name → value map.
pub fn pairs(rows: Vec<RowMap>) -> RowMap {
    let mut map = RowMap::default();
    for r in rows {
        map.0.entry(r.str("Variable_name")).or_insert_with(|| r.opt("Value"));
    }
    map
}

/// A value that is only informational: `None` when the server doesn't know or tell it.
pub async fn try_scalar(c: &mut Conn, sql: &str) -> Result<Option<String>> {
    match c.scalar(None, sql, &[]).await {
        Err(e) if e.is_db() => Ok(None),
        r => r,
    }
}
