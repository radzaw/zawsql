//! The import dialog's preview: the first rows, and what type each column seems to have.

use super::convert::{NumericDate, is_iso_date, is_iso_date_time, normalize_number, regex};
use super::{ImportFile, PreviewRequest, Row, SourceReader, xlsx};
use crate::error::Result;
use crate::util::{self, cut_utf16, fold_case};
use serde::Serialize;
use std::collections::HashSet;
use std::time::{Duration, Instant};

const PREVIEW_ROWS: usize = 100;
/// Counting rows (and looking at their values) stops after this time on huge files.
const TIME_LIMIT: Duration = Duration::from_secs(4);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub kind: &'static str,
    pub name: String,
    pub size: u64,
    pub encoding: Option<String>,
    pub delimiter: Option<String>,
    pub sheets: Option<Vec<String>>,
    pub header: Vec<String>,
    pub columns: Vec<PreviewColumn>,
    pub rows: Vec<Row>,
    pub total_rows: u64,
    /// False when the time limit ended the counting.
    pub complete: bool,
    pub suggested_date_order: Option<&'static str>,
    pub suggested_decimal_comma: bool,
}

#[derive(Debug, Serialize)]
pub struct PreviewColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    pub sample: Option<String>,
}

/// Header, first rows, row count and a guessed type per column.
pub fn preview(file: &ImportFile, req: &PreviewRequest) -> Result<Preview> {
    let mut src = SourceReader::open(file, &req.source)?;
    let mut rows = vec![];
    let mut stats: Vec<ColumnStats> = vec![];
    let mut total_rows = 0;
    let mut complete = true;
    let started = Instant::now();
    while let Some(row) = src.next()? {
        total_rows += 1;
        if stats.len() < row.len() {
            stats.resize_with(row.len(), Default::default);
        }
        for (s, cell) in stats.iter_mut().zip(&row) {
            s.observe(cell.as_deref().unwrap_or_default());
        }
        if rows.len() < PREVIEW_ROWS {
            rows.push(row);
        }
        if total_rows & 1023 == 0 && started.elapsed() > TIME_LIMIT {
            complete = false;
            break;
        }
    }
    let width = src.header.len().max(stats.len());
    stats.resize_with(width, Default::default);

    let any = |f: fn(&ColumnStats) -> bool| stats.iter().any(f);
    let suggested_date_order = any(|s| s.num_dates + s.num_date_times > 0).then(|| {
        let day_first = any(|s| s.first_over_12);
        if !(any(|s| s.second_over_12) && !day_first) && any(|s| s.first_over_12 || s.dot_separated) { "DMY" } else { "MDY" }
    });
    let date_order = req.date_order.as_deref().filter(|o| !o.is_empty()).or(suggested_date_order);
    let suggested_decimal_comma = any(|s| s.comma_decimals > 0) && !any(|s| s.dot_decimals > 0) && src.delimiter != Some(',');
    let types: Vec<String> = stats.iter().map(|s| s.guess_type(req.decimal_comma, date_order)).collect();
    let columns = column_names(&src.header, width)
        .into_iter()
        .zip(types)
        .zip(stats)
        .map(|((name, type_name), s)| PreviewColumn { name, type_name, sample: s.sample })
        .collect();
    Ok(Preview {
        kind: file.kind.name(),
        name: file.name.clone(),
        size: file.size,
        encoding: src.encoding,
        delimiter: src.delimiter.map(String::from),
        sheets: if file.kind == super::Kind::Xlsx { Some(xlsx::sheet_names(&file.path)?) } else { None },
        header: src.header,
        columns,
        rows,
        total_rows,
        complete,
        suggested_date_order,
        suggested_decimal_comma,
    })
}

/// Numbers as the import would read them with one decimal separator (thousands separators removed).
#[derive(Default)]
struct NumberStats {
    ints: u64,
    fits_32: u64,
    leading_zero: u64,
    decimals: u64,
    int_digits: usize,
    fraction: usize,
}

impl NumberStats {
    fn observe(&mut self, n: &str) {
        let digits = n.strip_prefix(['-', '+']).unwrap_or(n);
        let (whole, fraction) = digits.split_once('.').map_or((digits, None), |(w, f)| (w, Some(f)));
        let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if !is_digits(whole) || !fraction.is_none_or(is_digits) {
            return;
        }
        if let Some(f) = fraction {
            self.decimals += 1;
            self.fraction = self.fraction.max(f.len());
        } else {
            self.ints += 1;
            self.fits_32 += n.parse::<i32>().is_ok() as u64;
        }
        self.leading_zero += (whole.len() > 1 && whole.starts_with('0')) as u64;
        self.int_digits = self.int_digits.max(whole.len());
    }
}

#[derive(Default)]
struct ColumnStats {
    non_empty: u64,
    bools: u64,
    scientific: u64,
    iso_dates: u64,
    iso_date_times: u64,
    num_dates: u64,
    num_date_times: u64,
    /// As typed: 1.5 / 1,5 (for suggesting the separator).
    dot_decimals: u64,
    comma_decimals: u64,
    dot: NumberStats,
    comma: NumberStats,
    max_len: usize,
    first_over_12: bool,
    second_over_12: bool,
    dot_separated: bool,
    sample: Option<String>,
}

impl ColumnStats {
    fn observe(&mut self, v: &str) {
        if v.is_empty() {
            return;
        }
        self.non_empty += 1;
        self.sample.get_or_insert_with(|| v.to_string());
        self.max_len = self.max_len.max(util::utf16_len(v));
        let t = v.trim();
        self.bools += matches!(t, "TRUE" | "FALSE" | "true" | "false" | "True" | "False") as u64;
        if !t.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '+' | '.')) {
            return; // neither a number nor a date
        }
        self.dot.observe(&normalize_number(t, false));
        self.comma.observe(&normalize_number(t, true));
        self.dot_decimals += regex!(r"^[-+]?[0-9]+\.[0-9]+$").is_match(t) as u64;
        self.comma_decimals += regex!(r"^[-+]?[0-9]+,[0-9]+$").is_match(t) as u64;
        self.scientific += regex!(r"^[-+]?[0-9]+(\.[0-9]+)?[eE][-+]?[0-9]+$").is_match(t) as u64;
        if is_iso_date(t) {
            self.iso_dates += 1;
        } else if is_iso_date_time(t) {
            self.iso_date_times += 1;
        } else if let Some(d) = NumericDate::parse(t).filter(|d| d.parts[0].len() <= 2) {
            if d.time.is_some() {
                self.num_date_times += 1;
            } else {
                self.num_dates += 1;
            }
            let over_12 = |s: &str| s.parse::<u32>().is_ok_and(|n| n > 12);
            self.first_over_12 |= over_12(d.parts[0]);
            self.second_over_12 |= over_12(d.parts[1]);
            self.dot_separated |= d.separator == ".";
        }
    }

    fn guess_type(&self, decimal_comma: bool, date_order: Option<&str>) -> String {
        let all = self.non_empty;
        if all == 0 {
            return "VARCHAR(255)".into();
        }
        if self.bools == all {
            return "TINYINT(1)".into();
        }
        let num = if decimal_comma { &self.comma } else { &self.dot };
        if num.leading_zero == 0 && num.ints == all {
            return match num.int_digits {
                _ if num.fits_32 == all => "INT".into(),
                ..=18 => "BIGINT".into(),
                n @ ..=65 => format!("DECIMAL({n},0)"),
                _ => self.text_type(),
            };
        }
        if num.leading_zero == 0 && num.decimals > 0 && num.ints + num.decimals == all {
            let fraction = num.fraction.min(30);
            let precision = num.int_digits.max(1) + fraction;
            return if precision <= 65 { format!("DECIMAL({precision},{fraction})") } else { "DOUBLE".into() };
        }
        if self.scientific > 0 && self.scientific + self.dot.ints + self.dot.decimals == all {
            return "DOUBLE".into();
        }
        if self.iso_dates == all {
            return "DATE".into();
        }
        if self.iso_dates + self.iso_date_times == all {
            return "DATETIME".into();
        }
        if date_order.is_some() && self.num_dates + self.num_date_times == all {
            return if self.num_date_times > 0 { "DATETIME" } else { "DATE" }.into();
        }
        self.text_type()
    }

    fn text_type(&self) -> String {
        match self.max_len {
            4_000_001.. => "LONGTEXT".into(),
            16_001.. => "MEDIUMTEXT".into(),
            2049.. => "TEXT".into(),
            // Leave some room for longer values added later: data filling more than 80% gets the next size.
            n => [16, 32, 64, 128, 255, 512, 1024, 2048]
                .into_iter()
                .find(|size| n <= size * 4 / 5)
                .map_or_else(|| "TEXT".into(), |size| format!("VARCHAR({size})")),
        }
    }
}

/// Column names for a new table: trimmed, at most 64 characters, unique, never empty.
pub fn column_names(header: &[String], width: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    (0..width)
        .map(|i| {
            let words: Vec<&str> = header.get(i).map(|h| h.split_whitespace().collect()).unwrap_or_default();
            let mut base = words.join(" ");
            base.truncate(base.trim_end_matches('.').len());
            if base.is_empty() {
                base = format!("column_{}", i + 1);
            }
            let base = if util::utf16_len(&base) > 64 { cut_utf16(&base, 64).trim_end() } else { &base };
            let mut name = base.to_string();
            let mut n = 2;
            while !seen.insert(fold_case(&name)) {
                name = format!("{}_{n}", cut_utf16(base, 60));
                n += 1;
            }
            name
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::tests::TempFile;
    use super::*;
    use encoding_rs::WINDOWS_1250;
    use serde_json::{Value, json};

    fn preview_of(f: &TempFile, req: Value) -> Value {
        serde_json::to_value(preview(&f.0, &serde_json::from_value(req).unwrap()).unwrap()).unwrap()
    }

    #[test]
    fn reads_header_and_rows_and_guesses_types() {
        let csv = "id;name;price;born;zip;active;note\n1;Anna;12,50;31.12.1990;00123;TRUE;\n2;Bob;3;01.02.2001;45000;false;x\n3;Zażółć;1000,25;15.06.1985;12345;true;\\N\n";
        let f = TempFile::new("p.csv", &WINDOWS_1250.encode(csv).0);
        let p = preview_of(&f, json!({"source": {"encoding": "windows-1250"}, "decimalComma": true}));
        assert_eq!((&p["delimiter"], &p["totalRows"], &p["suggestedDateOrder"]), (&json!(";"), &json!(3), &json!("DMY")));
        assert_eq!((&p["suggestedDecimalComma"], &p["sheets"], &p["encoding"]), (&json!(true), &json!(null), &json!("windows-1250")));
        let types: Vec<_> = p["columns"].as_array().unwrap().iter().map(|c| (c["name"].as_str().unwrap(), c["type"].as_str().unwrap())).collect();
        assert_eq!(
            types,
            [
                ("id", "INT"),
                ("name", "VARCHAR(16)"),
                ("price", "DECIMAL(6,2)"),
                ("born", "DATE"),
                ("zip", "VARCHAR(16)"), // leading zeros must survive
                ("active", "TINYINT(1)"),
                ("note", "VARCHAR(16)"),
            ]
        );
        assert_eq!(p["rows"][2][1], "Zażółć");
    }

    #[test]
    fn header_off_skip_rows_and_generated_column_names() {
        let f = TempFile::new("h.csv", b"report from 2024\n\n1,a\n2,b\n");
        let p = preview_of(&f, json!({"source": {"header": false, "skipRows": 1, "delimiter": ","}}));
        assert_eq!(p["totalRows"], 2);
        assert_eq!((&p["columns"][0]["name"], &p["columns"][1]["name"]), (&json!("column_1"), &json!("column_2")));
        let names = |h: &[&str], width| column_names(&h.iter().map(|s| s.to_string()).collect::<Vec<_>>(), width);
        assert_eq!(names(&["a", "A", " ", " x\n y "], 4), ["a", "A_2", "column_3", "x y"]);
        let long = "ż".repeat(70);
        assert_eq!(names(&[&long, &long], 2), ["ż".repeat(64), format!("{}_2", "ż".repeat(60))]);
    }

    #[test]
    fn types_of_larger_numbers_and_texts() {
        let guess = |values: &[&str]| {
            let mut s = ColumnStats::default();
            values.iter().for_each(|v| s.observe(v));
            s.guess_type(false, Some("DMY"))
        };
        for (values, expected) in [
            (&["2147483648", "-1"][..], "BIGINT"),
            (&["12345678901234567890"], "DECIMAL(20,0)"),
            (&["1,234.5", "7"], "DECIMAL(5,1)"),
            (&["1.5e10", "2"], "DOUBLE"),
            (&["2024-01-02", "2024-01-02T10:00"], "DATETIME"),
            (&["1.2.2024 10:00"], "DATETIME"),
            (&["0.5", "00.5"], "VARCHAR(16)"),
            (&["1", "x"], "VARCHAR(16)"),
            (&["abcdefghijklm"], "VARCHAR(32)"),
            (&[""], "VARCHAR(255)"),
        ] {
            assert_eq!(guess(values), expected, "{values:?}");
        }
        assert_eq!(guess(&["x".repeat(3000).as_str()]), "TEXT");
    }
}
