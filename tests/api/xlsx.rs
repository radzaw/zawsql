//! Builds small .xlsx workbooks the way Excel writes them (shared strings, styles, date serials).

use chrono::{NaiveDate, NaiveDateTime};
use std::io::{Cursor, Write};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub enum Cell<'a> {
    /// A shared string.
    Text(&'a str),
    /// A string stored in the cell.
    Inline(&'a str),
    /// A number, as it is written in the file.
    Num(&'a str),
    Bool(bool),
    /// "2024-03-01", or with a time "2024-03-01 14:30:05": a serial number with a date (or date-time) style.
    Date(&'a str),
    /// No cell at all.
    Empty,
}

pub type Rows<'a> = &'a [&'a [Cell<'a>]];

pub fn workbook(sheets: &[(&str, Rows)]) -> Vec<u8> {
    let mut shared: Vec<&str> = vec![];
    let sheets: Vec<(&str, String)> = sheets.iter().map(|(name, rows)| (*name, sheet(rows, &mut shared))).collect();
    let sheets: Vec<(&str, &str)> = sheets.iter().map(|(name, xml)| (*name, xml.as_str())).collect();
    let strings: String = shared.iter().map(|s| format!("<si><t xml:space=\"preserve\">{}</t></si>", escape(s))).collect();
    // Style 0: general; 1: built-in date (14); 2: custom date-time (164).
    let styles = r#"<numFmts count="1"><numFmt numFmtId="164" formatCode="yyyy\-mm\-dd\ hh:mm:ss"/></numFmts><cellXfs count="3"><xf numFmtId="0"/><xf numFmtId="14" applyNumberFormat="1"/><xf numFmtId="164" applyNumberFormat="1"/></cellXfs>"#;
    book(&sheets, &strings, styles)
}

/// A workbook of raw worksheet XML, shared strings and styles.
pub fn book(sheets: &[(&str, &str)], strings: &str, styles: &str) -> Vec<u8> {
    const HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;
    const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    const RELS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let mut zip = ZipWriter::new(Cursor::new(vec![]));
    let mut add = |path: &str, xml: &str| {
        zip.start_file(path, SimpleFileOptions::default()).unwrap();
        zip.write_all(format!("{HEAD}{xml}").as_bytes()).unwrap();
    };
    let mut list = String::new();
    let mut rels = String::new();
    for (i, (name, xml)) in sheets.iter().enumerate() {
        let n = i + 1;
        list += &format!(r#"<sheet name="{}" sheetId="{n}" r:id="rId{n}"/>"#, escape(name));
        rels += &format!(r#"<Relationship Id="rId{n}" Type="{RELS}/worksheet" Target="worksheets/sheet{n}.xml"/>"#);
        add(&format!("xl/worksheets/sheet{n}.xml"), xml);
    }
    add(
        "[Content_Types].xml",
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/></Types>"#,
    );
    add("xl/workbook.xml", &format!(r#"<workbook xmlns="{MAIN}" xmlns:r="{RELS}"><workbookPr/><sheets>{list}</sheets></workbook>"#));
    add(
        "xl/_rels/workbook.xml.rels",
        &format!(r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{rels}</Relationships>"#),
    );
    add("xl/styles.xml", &format!(r#"<styleSheet xmlns="{MAIN}">{styles}</styleSheet>"#));
    add("xl/sharedStrings.xml", &format!(r#"<sst xmlns="{MAIN}">{strings}</sst>"#));
    zip.finish().unwrap().into_inner()
}

fn sheet<'a>(rows: Rows<'a>, shared: &mut Vec<&'a str>) -> String {
    let mut xml = String::from(r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#);
    for (r, row) in rows.iter().enumerate() {
        xml += &format!("<row r=\"{}\">", r + 1);
        for (c, cell) in row.iter().enumerate() {
            let at = format!("{}{}", (b'A' + c as u8) as char, r + 1);
            xml += &match *cell {
                Cell::Empty => continue,
                Cell::Text(s) => {
                    let i = shared.iter().position(|x| *x == s).unwrap_or_else(|| {
                        shared.push(s);
                        shared.len() - 1
                    });
                    format!(r#"<c r="{at}" t="s"><v>{i}</v></c>"#)
                }
                Cell::Inline(s) => format!(r#"<c r="{at}" t="inlineStr"><is><t>{}</t></is></c>"#, escape(s)),
                Cell::Num(n) => format!(r#"<c r="{at}"><v>{n}</v></c>"#),
                Cell::Bool(b) => format!(r#"<c r="{at}" t="b"><v>{}</v></c>"#, b as u8),
                Cell::Date(d) => {
                    let (style, text) = if d.len() > 10 { (2, d.to_string()) } else { (1, format!("{d} 00:00:00")) };
                    let t = NaiveDateTime::parse_from_str(&text, "%Y-%m-%d %H:%M:%S").unwrap();
                    let epoch = NaiveDate::from_ymd_opt(1899, 12, 30).unwrap().and_hms_opt(0, 0, 0).unwrap();
                    let serial = (t - epoch).num_seconds() as f64 / 86400.0;
                    format!(r#"<c r="{at}" s="{style}"><v>{serial}</v></c>"#)
                }
            };
        }
        xml += "</row>";
    }
    xml + "</sheetData></worksheet>"
}

fn escape(s: &str) -> String {
    quick_xml::escape::escape(s).into_owned()
}
