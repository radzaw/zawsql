//! Builds table maintenance statements (CHECK, ANALYZE, CHECKSUM, OPTIMIZE, REPAIR) from a fixed list of operations and
//! options; table names are always quoted, so no free-form SQL reaches the server.

use crate::db::qq;
use crate::error::{Error, Result};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct MaintenanceRequest {
    pub db: String,
    pub tables: Vec<String>,
    pub op: String,
    pub options: Option<Vec<String>>,
}

struct Operation {
    keyword: &'static str,
    options: &'static [&'static str],
    /// Changes nothing, so it is allowed in read-only sessions.
    read_only: bool,
}

fn operation(op: &str) -> Option<Operation> {
    let (keyword, options, read_only): (_, &[&str], _) = match op.to_lowercase().as_str() {
        "check" => ("CHECK", &["QUICK", "FAST", "MEDIUM", "EXTENDED", "CHANGED", "FOR UPGRADE"], true),
        "checksum" => ("CHECKSUM", &["QUICK", "EXTENDED"], true),
        "analyze" => ("ANALYZE", &["LOCAL"], false),
        "optimize" => ("OPTIMIZE", &["LOCAL"], false),
        "repair" => ("REPAIR", &["LOCAL", "QUICK", "EXTENDED", "USE_FRM"], false),
        _ => return None,
    };
    Some(Operation { keyword, options, read_only })
}

/// True for operations that don't change anything (allowed in read-only sessions).
pub fn is_read_only(op: &str) -> bool {
    operation(op).is_some_and(|o| o.read_only)
}

pub fn build_sql(req: &MaintenanceRequest) -> Result<String> {
    let Some(Operation { keyword, options: valid, .. }) = operation(&req.op) else {
        return Err(Error::api(format!("Unknown maintenance operation: {}", req.op)));
    };
    if req.tables.is_empty() {
        return Err(Error::api("Select at least one table."));
    }
    if req.db.is_empty() {
        return Err(Error::api("No database selected."));
    }
    let mut options: Vec<String> = vec![];
    for o in req.options.iter().flatten().map(|o| o.trim().to_uppercase()) {
        if !valid.contains(&o.as_str()) {
            return Err(Error::api(format!("Option {o} is not valid for {keyword} TABLE.")));
        }
        if !options.contains(&o) {
            options.push(o);
        }
    }
    match keyword {
        "CHECK" if options.len() > 1 => return Err(Error::api("CHECK TABLE takes a single option.")),
        "CHECKSUM" if options.len() > 1 => return Err(Error::api("CHECKSUM TABLE takes QUICK or EXTENDED, not both.")),
        _ => {}
    }
    // LOCAL goes before TABLE, the other options after the names.
    let local = if options.iter().any(|o| o == "LOCAL") { " LOCAL" } else { "" };
    options.retain(|o| o != "LOCAL");
    let tables: Vec<String> = req.tables.iter().map(|t| qq(&req.db, t)).collect();
    let mut sql = format!("{keyword}{local} TABLE {}", tables.join(", "));
    for o in options {
        sql.push(' ');
        sql.push_str(&o);
    }
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql(op: &str, tables: &[&str], options: &[&str]) -> Result<String> {
        let owned = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        build_sql(&MaintenanceRequest { db: "shop".into(), tables: owned(tables), op: op.into(), options: Some(owned(options)) })
    }

    #[test]
    fn builds_statements_with_quoted_tables_and_options() {
        for (op, tables, options, expected) in [
            ("check", &["a", "b"][..], &[][..], "CHECK TABLE `shop`.`a`, `shop`.`b`"),
            ("check", &["a"], &["extended"], "CHECK TABLE `shop`.`a` EXTENDED"),
            ("check", &["a"], &["FOR UPGRADE"], "CHECK TABLE `shop`.`a` FOR UPGRADE"),
            ("checksum", &["a"], &["QUICK"], "CHECKSUM TABLE `shop`.`a` QUICK"),
            ("analyze", &["a"], &[], "ANALYZE TABLE `shop`.`a`"),
            ("optimize", &["a"], &["LOCAL"], "OPTIMIZE LOCAL TABLE `shop`.`a`"),
            ("repair", &["a"], &["LOCAL", "QUICK", "USE_FRM"], "REPAIR LOCAL TABLE `shop`.`a` QUICK USE_FRM"),
            ("check", &["we`ird"], &[], "CHECK TABLE `shop`.`we``ird`"),
        ] {
            assert_eq!(sql(op, tables, options).unwrap(), expected);
        }
    }

    #[test]
    fn rejects_invalid_requests() {
        for (op, options, why) in [
            ("drop", &[][..], "unknown operation"),
            ("check", &["LOCAL"], "option of another operation"),
            ("check", &["QUICK", "FAST"], "CHECK takes one mode"),
            ("checksum", &["QUICK", "EXTENDED"], "either of them"),
            ("optimize", &["EXTENDED; DROP TABLE x"], "injection attempt"),
        ] {
            assert!(matches!(sql(op, &["a"], options), Err(Error::Api(_))), "{why}");
        }
    }

    #[test]
    fn requires_tables_and_reports_read_only_operations() {
        assert!(sql("check", &[], &[]).is_err());
        for (op, read_only) in [("check", true), ("CHECKSUM", true), ("optimize", false), ("analyze", false), ("repair", false), ("nope", false)] {
            assert_eq!(is_read_only(op), read_only, "{op}");
        }
    }
}
