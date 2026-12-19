//! Excel .xlsx workbooks: a ZIP archive of XML files. Uploaded files aren't trusted: what one part, string table or
//! row can take in memory is limited, and document type definitions are refused.

use super::convert::regex;
use super::text::{Charset, TextReader};
use super::{RECORD_LIMIT, Row};
use crate::error::{Error, Result};
use crate::xml;
use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta, Timelike};
use flate2::read::DeflateDecoder;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use zip::{CompressionMethod, ZipArchive};

/// Largest size (unpacked) of the workbook's lists of sheets and styles.
const SMALL_PART: u64 = 64 << 20;
/// Largest size (unpacked) of the table of shared strings.
const STRINGS_PART: u64 = 1 << 30;
/// Excel's number of columns.
const MAX_COLUMNS: usize = 16_384;

fn damaged(reason: impl std::fmt::Display) -> Error {
    Error::api(format!("The .xlsx file is damaged. ({reason})"))
}

pub fn sheet_names(path: &Path) -> Result<Vec<String>> {
    Ok(Workbook::open(path)?.sheets()?.0.into_iter().map(|s| s.name).collect())
}

struct Sheet {
    name: String,
    path: String,
}

struct Workbook {
    path: PathBuf,
    zip: ZipArchive<File>,
}

impl Workbook {
    fn open(path: &Path) -> Result<Self> {
        let zip = ZipArchive::new(File::open(path)?).map_err(|_| Error::api("The .xlsx file is damaged."))?;
        Ok(Workbook { path: path.to_path_buf(), zip })
    }

    /// Opens one of the XML files; `None` when there is no such file.
    fn part(&mut self, name: &str, limit: u64) -> Result<Option<Part>> {
        let Some(index) = self.zip.index_for_name(name) else { return Ok(None) };
        let entry = self.zip.by_index_raw(index).map_err(damaged)?;
        let start = entry.data_start().ok_or_else(|| damaged("no data"))?;
        if entry.encrypted() {
            return Err(damaged("it is encrypted"));
        }
        // Its own handle, so the part can be read for as long as it takes.
        let mut data = File::open(&self.path)?;
        data.seek(SeekFrom::Start(start))?;
        let data = data.take(entry.compressed_size());
        let unpacked: Box<dyn Read + Send> = match entry.compression() {
            CompressionMethod::Stored => Box::new(data),
            CompressionMethod::Deflated => Box::new(DeflateDecoder::new(data)),
            other => return Err(damaged(format!("{other} compression"))),
        };
        let mut text = TextReader::new(unpacked, &Charset::utf8()).map_err(damaged)?;
        text.allow(limit);
        Ok(Some(Part { reader: Reader::from_reader(text), buf: vec![], depth: 0 }))
    }

    /// The worksheets, and whether dates count from 1904.
    fn sheets(&mut self) -> Result<(Vec<Sheet>, bool)> {
        let mut targets = HashMap::new();
        if let Some(mut rels) = self.part("xl/_rels/workbook.xml.rels", SMALL_PART)? {
            while let Some(node) = rels.next()? {
                if let Node::Start(e, _) = node
                    && e.local_name().as_ref() == "Relationship"
                    && let (Some(id), Some(target)) = (attribute(&e, "Id")?, attribute(&e, "Target")?)
                {
                    let path = if target.starts_with('/') { target.trim_start_matches('/').to_string() } else { format!("xl/{target}") };
                    targets.insert(id, path);
                }
            }
        }
        let mut workbook = self.part("xl/workbook.xml", SMALL_PART)?.ok_or_else(|| Error::api("This is not an Excel .xlsx workbook."))?;
        let mut sheets = vec![];
        let mut from_1904 = false;
        while let Some(node) = workbook.next()? {
            let Node::Start(e, _) = node else { continue };
            match e.local_name().as_ref() {
                "workbookPr" => from_1904 = matches!(attribute(&e, "date1904")?.as_deref(), Some("1" | "true")),
                "sheet" => {
                    // r:id, whatever the prefix of the relationships namespace is.
                    let id = e.attributes().flatten().find(|a| a.key.prefix().is_some() && a.key.local_name().as_ref() == "id");
                    if let Some(path) = id.and_then(|a| targets.get(a.value.as_ref())) {
                        sheets.push(Sheet { name: attribute(&e, "name")?.unwrap_or_else(|| path.clone()), path: path.clone() });
                    }
                }
                _ => {}
            }
        }
        Ok((sheets, from_1904))
    }

    fn shared_strings(&mut self) -> Result<Vec<Box<str>>> {
        let mut list = vec![];
        let Some(mut part) = self.part("xl/sharedStrings.xml", STRINGS_PART)? else { return Ok(list) };
        let mut text = String::new();
        let mut phonetic = 0; // inside <rPh>: how the text is read (Japanese), not the text itself
        while let Some(node) = part.next()? {
            match node {
                Node::Start(e, empty) => match e.local_name().as_ref() {
                    "si" if empty => list.push("".into()),
                    "si" => text.clear(),
                    "rPh" if !empty => phonetic += 1,
                    "t" if !empty && phonetic == 0 => part.push_text(&mut text)?,
                    _ => {}
                },
                Node::End(name) if name == "si" => list.push(text.as_str().into()),
                Node::End(name) if name == "rPh" => phonetic -= 1,
                Node::End(_) => {}
            }
        }
        Ok(list)
    }

    fn styles(&mut self) -> Result<Styles> {
        let mut styles = Styles {
            formats: vec![],
            dates: [14, 15, 16, 17, 22, 27, 30, 36, 45, 46, 47, 50, 57].into(),
            times: [18, 19, 20, 21, 45, 46, 47].into(),
        };
        let Some(mut part) = self.part("xl/styles.xml", SMALL_PART)? else { return Ok(styles) };
        let mut in_cell_formats = false;
        while let Some(node) = part.next()? {
            match node {
                Node::Start(e, empty) => match e.local_name().as_ref() {
                    "numFmt" => {
                        if let Some(id) = integer(&e, "numFmtId")? {
                            styles.add_format(id, &attribute(&e, "formatCode")?.unwrap_or_default());
                        }
                    }
                    "cellXfs" => in_cell_formats = !empty,
                    "xf" if in_cell_formats => styles.formats.push(integer(&e, "numFmtId")?.unwrap_or(0)),
                    _ => {}
                },
                Node::End(name) if name == "cellXfs" => in_cell_formats = false,
                Node::End(_) => {}
            }
        }
        Ok(styles)
    }
}

/// Which cells hold dates and times: those are stored as numbers, and only their format tells.
struct Styles {
    /// Cell style index → number format id.
    formats: Vec<i32>,
    dates: HashSet<i32>,
    times: HashSet<i32>,
}

impl Styles {
    fn add_format(&mut self, id: i32, code: &str) {
        // Without quoted texts, [colors and conditions], escaped characters and padding.
        let code = regex!(r#""[^"]*"|\[[^\]]*\]|\\.|_.|\*."#).replace_all(code, "").to_lowercase();
        let time = code.contains(['h', 's']);
        if time || code.contains(['d', 'm', 'y']) {
            self.dates.insert(id);
        } else {
            self.dates.remove(&id);
        }
        if time && !code.contains(['d', 'y']) {
            self.times.insert(id);
        }
    }
}

/// An XML file of the workbook being read.
struct Part {
    reader: Reader<TextReader>,
    buf: Vec<u8>,
    depth: usize,
}

enum Node<'a> {
    /// An element, and whether it is empty (no [`Node::End`] follows then).
    Start(BytesStart<'a>, bool),
    End(String),
}

impl Part {
    fn event(&mut self) -> Result<Event<'static>> {
        self.buf.clear();
        let event = self.reader.read_event_into(&mut self.buf).map_err(damaged)?.into_owned();
        match &event {
            Event::Start(_) => self.depth += 1,
            Event::End(_) => self.depth = self.depth.saturating_sub(1),
            Event::Eof if self.depth > 0 => return Err(damaged("it ends too early")),
            Event::DocType(_) => return Err(damaged("a document type definition is not allowed")),
            _ => {}
        }
        Ok(event)
    }

    /// The next element or end of one; `None` at the end of the file.
    fn next(&mut self) -> Result<Option<Node<'static>>> {
        loop {
            return Ok(Some(match self.event()? {
                Event::Start(e) => Node::Start(e, false),
                Event::Empty(e) => Node::Start(e, true),
                Event::End(e) => Node::End(e.local_name().as_ref().to_string()),
                Event::Eof => return Ok(None),
                _ => continue,
            }));
        }
    }

    /// Appends the text of the element that has just started, up to its end.
    fn push_text(&mut self, out: &mut String) -> Result<()> {
        loop {
            match self.event()? {
                Event::Text(t) => out.push_str(&t.xml10_content()),
                Event::CData(t) => out.push_str(&t.xml10_content()),
                Event::GeneralRef(r) => xml::push_reference(out, &r).map_err(damaged)?,
                Event::Start(_) | Event::Empty(_) => return Err(damaged("unexpected element in a text")),
                Event::End(_) => return Ok(()),
                _ => {}
            }
        }
    }
}

fn attribute(e: &BytesStart, name: &str) -> Result<Option<String>> {
    xml::attribute(e, name).map_err(damaged)
}

fn integer(e: &BytesStart, name: &str) -> Result<Option<i32>> {
    Ok(attribute(e, name)?.and_then(|v| v.trim().parse().ok()))
}

/// Streams the rows of one worksheet.
pub struct XlsxReader {
    sheet: Part,
    shared: Vec<Box<str>>,
    styles: Styles,
    epoch: NaiveDate,
}

impl XlsxReader {
    /// `sheet`: the worksheet's name; the first one when it is missing or empty.
    pub fn open(path: &Path, sheet: Option<&str>) -> Result<Self> {
        let mut workbook = Workbook::open(path)?;
        let (sheets, from_1904) = workbook.sheets()?;
        let wanted = sheet.filter(|s| !s.is_empty());
        let found = match wanted {
            _ if sheets.is_empty() => return Err(Error::api("The workbook has no worksheets.")),
            Some(name) => sheets.iter().find(|s| s.name == name),
            None => sheets.first(),
        };
        let found = found.ok_or_else(|| Error::api(format!("Worksheet \"{}\" was not found.", wanted.unwrap_or_default())))?;
        let shared = workbook.shared_strings()?;
        let styles = workbook.styles()?;
        let sheet = workbook.part(&found.path, RECORD_LIMIT)?;
        let sheet = sheet.ok_or_else(|| Error::api(format!("Worksheet \"{}\" is missing from the file.", found.name)))?;
        let epoch = if from_1904 { NaiveDate::from_ymd_opt(1904, 1, 1) } else { NaiveDate::from_ymd_opt(1899, 12, 30) };
        Ok(XlsxReader { sheet, shared, styles, epoch: epoch.unwrap_or_default() })
    }

    /// The next row that isn't empty.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Row>> {
        loop {
            self.sheet.reader.get_mut().allow(RECORD_LIMIT);
            match self.sheet.next()? {
                None => return Ok(None),
                Some(Node::Start(e, false)) if e.local_name().as_ref() == "row" => {
                    let cells = self.row()?;
                    if cells.iter().any(|c| c.as_deref().is_some_and(|c| !c.is_empty())) {
                        return Ok(Some(cells));
                    }
                }
                Some(_) => {}
            }
        }
    }

    fn row(&mut self) -> Result<Row> {
        let mut cells: Row = vec![];
        let mut next = 0;
        let end = self.sheet.depth - 1;
        while let Some(node) = self.sheet.next()? {
            let (e, empty) = match node {
                Node::End(_) if self.sheet.depth == end => break,
                Node::Start(e, empty) if e.local_name().as_ref() == "c" => (e, empty),
                _ => continue,
            };
            let column = attribute(&e, "r")?.and_then(|r| column_index(&r)).unwrap_or(next);
            next = column + 1;
            if column.max(cells.len()) >= MAX_COLUMNS {
                return Err(damaged("too many columns"));
            }
            let kind = attribute(&e, "t")?;
            let style = attribute(&e, "s")?.and_then(|s| s.trim().parse().ok()).unwrap_or(0);
            let raw = if empty { None } else { self.cell_text()? };
            if cells.len() < column {
                cells.resize(column, None);
            }
            cells.push(raw.and_then(|r| self.cell_value(r, kind.as_deref(), style)));
        }
        Ok(cells)
    }

    /// The contents of the cell that has just started: its value, or its text when that is stored in the cell.
    fn cell_text(&mut self) -> Result<Option<String>> {
        let end = self.sheet.depth - 1;
        let mut text = None;
        while let Some(node) = self.sheet.next()? {
            match node {
                Node::End(_) if self.sheet.depth == end => break,
                Node::Start(e, false) if matches!(e.local_name().as_ref(), "v" | "t") => self.sheet.push_text(text.get_or_insert_default())?,
                _ => {}
            }
        }
        Ok(text)
    }

    fn cell_value(&self, raw: String, kind: Option<&str>, style: usize) -> Option<String> {
        match kind {
            Some("s") => return raw.trim().parse::<usize>().ok().and_then(|i| self.shared.get(i)).map(|s| s.to_string()),
            Some("b") => return Some(if raw == "1" { "TRUE" } else { "FALSE" }.into()),
            Some("str" | "inlineStr" | "e" | "d") => return Some(raw),
            _ => {}
        }
        let format = self.styles.formats.get(style).copied().unwrap_or(0);
        if self.styles.dates.contains(&format)
            && let Ok(serial) = raw.trim().parse::<f64>()
            && let Some(t) = date_time(self.epoch, serial)
        {
            let with_time = self.styles.times.contains(&format);
            let format = if with_time && serial < 1.0 {
                "%H:%M:%S"
            } else if !with_time && t.num_seconds_from_midnight() == 0 {
                "%Y-%m-%d"
            } else {
                "%Y-%m-%d %H:%M:%S"
            };
            return Some(t.format(format).to_string());
        }
        // Excel stores numbers like 1E-3; they are written out plainly.
        if raw.contains(['E', 'e']) { Some(plain_decimal(&raw).unwrap_or(raw)) } else { Some(raw) }
    }
}

/// A date's serial number (days since the epoch, the time as the fraction), to the nearest second.
fn date_time(epoch: NaiveDate, serial: f64) -> Option<NaiveDateTime> {
    const TICKS_PER_DAY: f64 = 864e9; // of 100 ns
    if !serial.is_finite() || serial.abs() > 3_652_059.0 {
        return None;
    }
    let days = serial.trunc();
    let ticks = (days * TICKS_PER_DAY) as i64 + ((serial - days) * TICKS_PER_DAY) as i64;
    let seconds = ticks.div_euclid(10_000_000) + (ticks.rem_euclid(10_000_000) >= 5_000_000) as i64;
    let t = epoch.and_hms_opt(0, 0, 0)?.checked_add_signed(TimeDelta::try_seconds(seconds)?)?;
    (1..=9999).contains(&t.year()).then_some(t)
}

/// A number in scientific notation written out, with at most 29 digits and 28 decimals (half rounds to even);
/// `None` when it is too large for that.
fn plain_decimal(raw: &str) -> Option<String> {
    const MAX: u128 = (1 << 96) - 1;
    let m = regex!(r"^[\x09-\x0d ]*([-+]?)([0-9]*)(?:\.([0-9]*))?(?:[eE]([-+]?[0-9]+))?[\x09-\x0d ]*$").captures(raw)?;
    let part = |i| m.get(i).map_or("", |g| g.as_str());
    if part(2).is_empty() && part(3).is_empty() {
        return None;
    }
    let exponent = match part(4) {
        "" => 0,
        e => e.parse::<i64>().unwrap_or(if e.starts_with('-') { -9999 } else { 9999 }).clamp(-9999, 9999),
    };
    let digits: Vec<u128> = part(2).bytes().chain(part(3).bytes()).map(|b| (b - b'0').into()).skip_while(|d| *d == 0).collect();
    // The value is 0.d₁d₂d₃… × 10^scale.
    let mut scale = digits.len() as i64 - part(3).len() as i64 + exponent;
    if digits.is_empty() {
        scale = scale.min(0);
    }
    let mut digits = digits.into_iter().peekable();
    let mut value = 0u128;
    while scale > 0 || (scale > -28 && digits.peek().is_some()) {
        let d = digits.peek().copied().unwrap_or(0);
        if value * 10 + d > MAX {
            break;
        }
        value = value * 10 + d;
        digits.next();
        scale -= 1;
    }
    let next = digits.next().unwrap_or(0);
    if next > 5 || (next == 5 && (value % 2 == 1 || digits.any(|d| d != 0))) {
        value += 1;
        if value > MAX {
            value = value.div_ceil(10);
            scale += 1;
        }
    }
    if scale > 0 {
        return None;
    }
    if scale < -28 {
        value = 0;
    }
    let decimals = scale.unsigned_abs().min(28) as usize;
    let text = format!("{value:0>width$}", width = decimals + 1);
    let (whole, fraction) = text.split_at(text.len() - decimals);
    let sign = if part(1) == "-" { "-" } else { "" };
    Some(if fraction.is_empty() { format!("{sign}{whole}") } else { format!("{sign}{whole}.{fraction}") })
}

/// The column of a cell reference ("AB12" → 27).
fn column_index(cell: &str) -> Option<usize> {
    let letters = cell.bytes().take_while(u8::is_ascii_uppercase);
    letters.fold(0usize, |n, b| n.saturating_mul(26).saturating_add((b - b'A') as usize + 1)).checked_sub(1)
}

#[cfg(test)]
mod tests {
    use super::super::preview::preview;
    use super::super::testing::{Cell::*, book, workbook};
    use super::super::tests::TempFile;
    use super::*;

    fn read_all(f: &TempFile, sheet: Option<&str>) -> Result<Vec<Vec<String>>> {
        let mut r = XlsxReader::open(&f.0.path, sheet)?;
        let mut rows = vec![];
        while let Some(row) = r.next()? {
            rows.push(row.into_iter().map(|c| c.unwrap_or("<null>".into())).collect());
        }
        Ok(rows)
    }

    #[test]
    fn rows_strings_numbers_booleans_dates_and_gaps() {
        let bytes = workbook(&[
            (
                "Data",
                &[
                    &[Text("id"), Text("name"), Text("price"), Text("when"), Text("ok"), Text("stamp")],
                    &[Num("1"), Text("Anna"), Num("12.5"), Date("2024-03-01"), Bool(true), Date("2024-03-01 14:30:05")],
                    &[Num("2"), Inline("Bob & Co"), Num("0.001"), Date("1999-12-31"), Bool(false), Empty],
                    &[Num("3"), Empty, Num("1E-07"), Empty, Empty, Empty],
                ],
            ),
            ("Other", &[&[Text("x")], &[Text("y")]]),
        ]);
        let f = TempFile::new("w.xlsx", &bytes);
        assert_eq!(sheet_names(&f.0.path).unwrap(), ["Data", "Other"]);
        let rows = read_all(&f, None).unwrap();
        assert_eq!(rows[1], ["1", "Anna", "12.5", "2024-03-01", "TRUE", "2024-03-01 14:30:05"]);
        assert_eq!(rows[2], ["2", "Bob & Co", "0.001", "1999-12-31", "FALSE"]);
        assert_eq!(rows[3], ["3", "<null>", "0.0000001"]);
        assert_eq!(read_all(&f, Some("Other")).unwrap(), [["x"], ["y"]]);
        assert!(read_all(&f, Some("None")).unwrap_err().to_string().contains("\"None\" was not found"));

        let p = preview(&f.0, &Default::default()).unwrap();
        let types: Vec<_> = p.columns.iter().map(|c| c.type_name.as_str()).collect();
        assert_eq!(types.join(" "), "INT VARCHAR(16) DECIMAL(9,7) DATE TINYINT(1) DATETIME");
    }

    #[test]
    fn numbers_are_written_out() {
        for (raw, expected) in [
            ("1E-07", Some("0.0000001")),
            ("1.50e1", Some("15.0")),
            ("-2.5E+3", Some("-2500")),
            ("1E28", Some("10000000000000000000000000000")),
            ("1E29", None),
            ("7.9228162514264337593543950335E28", Some("79228162514264337593543950335")),
            ("5.5511151231257827E-17", Some("0.0000000000000000555111512313")),
            ("0.1234567890123456789012345678949E0", Some("0.1234567890123456789012345679")),
            ("1E-400", Some("0.0000000000000000000000000000")),
            ("0E5", Some("0")),
            ("E5", None),
            ("1E", None),
            ("#REF!E", None),
        ] {
            assert_eq!(plain_decimal(raw).as_deref(), expected, "{raw}");
        }
    }

    #[test]
    fn dates_round_to_seconds() {
        let epoch = NaiveDate::from_ymd_opt(1899, 12, 30).unwrap();
        let t = |serial| date_time(epoch, serial).map(|t| t.to_string());
        assert_eq!(t(45352.999999999).as_deref(), Some("2024-03-02 00:00:00"));
        assert_eq!(t(0.5).as_deref(), Some("1899-12-30 12:00:00"));
        assert_eq!(t(-1.25).as_deref(), Some("1899-12-28 18:00:00"));
        assert_eq!((t(1e300), t(f64::NAN), t(3e6)), (None, None, None));
        assert_eq!((column_index("A1"), column_index("AB12"), column_index("7")), (Some(0), Some(27), None));
    }

    #[test]
    fn hostile_and_damaged_workbooks_are_refused() {
        let sheet = |xml: &str| TempFile::new("x.xlsx", &book(&[("S", &format!("<worksheet><sheetData>{xml}</sheetData></worksheet>"))], "", ""));
        let error = |f: TempFile| read_all(&f, None).unwrap_err().to_string();
        assert!(error(sheet(r#"<row><c r="ZZZZZZ1"><v>1</v></c></row>"#)).contains("too many columns"));
        assert!(error(sheet("<row><c t=\"str\"><v>&lol;</v></c></row>")).contains("damaged"));
        assert!(error(sheet("<row><c><v>1</v></c>")).contains("damaged"));
        assert!(error(TempFile::new("x.xlsx", b"PK\x03\x04 nothing")).contains("damaged"));
        let dtd = r#"<!DOCTYPE x [<!ENTITY a "aaaaaaaaaa">]><worksheet><sheetData/></worksheet>"#;
        assert!(error(TempFile::new("x.xlsx", &book(&[("S", dtd)], "", ""))).contains("document type"));
        let odd = sheet(r#"<row/><row><c t="str"><v><![CDATA[<a>]]>&#x41;&amp;</v></c><c t="s"><v>9</v></c><c/></row>"#);
        assert_eq!(read_all(&odd, None).unwrap(), [["<a>A&", "<null>", "<null>"]]);
    }
}
