//! Cells as SQL: what a file's numbers and dates mean, and the statements they go into.

use super::{ImportStart, NewColumn};
use crate::db::{q, qq};
use crate::error::{Error, Result};
use crate::util::{self, fold_case};
use crate::values::quote;
use std::borrow::Cow;
use std::collections::HashSet;

/// A regular expression compiled at its first use.
macro_rules! regex {
    ($re:literal) => {{
        static RE: std::sync::LazyLock<::regex::Regex> = std::sync::LazyLock::new(|| ::regex::Regex::new($re).unwrap());
        &*RE
    }};
}
pub(super) use regex;

pub fn is_iso_date(s: &str) -> bool {
    regex!(r"^[0-9]{4}-[0-9]{1,2}-[0-9]{1,2}$").is_match(s)
}

pub fn is_iso_date_time(s: &str) -> bool {
    regex!(r"^[0-9]{4}-[0-9]{1,2}-[0-9]{1,2}[ T][0-9]{1,2}:[0-9]{2}(:[0-9]{2}(\.[0-9]+)?)?$").is_match(s)
}

/// Dates like 31.12.1990 or 12/31/90 10:30: three numbers in an order that has to be known.
pub struct NumericDate<'a> {
    pub parts: [&'a str; 3],
    pub separator: &'a str,
    /// Hours, minutes, seconds, fraction (".5").
    pub time: Option<(&'a str, &'a str, Option<&'a str>, &'a str)>,
}

impl<'a> NumericDate<'a> {
    pub fn parse(s: &'a str) -> Option<Self> {
        let re = regex!(r"^([0-9]{1,4})([./-])([0-9]{1,2})[./-]([0-9]{1,4})(?:[ T]([0-9]{1,2}):([0-9]{2})(?::([0-9]{2})(\.[0-9]+)?)?)?$");
        let m = re.captures(s)?;
        let group = |i| m.get(i).map(|g| g.as_str());
        let time = match (group(5), group(6)) {
            (Some(hours), Some(minutes)) => Some((hours, minutes, group(7), group(8).unwrap_or_default())),
            _ => None,
        };
        Some(NumericDate { parts: [group(1)?, group(3)?, group(4)?], separator: group(2)?, time })
    }
}

/// What kind of values a column takes, which decides how cells are converted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Category {
    Text,
    Number,
    Bit,
    Date,
    DateTime,
    Time,
    Other,
}

impl Category {
    /// The category of a column type ("decimal(10,2) unsigned").
    pub fn of(type_name: &str) -> Self {
        let t = type_name.to_lowercase();
        match t.split(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or_default() {
            "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "decimal" | "dec" | "numeric" | "fixed" | "float" | "double"
            | "real" | "bool" | "boolean" | "year" => Category::Number,
            "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum" | "set" | "json" => Category::Text,
            w if w.starts_with("bit") => Category::Bit,
            w if w.starts_with("datetime") || w.starts_with("timestamp") => Category::DateTime,
            w if w.starts_with("date") => Category::Date,
            w if w.starts_with("time") => Category::Time,
            _ => Category::Other,
        }
    }
}

/// A number the way MySQL reads it: without spaces and thousands separators, with a decimal point.
pub fn normalize_number(v: &str, decimal_comma: bool) -> Cow<'_, str> {
    let mut s = Cow::Borrowed(v.trim());
    if s.contains([' ', '\u{a0}', '\u{202f}']) {
        s = s.replace([' ', '\u{a0}', '\u{202f}'], "").into();
    }
    if s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("yes") {
        return "1".into();
    }
    if s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("no") {
        return "0".into();
    }
    if decimal_comma {
        if s.contains('.') && regex!(r"^[-+]?[0-9]{1,3}(\.[0-9]{3})+(,[0-9]+)?$").is_match(&s) {
            s = s.replace('.', "").into();
        }
        if s.contains(',') {
            s = s.replace(',', ".").into();
        }
    } else if s.contains(',') && regex!(r"^[-+]?[0-9]{1,3}(,[0-9]{3})+(\.[0-9]+)?$").is_match(&s) {
        s = s.replace(',', "").into();
    }
    s
}

/// Dates as MySQL wants them (YYYY-MM-DD[ HH:MM:SS]); values it can't read are left for MySQL to judge.
pub fn normalize_date(v: &str, order: Option<&str>) -> String {
    let s = v.trim();
    if is_iso_date(s) || is_iso_date_time(s) {
        return s.replace('T', " ");
    }
    let converted = || {
        let date = NumericDate::parse(s)?;
        let [a, b, c] = date.parts;
        let (y, m, d) = match order {
            _ if a.len() == 4 => (a, b, c),
            Some("YMD") => (a, b, c),
            Some("MDY") => (c, a, b),
            Some("DMY") => (c, b, a),
            _ => return None,
        };
        let number = |s: &str| s.parse::<u32>().ok();
        let mut year = number(y)?;
        if a.len() != 4 && c.len() <= 2 {
            year += if year < 70 { 2000 } else { 1900 };
        }
        let mut out = format!("{year:04}-{:02}-{:02}", number(m)?, number(d)?);
        if let Some((hours, minutes, seconds, fraction)) = date.time {
            out += &format!(" {:02}:{minutes}:{}{fraction}", number(hours)?, seconds.unwrap_or("00"));
        }
        Some(out)
    };
    converted().unwrap_or_else(|| s.to_string())
}

/// One cell as an SQL literal for a column of the given category.
pub fn literal(v: Option<&str>, category: Category, o: &ImportStart, no_backslash_escapes: bool) -> String {
    let quoted = |s: &str| quote(s, no_backslash_escapes);
    let Some(v) = v else { return "NULL".into() };
    if o.null_text.as_deref().is_some_and(|n| !n.is_empty() && n == v) {
        return "NULL".into();
    }
    if v.is_empty() {
        let as_text = match o.empty.as_str() {
            "null" => false,
            "empty" => true,
            _ => matches!(category, Category::Text | Category::Other),
        };
        return if as_text { "''" } else { "NULL" }.into();
    }
    match category {
        Category::Number => quoted(&normalize_number(v, o.decimal_comma)),
        Category::Bit => {
            let n = normalize_number(v, false);
            if n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty() { n.into_owned() } else { quoted(&n) }
        }
        Category::Date | Category::DateTime => quoted(&normalize_date(v, o.date_order.as_deref())),
        Category::Time => quoted(v.trim()),
        Category::Text | Category::Other => quoted(v),
    }
}

pub fn create_table_sql(db: &str, table: &str, columns: &[NewColumn], add_id: bool) -> Result<String> {
    if columns.is_empty() {
        return Err(Error::api("The new table needs at least one column."));
    }
    let mut seen = HashSet::new();
    let mut defs = vec![];
    if add_id {
        seen.insert(fold_case("id"));
        defs.push("`id` INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY".to_string());
    }
    for c in columns {
        let name = c.name.trim();
        if name.is_empty() || util::utf16_len(name) > 64 {
            return Err(Error::api(format!("Column name \"{}\" must have 1 to 64 characters.", c.name)));
        }
        if !seen.insert(fold_case(name)) {
            return Err(Error::api(format!("Column \"{name}\" appears twice.")));
        }
        let type_name = c.type_name.trim();
        if !regex!(r"^[A-Za-z][A-Za-z0-9_ (),'.]*$").is_match(type_name) {
            return Err(Error::api(format!("\"{}\" is not a valid column type (column {name}).", c.type_name)));
        }
        defs.push(format!("{} {type_name} NULL", q(name)));
    }
    Ok(format!("CREATE TABLE {} (\n  {}\n)", qq(db, table), defs.join(",\n  ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn options(v: serde_json::Value) -> ImportStart {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn dates_are_normalized() {
        for (input, order, expected) in [
            ("31.12.1990", Some("DMY"), "1990-12-31"),
            ("12/31/1990", Some("MDY"), "1990-12-31"),
            ("1990/12/31", None, "1990-12-31"),
            ("5.6.24 7:05", Some("DMY"), "2024-06-05 07:05:00"),
            ("2024-06-05T07:05:09.5", None, "2024-06-05 07:05:09.5"),
            ("03/04/2024", None, "03/04/2024"), // ambiguous without an order: left for MySQL
            ("next tuesday", Some("DMY"), "next tuesday"),
            ("1.2.70 10:11:12.25", Some("DMY"), "1970-02-01 10:11:12.25"),
            ("24-6-5", Some("YMD"), "2024-06-05"),
        ] {
            assert_eq!(normalize_date(input, order), expected);
        }
    }

    #[test]
    fn numbers_are_normalized() {
        for (input, comma, expected) in [
            ("1\u{a0}234,50", true, "1234.50"),
            ("1.234.567,5", true, "1234567.5"),
            ("1,234,567.5", false, "1234567.5"),
            ("12,5", true, "12.5"),
            ("TRUE", false, "1"),
            ("no", false, "0"),
            ("1 2\u{202f}3", false, "123"),
            ("1,5", false, "1,5"),
        ] {
            assert_eq!(normalize_number(input, comma), expected);
        }
    }

    #[test]
    fn cells_become_literals_by_column_category() {
        let o = options(json!({"decimalComma": true, "dateOrder": "DMY"}));
        for (cell, category, expected) in [
            (Some(""), Category::Number, "NULL"),
            (Some(""), Category::Text, "''"),
            (Some("\\N"), Category::Text, "NULL"),
            (None, Category::Text, "NULL"),
            (Some("12,5"), Category::Number, "'12.5'"),
            (Some("31.12.2024"), Category::Date, "'2024-12-31'"),
            (Some("1"), Category::Bit, "1"),
            (Some(r"it's; \ ok"), Category::Text, r"'it''s; \\ ok'"),
            (Some(" 10:00 "), Category::Time, "'10:00'"),
        ] {
            assert_eq!(literal(cell, category, &o, false), expected);
        }
        assert_eq!(literal(Some(r"it's; \ ok"), Category::Text, &o, true), r"'it''s; \ ok'");
        assert_eq!(literal(Some(""), Category::Text, &options(json!({"empty": "null"})), false), "NULL");
        assert_eq!(literal(Some(""), Category::Number, &options(json!({"empty": "empty"})), false), "''");
        assert_eq!(Category::of("decimal(10,2) unsigned"), Category::Number);
        assert_eq!(Category::of("timestamp"), Category::DateTime);
        assert_eq!(Category::of("enum('a','b')"), Category::Text);
        for (t, c) in [("DATE", Category::Date), ("time(3)", Category::Time), ("bit(1)", Category::Bit), ("blob", Category::Other)] {
            assert_eq!(Category::of(t), c);
        }
    }

    #[test]
    fn create_table_sql_validates_names_and_types() {
        let create = |columns: &[(&str, &str)], add_id| {
            let columns: Vec<_> = columns.iter().map(|(n, t)| NewColumn { name: n.to_string(), type_name: t.to_string() }).collect();
            create_table_sql("db", "t", &columns, add_id)
        };
        assert_eq!(
            create(&[("name", "VARCHAR(50)"), ("price", "DECIMAL(10,2)")], true).unwrap(),
            "CREATE TABLE `db`.`t` (\n  `id` INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,\n  `name` VARCHAR(50) NULL,\n  `price` DECIMAL(10,2) NULL\n)"
        );
        assert!(create(&[("a", "INT; DROP TABLE x")], false).is_err());
        assert!(create(&[("a", "INT"), ("A", "INT")], false).is_err());
        assert!(create(&[("id", "INT")], true).is_err());
        assert!(create(&[], true).is_err());
    }
}
