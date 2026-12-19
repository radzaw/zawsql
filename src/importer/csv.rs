//! CSV files.

use super::text::TextReader;
use super::{RECORD_LIMIT, Row};
use crate::error::Result;
use crate::util;
use std::collections::BTreeMap;
use std::io::{self, Cursor};

/// The start of a file used to find out its delimiter, in characters.
pub const DELIMITER_SAMPLE: usize = 64 * 1024;

/// RFC 4180 CSV: quoted fields with doubled quotes and line breaks; any delimiter; blank lines skipped.
pub struct CsvReader {
    input: TextReader,
    delimiter: char,
    quote: Option<char>,
}

impl CsvReader {
    pub fn new(input: TextReader, delimiter: char, quote: Option<char>) -> Self {
        CsvReader { input, delimiter, quote }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Row>> {
        loop {
            self.input.allow(RECORD_LIMIT);
            match self.record()? {
                Some(r) if matches!(r.as_slice(), [f] if f.is_empty()) => {}
                r => return Ok(r.map(|fields| fields.into_iter().map(Some).collect())),
            }
        }
    }

    fn record(&mut self) -> io::Result<Option<Vec<String>>> {
        if self.input.peek()?.is_none() {
            return Ok(None);
        }
        let mut fields = vec![];
        loop {
            fields.push(self.field()?);
            match self.input.peek()? {
                Some(c) if c == self.delimiter => self.input.skip(c.len_utf8()),
                Some(c) => {
                    self.input.skip(c.len_utf8());
                    if c == '\r' && self.input.peek()? == Some('\n') {
                        self.input.skip(1);
                    }
                    return Ok(Some(fields));
                }
                None => return Ok(Some(fields)),
            }
        }
    }

    /// Reads up to the delimiter or line break that ends the field (and leaves it there).
    fn field(&mut self) -> io::Result<String> {
        let mut out = String::new();
        // Only at the start of a field: a quote further on is just text.
        if let Some(q) = self.quote
            && self.input.peek()? == Some(q)
        {
            self.input.skip(q.len_utf8());
            while self.take_until(&mut out, |c| c == q)? {
                self.input.skip(q.len_utf8());
                if self.input.peek()? != Some(q) {
                    break;
                }
                self.input.skip(q.len_utf8());
                out.push(q);
            }
        }
        let delimiter = self.delimiter;
        self.take_until(&mut out, |c| c == delimiter || c == '\r' || c == '\n')?;
        Ok(out)
    }

    /// Appends text up to a character that ends it; false when the file ends first.
    fn take_until(&mut self, out: &mut String, end: impl Fn(char) -> bool) -> io::Result<bool> {
        loop {
            let chunk = self.input.chunk()?;
            if chunk.is_empty() {
                return Ok(false);
            }
            let found = chunk.find(&end);
            let n = found.unwrap_or(chunk.len());
            out.push_str(&chunk[..n]);
            self.input.skip(n);
            if found.is_some() {
                return Ok(true);
            }
        }
    }
}

/// The candidate (, ; tab |) that splits the first records into the most consistent number of fields.
pub fn detect_delimiter(sample: &str, quote: Option<char>) -> Result<char> {
    let cut_off = util::utf16_len(sample) >= DELIMITER_SAMPLE;
    let mut best = (0.0, ',');
    for candidate in [',', ';', '\t', '|'] {
        let text = TextReader::new(Box::new(Cursor::new(sample.as_bytes().to_vec())), &super::text::Charset::utf8())?;
        let mut rows = CsvReader::new(text, candidate, quote);
        let mut counts = vec![];
        while counts.len() < 50
            && let Some(row) = rows.next()?
        {
            counts.push(row.len());
        }
        if counts.len() > 1 && cut_off {
            counts.pop(); // may be incomplete
        }
        let mut frequency = BTreeMap::new();
        for n in &counts {
            *frequency.entry(*n).or_insert(0usize) += 1;
        }
        // The most frequent number of fields, the larger one of equally frequent ones.
        let Some((fields, times)) = frequency.into_iter().max_by_key(|(fields, times)| (*times, *fields)) else { continue };
        let score = times as f64 / counts.len() as f64 * 1000.0 + fields as f64;
        if fields >= 2 && score > best.0 {
            best = (score, candidate);
        }
    }
    Ok(best.1)
}

/// The first characters of a text, for [`detect_delimiter`].
pub fn sample(mut text: TextReader) -> Result<String> {
    let mut out = String::new();
    let mut left = DELIMITER_SAMPLE;
    while left > 0 {
        let chunk = text.chunk()?;
        let part = util::cut_utf16(chunk, left);
        if part.is_empty() {
            break;
        }
        left -= util::utf16_len(part);
        out.push_str(part);
        let n = part.len();
        text.skip(n);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::text::Charset;
    use super::*;

    fn rows(csv: &str, delimiter: char, quote: Option<char>) -> Vec<Vec<String>> {
        let text = TextReader::new(Box::new(Cursor::new(csv.as_bytes().to_vec())), &Charset::utf8()).unwrap();
        let mut r = CsvReader::new(text, delimiter, quote);
        std::iter::from_fn(|| r.next().unwrap()).map(|row| row.into_iter().map(Option::unwrap).collect()).collect()
    }

    #[test]
    fn handles_quotes_line_breaks_doubled_quotes_and_blank_lines() {
        let csv = "a,b,c\r\n1,\"x, y\",\"say \"\"hi\"\"\"\n\n2,\"two\nlines\",\r\n3,plain\"quote,\"\"";
        let r = rows(csv, ',', Some('"'));
        assert_eq!(r.len(), 4);
        assert_eq!(r[1], ["1", "x, y", "say \"hi\""]);
        assert_eq!(r[2], ["2", "two\nlines", ""]);
        assert_eq!(r[3], ["3", "plain\"quote", ""]); // a quote inside an unquoted field is just text
        assert_eq!(rows("'a;b';c", ';', Some('\''))[0], ["a;b", "c"]);
        assert_eq!(rows("\"a\tb\"", '\t', None)[0], ["\"a", "b\""]);
    }

    #[test]
    fn handles_odd_endings() {
        for (csv, expected) in [
            ("a,", vec![vec!["a", ""]]),
            ("a,b\r", vec![vec!["a", "b"]]),
            ("\"a\"b\"c\",d", vec![vec!["ab\"c\"", "d"]]),
            ("\"open,\nnever closed", vec![vec!["open,\nnever closed"]]),
            ("\r\n\"\"\n,\n", vec![vec!["", ""]]),
            ("", vec![]),
        ] {
            assert_eq!(rows(csv, ',', Some('"')), expected, "{csv:?}");
        }
        assert_eq!(rows("a→b", '→', None)[0], ["a", "b"]);
    }

    #[test]
    fn delimiter_is_detected() {
        for (sample, expected) in [
            ("id,name,price\n1,Ann,2.5\n2,Bob,3\n", ','),
            ("id;name;price\n1;\"Ann, Jr\";2,5\n2;Bob;3\n", ';'),
            ("id\tname\n1\tAnn\n", '\t'),
            ("a|b|c\n1|2|3\n", '|'),
            ("no delimiter", ','),
        ] {
            assert_eq!(detect_delimiter(sample, Some('"')).unwrap(), expected, "{sample:?}");
        }
    }
}
