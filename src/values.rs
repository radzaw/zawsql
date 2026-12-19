//! Converts MySQL values to the display strings the UI works with, and values to SQL literals.

use crate::util;
use mysql_async::Column;
use mysql_async::consts::{ColumnFlags, ColumnType};
use serde::Serialize;

/// A result column. `schema`/`table`/`base_name` identify the underlying table column, if any (null for expressions).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnInfo {
    pub name: String,
    /// The type's name in upper case ("BIGINT", "VARCHAR", "CHAR(5)", "BLOB" for any byte string …).
    #[serde(rename = "type")]
    pub type_name: String,
    /// "int", "real", "date", "binary", "spatial" or "text".
    pub kind: &'static str,
    pub table: Option<String>,
    pub base_name: Option<String>,
    pub schema: Option<String>,
    #[serde(skip)]
    repr: Repr,
}

/// How the server's text form of a value becomes the display string.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Repr {
    Text,
    Int,
    Decimal,
    Float,
    Double,
    /// DATETIME, TIMESTAMP and TIME: trailing zeros of the fraction are dropped.
    Time,
    Bit,
    Bytes,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ResultSet {
    pub columns: Vec<ColumnInfo>,
    pub rows: Vec<Vec<Option<String>>>,
    pub truncated: bool,
}

impl ResultSet {
    /// A result made by the app itself: text columns only.
    pub fn from_rows(names: &[&str], rows: Vec<Vec<Option<String>>>) -> Self {
        let columns = names
            .iter()
            .map(|n| ColumnInfo {
                name: n.to_string(),
                type_name: "VARCHAR".into(),
                kind: "text",
                table: None,
                base_name: None,
                schema: None,
                repr: Repr::Text,
            })
            .collect();
        ResultSet { columns, rows, truncated: false }
    }
}

/// Classifies a type name as the UI needs it: for result columns as well as full column types ("int(10) unsigned").
pub fn kind_of(type_name: &str) -> &'static str {
    let t = type_name.trim().to_uppercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    let starts = |words: &[&str]| words.iter().any(|w| t.starts_with(w));
    if has(&["GEOMETRY", "POINT", "POLYGON", "LINESTRING"]) {
        "spatial"
    } else if has(&["BLOB", "BINARY"]) {
        "binary"
    } else if starts(&["DATE", "TIME"]) {
        "date"
    } else if starts(&["TINYINT", "SMALLINT", "MEDIUMINT", "BIGINT", "INT", "BIT", "YEAR", "BOOL"]) {
        "int"
    } else if starts(&["DECIMAL", "NUMERIC", "FLOAT", "DOUBLE", "REAL"]) {
        "real"
    } else {
        "text"
    }
}

impl ColumnInfo {
    pub fn from_column(c: &Column) -> Self {
        use ColumnType::*;
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let non_empty = |b: &[u8]| (!b.is_empty()).then(|| text(b));
        let flags = c.flags();
        let binary = c.character_set() == 63; // the "binary" collation
        let (type_name, repr): (String, Repr) = match c.column_type() {
            MYSQL_TYPE_TINY => ("TINYINT".into(), Repr::Int),
            MYSQL_TYPE_SHORT => ("SMALLINT".into(), Repr::Int),
            MYSQL_TYPE_INT24 => ("MEDIUMINT".into(), Repr::Int),
            MYSQL_TYPE_LONG => ("INT".into(), Repr::Int),
            MYSQL_TYPE_LONGLONG => ("BIGINT".into(), Repr::Int),
            MYSQL_TYPE_YEAR => ("YEAR".into(), Repr::Int),
            MYSQL_TYPE_BIT => ("BIT".into(), Repr::Bit),
            MYSQL_TYPE_FLOAT => ("FLOAT".into(), Repr::Float),
            MYSQL_TYPE_DOUBLE => ("DOUBLE".into(), Repr::Double),
            MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => ("DECIMAL".into(), Repr::Decimal),
            MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => ("DATE".into(), Repr::Text),
            MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => ("DATETIME".into(), Repr::Time),
            MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => ("TIMESTAMP".into(), Repr::Time),
            MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => ("TIME".into(), Repr::Time),
            MYSQL_TYPE_NULL => ("NULL".into(), Repr::Text),
            MYSQL_TYPE_JSON => ("JSON".into(), Repr::Text),
            MYSQL_TYPE_GEOMETRY => ("GEOMETRY".into(), Repr::Bytes),
            MYSQL_TYPE_VECTOR => ("VECTOR".into(), Repr::Bytes),
            MYSQL_TYPE_ENUM => ("ENUM".into(), Repr::Text),
            MYSQL_TYPE_SET => ("SET".into(), Repr::Text),
            _ if flags.contains(ColumnFlags::ENUM_FLAG) => ("ENUM".into(), Repr::Text),
            _ if flags.contains(ColumnFlags::SET_FLAG) => ("SET".into(), Repr::Text),
            _ if binary => ("BLOB".into(), Repr::Bytes),
            // The length is in bytes of the connection's character set, utf8mb4.
            MYSQL_TYPE_STRING => (format!("CHAR({})", c.column_length() / 4), Repr::Text),
            _ => ("VARCHAR".into(), Repr::Text),
        };
        ColumnInfo {
            name: text(c.name_ref()),
            kind: kind_of(&type_name),
            type_name,
            table: non_empty(c.org_table_ref()),
            base_name: non_empty(c.org_name_ref()),
            schema: non_empty(c.schema_ref()),
            repr,
        }
    }

    /// The display string of a value in the server's text form.
    pub fn format(&self, raw: Vec<u8>) -> String {
        if self.repr == Repr::Bytes {
            return if raw.is_empty() { String::new() } else { format!("0x{}", util::hex_upper(&raw)) };
        }
        if self.repr == Repr::Bit {
            return raw.iter().fold(0u64, |n, b| n << 8 | *b as u64).to_string();
        }
        let s = match String::from_utf8(raw) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        };
        match self.repr {
            // Without the zeros of ZEROFILL columns.
            Repr::Int => match s.parse::<i64>() {
                Ok(n) => n.to_string(),
                Err(_) => s.parse::<u64>().map(|n| n.to_string()).unwrap_or(s),
            },
            Repr::Decimal if s.starts_with('0') => match s.trim_start_matches('0') {
                rest if rest.starts_with(|c: char| c.is_ascii_digit()) => rest.to_string(),
                rest => format!("0{rest}"),
            },
            Repr::Double => s.parse::<f64>().map(format_f64).unwrap_or(s),
            Repr::Float => s.parse::<f32>().map(format_f32).unwrap_or(s),
            Repr::Time if s.contains('.') => s.trim_end_matches('0').trim_end_matches('.').to_string(),
            _ => s,
        }
    }

    /// Whether values are bytes rather than text (shown as 0x…).
    pub fn is_bytes(&self) -> bool {
        self.repr == Repr::Bytes
    }

    /// Whether this is a BIT column (values are shown as a number).
    pub fn is_bit(&self) -> bool {
        self.repr == Repr::Bit
    }
}

/// The shortest text that reads back as the same number; large and small ones in the form 1E+20 / 1E-05.
pub fn format_f64(v: f64) -> String {
    float_text(format!("{v:e}"), 17)
}

pub fn format_f32(v: f32) -> String {
    float_text(format!("{v:e}"), 9)
}

/// `sci` is Rust's shortest scientific form ("-1.25e-7"); numbers with up to `max_digits` integer digits, or down
/// to 0.0001, are written out.
fn float_text(sci: String, max_digits: i32) -> String {
    let Some((mantissa, exp)) = sci.split_once('e') else { return sci }; // NaN, inf
    let exp: i32 = exp.parse().unwrap_or(0);
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(m) => ("-", m),
        None => ("", mantissa),
    };
    if exp >= max_digits || exp < -4 {
        return format!("{sign}{mantissa}E{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    let digits = mantissa.replace('.', "");
    if exp < 0 {
        return format!("{sign}0.{}{digits}", "0".repeat((-exp - 1) as usize));
    }
    let whole = exp as usize + 1;
    if digits.len() <= whole {
        format!("{sign}{digits}{}", "0".repeat(whole - digits.len()))
    } else {
        format!("{sign}{}.{}", &digits[..whole], &digits[whole..])
    }
}

/// A value to put into a statement as a literal (see `db::Conn::query`).
#[derive(Debug, Clone, PartialEq)]
pub enum Arg {
    Null,
    Str(String),
    Bytes(Vec<u8>),
    Int(i64),
    UInt(u64),
}

impl From<&str> for Arg {
    fn from(s: &str) -> Self {
        Arg::Str(s.to_string())
    }
}
impl From<&String> for Arg {
    fn from(s: &String) -> Self {
        Arg::Str(s.clone())
    }
}
impl From<String> for Arg {
    fn from(s: String) -> Self {
        Arg::Str(s)
    }
}
impl From<i64> for Arg {
    fn from(n: i64) -> Self {
        Arg::Int(n)
    }
}
impl From<u64> for Arg {
    fn from(n: u64) -> Self {
        Arg::UInt(n)
    }
}
impl<T: Into<Arg>> From<Option<T>> for Arg {
    fn from(v: Option<T>) -> Self {
        v.map_or(Arg::Null, Into::into)
    }
}

impl Arg {
    pub fn literal(&self, no_backslash_escapes: bool) -> String {
        match self {
            Arg::Null => "NULL".into(),
            Arg::Str(s) => quote(s, no_backslash_escapes),
            Arg::Bytes(b) if b.is_empty() => "''".into(),
            Arg::Bytes(b) => format!("0x{}", util::hex_upper(b)),
            Arg::Int(n) => n.to_string(),
            Arg::UInt(n) => n.to_string(),
        }
    }
}

/// A string literal. Quotes are doubled (''), which every sql_mode reads the same way. Backslashes and control
/// characters are escaped unless the session has NO_BACKSLASH_ESCAPES, where a backslash is an ordinary character.
pub fn quote(s: &str, no_backslash_escapes: bool) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\'' => out.push_str("''"),
            _ if no_backslash_escapes => out.push(ch),
            '\\' => out.push_str("\\\\"),
            '\0' => out.push_str("\\0"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\x1a' => out.push_str("\\Z"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_of_classifies_types() {
        for (t, kind) in [
            ("INT", "int"),
            ("bigint unsigned", "int"),
            ("TINYINT", "int"),
            ("bit(1)", "int"),
            ("YEAR", "int"),
            ("DECIMAL", "real"),
            ("double", "real"),
            ("DATETIME", "date"),
            ("time", "date"),
            ("BLOB", "binary"),
            ("varbinary(16)", "binary"),
            ("POINT", "spatial"),
            ("MULTIPOINT", "spatial"),
            ("VARCHAR", "text"),
            ("TINYTEXT", "text"),
            ("JSON", "text"),
        ] {
            assert_eq!(kind_of(t), kind, "{t}");
        }
    }

    fn col(t: ColumnType, charset: u16) -> ColumnInfo {
        ColumnInfo::from_column(&Column::new(t).with_character_set(charset))
    }

    #[test]
    fn formats_values_like_the_server_shows_them() {
        use ColumnType::*;
        let f = |t, v: &[u8]| col(t, 63).format(v.to_vec());
        assert_eq!(f(MYSQL_TYPE_BLOB, &[0xde, 0xad, 0xbe, 0xef]), "0xDEADBEEF");
        assert_eq!(f(MYSQL_TYPE_BLOB, b""), "");
        assert_eq!(f(MYSQL_TYPE_DATE, b"2024-01-02"), "2024-01-02");
        assert_eq!(f(MYSQL_TYPE_DATETIME, b"2024-01-02 03:04:05"), "2024-01-02 03:04:05");
        assert_eq!(f(MYSQL_TYPE_DATETIME, b"2024-01-02 03:04:05.120000"), "2024-01-02 03:04:05.12");
        assert_eq!(f(MYSQL_TYPE_DATETIME, b"2024-01-02 03:04:05.000"), "2024-01-02 03:04:05");
        assert_eq!(f(MYSQL_TYPE_DATETIME, b"0000-00-00 00:00:00"), "0000-00-00 00:00:00");
        assert_eq!(f(MYSQL_TYPE_TIME, b"-01:00:00"), "-01:00:00");
        assert_eq!(f(MYSQL_TYPE_NEWDECIMAL, b"120.50"), "120.50");
        assert_eq!(f(MYSQL_TYPE_NEWDECIMAL, b"000120.50"), "120.50");
        assert_eq!(f(MYSQL_TYPE_NEWDECIMAL, b"000.50"), "0.50");
        assert_eq!(f(MYSQL_TYPE_NEWDECIMAL, b"000"), "0");
        assert_eq!(f(MYSQL_TYPE_DOUBLE, b"1e20"), "1E+20");
        assert_eq!(f(MYSQL_TYPE_BIT, &[1, 1]), "257");
        assert_eq!(f(MYSQL_TYPE_LONG, b"0000000042"), "42");
        assert_eq!(f(MYSQL_TYPE_LONGLONG, b"18446744073709551615"), "18446744073709551615");
        assert_eq!(f(MYSQL_TYPE_YEAR, b"0000"), "0");
        assert_eq!(col(MYSQL_TYPE_STRING, 255).type_name, "CHAR(0)");
        assert_eq!(col(MYSQL_TYPE_VAR_STRING, 255).format("é".into()), "é");
    }

    #[test]
    fn floats_are_short_and_exact() {
        for (v, s) in [
            (1e15, "1000000000000000"),
            (1e-5, "1E-05"),
            (1e-4, "0.0001"),
            (123456789012345680.0, "1.2345678901234568E+17"),
            (0.1 + 0.2, "0.30000000000000004"),
            (-0.0, "-0"),
            (f64::MAX, "1.7976931348623157E+308"),
            (123456.703125, "123456.703125"),
            (1.5, "1.5"),
            (99.99, "99.99"),
            (9.999999747378752e-6, "9.999999747378752E-06"),
            (-2.5e30, "-2.5E+30"),
        ] {
            assert_eq!(format_f64(v), s);
        }
        for (v, s) in [(1e8, "100000000"), (3.4e38, "3.4E+38"), (0.00012, "0.00012"), (1234570.0, "1234570"), (1e9, "1E+09")] {
            assert_eq!(format_f32(v), s);
        }
    }

    #[test]
    fn quotes_sql_literals_safely() {
        assert_eq!(quote("it's \\ a\ntest\0", false), r"'it''s \\ a\ntest\0'");
        assert_eq!(quote("it's \\ a\ntest", true), "'it''s \\ a\ntest'");
        assert_eq!(Arg::Null.literal(false), "NULL");
        assert_eq!(Arg::Bytes(vec![1, 2]).literal(false), "0x0102");
        assert_eq!(Arg::Int(42).literal(false), "42");
        assert_eq!(Arg::UInt(u64::MAX).literal(false), "18446744073709551615");
    }
}
