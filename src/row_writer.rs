//! Applies grid edits (insert / update / delete of single rows) to a table.

use crate::db::{Conn, q, qq};
use crate::error::{Error, Result};
use crate::sqllog::SqlLog;
use crate::table_meta::{ColumnMeta, TableMeta};
use crate::values::{Arg, kind_of};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// A row's values as the grid shows them, by column name.
type Values = IndexMap<String, Option<String>>;

#[derive(Debug, Deserialize)]
pub struct RowOp {
    /// "insert", "update" or "delete".
    op: String,
    original: Option<Values>,
    values: Option<Values>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RowResult {
    affected: u64,
    insert_id: u64,
    /// The row as it is now; null when it can't be found again (no key) or is gone.
    row: Option<Vec<Option<String>>>,
}

pub async fn apply(c: &mut Conn, log: &SqlLog, m: &TableMeta, db: &str, table: &str, op: &RowOp) -> Result<RowResult> {
    let tbl = qq(db, table);
    let limit = if m.key_source == "none" { " LIMIT 1" } else { "" };
    let empty = Values::new();
    let values = op.values.as_ref().unwrap_or(&empty);
    let mut args = Args { m, list: vec![] };
    let sql = match op.op.as_str() {
        "update" if values.is_empty() => return Ok(RowResult { affected: 0, insert_id: 0, row: None }),
        "update" => {
            let sets: Vec<String> = values.iter().map(|(name, v)| format!("{} = {}", q(name), args.add(name, v.as_deref()))).collect();
            format!("UPDATE {tbl} SET {} WHERE {}{limit}", sets.join(", "), args.find_row(op.original.as_ref())?)
        }
        "insert" => {
            let names: Vec<String> = values.keys().map(|name| q(name)).collect();
            let params: Vec<String> = values.iter().map(|(name, v)| args.add(name, v.as_deref())).collect();
            format!("INSERT INTO {tbl} ({}) VALUES ({})", names.join(", "), params.join(", "))
        }
        "delete" => format!("DELETE FROM {tbl} WHERE {}{limit}", args.find_row(op.original.as_ref())?),
        other => return Err(Error::api(format!("Unknown row operation: {other}"))),
    };

    let done = c.exec(Some(log), &sql, &args.list).await?;
    if done.affected == 0 && op.op != "insert" {
        return Err(Error::api("No row was affected. The row may have been changed or deleted in the meantime - refresh the data and try again."));
    }

    // Read the row back so the grid shows defaults, triggers' effects and server-side formatting.
    let mut row = None;
    if let Some(key) = new_key(m, op, done.insert_id) {
        let mut args = Args { m, list: vec![] };
        let sql = format!("SELECT * FROM {tbl} WHERE {} LIMIT 1", args.find_row(Some(&key))?);
        row = c.query(Some(log), &sql, &args.list).await?.rows.into_iter().next();
    }
    Ok(RowResult { affected: done.affected, insert_id: done.insert_id, row })
}

/// The key of the row after the edit; `None` when it isn't known (or the row is gone).
fn new_key(m: &TableMeta, op: &RowOp, insert_id: u64) -> Option<Values> {
    if op.op == "delete" || m.key_source == "none" {
        return None;
    }
    let value_of = |name: &String| {
        if let Some(v) = op.values.as_ref().and_then(|v| v.get(name)) {
            return Some(v.clone());
        }
        if op.op == "update" {
            return op.original.as_ref()?.get(name).cloned();
        }
        let generated = insert_id > 0 && m.columns.iter().any(|c| c.name == *name && c.is_auto_increment);
        generated.then(|| Some(insert_id.to_string()))
    };
    m.key_columns.iter().map(|name| Some((name.clone(), value_of(name)?))).collect()
}

/// Collects a statement's arguments.
struct Args<'a> {
    m: &'a TableMeta,
    list: Vec<Arg>,
}

impl Args<'_> {
    /// Adds a column's value and returns its placeholder.
    fn add(&mut self, column: &str, value: Option<&str>) -> String {
        let column = self.m.columns.iter().find(|c| c.name.to_lowercase() == column.to_lowercase());
        self.list.push(to_arg(column, value));
        format!("@p{}", self.list.len() - 1)
    }

    /// The condition that finds the row with these values: by its key, or by all columns when there is none.
    fn find_row(&mut self, row: Option<&Values>) -> Result<String> {
        let row = row.ok_or_else(|| Error::api("Missing original row values."))?;
        let m = self.m;
        let columns: Vec<&String> = if m.key_source == "none" { m.columns.iter().map(|c| &c.name).collect() } else { m.key_columns.iter().collect() };
        let mut parts = vec![];
        for name in columns {
            let v = row.get(name).ok_or_else(|| Error::api(format!("Missing value for key column {name}.")))?;
            parts.push(match v {
                None => format!("{} IS NULL", q(name)),
                Some(v) => format!("{} = {}", q(name), self.add(name, Some(v))),
            });
        }
        Ok(parts.join(" AND "))
    }
}

/// Turns the grid's display string back into a value of the right kind.
fn to_arg(column: Option<&ColumnMeta>, value: Option<&str>) -> Arg {
    let Some(v) = value else { return Arg::Null };
    let Some(type_name) = column.map(|c| c.type_name.as_str()) else { return v.into() };
    if matches!(kind_of(type_name), "binary" | "spatial") {
        if v.is_empty() {
            return Arg::Bytes(vec![]);
        }
        if let Some(bytes) = v.strip_prefix("0x").and_then(from_hex) {
            return Arg::Bytes(bytes);
        }
    }
    if type_name.to_lowercase().starts_with("bit") {
        // "5" or "b'101'"
        let bits = v.strip_prefix(['b', 'B']).and_then(|v| v.strip_prefix('\'')?.strip_suffix('\''));
        let number = match bits {
            Some("") => Some(0),
            Some(bits) => unsigned(bits, 2),
            None => unsigned(v, 10),
        };
        if let Some(n) = number {
            return Arg::UInt(n);
        }
    }
    v.into()
}

/// Digits only: no sign.
fn unsigned(s: &str, radix: u32) -> Option<u64> {
    if s.starts_with('+') { None } else { u64::from_str_radix(s, radix).ok() }
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = s.chars().map(|c| c.to_digit(16).map(|d| d as u8)).collect::<Option<_>>()?;
    let (pairs, rest) = digits.as_chunks::<2>();
    rest.is_empty().then(|| pairs.iter().map(|[high, low]| high << 4 | low).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, type_name: &str) -> ColumnMeta {
        ColumnMeta { name: name.into(), type_name: type_name.into(), ..Default::default() }
    }

    #[test]
    fn display_strings_become_values_of_the_columns_kind() {
        for (type_name, text, expected) in [
            ("blob", "0xDEad", Arg::Bytes(vec![0xde, 0xad])),
            ("blob", "0x", Arg::Bytes(vec![])),
            ("varbinary(5)", "", Arg::Bytes(vec![])),
            ("blob", "0x123", "0x123".into()),
            ("blob", "0xé", "0xé".into()),
            ("varchar(9)", "0x12", "0x12".into()),
            ("bit(8)", "257", Arg::UInt(257)),
            ("bit(8)", "B'101'", Arg::UInt(5)),
            ("bit(8)", "b''", Arg::UInt(0)),
            ("bit(8)", "+1", "+1".into()),
            ("bit(8)", "b'12'", "b'12'".into()),
            ("int", "1", "1".into()),
        ] {
            assert_eq!(to_arg(Some(&column("c", type_name)), Some(text)), expected, "{type_name} {text}");
        }
        assert_eq!(to_arg(Some(&column("c", "blob")), None), Arg::Null);
        assert_eq!(to_arg(None, Some("x")), "x".into());
    }

    #[test]
    fn rows_are_found_by_key_or_by_all_columns() {
        let mut m = TableMeta {
            columns: vec![column("id", "int"), column("a`b", "text")],
            key_columns: vec!["id".into()],
            key_source: "primary",
            ..Default::default()
        };
        let row: Values = [("id".to_string(), Some("7".to_string())), ("a`b".to_string(), None)].into();
        let find = |m: &TableMeta, row: &Values| Args { m, list: vec![] }.find_row(Some(row)).map_err(|e| e.to_string());
        assert_eq!(find(&m, &row).unwrap(), "`id` = @p0");
        assert_eq!(find(&m, &Values::new()).unwrap_err(), "Missing value for key column id.");
        m.key_source = "none";
        assert_eq!(find(&m, &row).unwrap(), "`id` = @p0 AND `a``b` IS NULL");
    }
}
