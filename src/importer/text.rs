//! Text files in the usual encodings, read as a stream.

use crate::error::{Error, Result};
use encoding_rs::{Encoding, REPLACEMENT, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};
use std::fs::File;
use std::io::{self, BufRead, Read};
use std::path::Path;

/// The encodings offered to the user.
pub const ENCODINGS: [&str; 7] = ["utf-8", "utf-16le", "utf-16be", "windows-1250", "windows-1252", "iso-8859-1", "iso-8859-2"];

/// How much of a file is looked at to find out its encoding.
const SAMPLE: u64 = 1 << 20;
const BLOCK: usize = 1 << 16;

/// A text encoding and the name it is reported with.
#[derive(Debug, Clone, PartialEq)]
pub struct Charset {
    pub name: String,
    coding: Coding,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Coding {
    Known(&'static Encoding),
    /// ISO-8859-1 proper; browsers (and encoding_rs) read it as Windows-1252.
    Latin1,
    Utf32 {
        big_endian: bool,
    },
}

impl Charset {
    fn new(name: &str, coding: Coding) -> Self {
        Charset { name: name.to_string(), coding }
    }

    pub fn utf8() -> Self {
        Self::new("utf-8", Coding::Known(UTF_8))
    }

    pub fn by_name(name: &str) -> Result<Self> {
        Ok(match name.to_lowercase().as_str() {
            "utf-8" | "utf8" => Self::utf8(),
            "utf-16" | "utf-16le" => Self::new("utf-16", Coding::Known(UTF_16LE)),
            "utf-16be" => Self::new("utf-16BE", Coding::Known(UTF_16BE)),
            "iso-8859-1" | "latin1" => Self::new("iso-8859-1", Coding::Latin1),
            _ => match Encoding::for_label(name.as_bytes()) {
                Some(e) if e != REPLACEMENT => Self::new(&e.name().to_lowercase(), Coding::Known(e)),
                _ => return Err(Error::api(format!("Unknown encoding: {name}"))),
            },
        })
    }

    /// By the byte order mark, else UTF-8 when the start of the file is valid UTF-8, else Windows-1252.
    pub fn detect(path: &Path) -> Result<Self> {
        let mut start = vec![];
        File::open(path)?.take(SAMPLE).read_to_end(&mut start)?;
        Ok(match start.as_slice() {
            [0xFF, 0xFE, ..] => Self::new("utf-16", Coding::Known(UTF_16LE)),
            [0xFE, 0xFF, ..] => Self::new("utf-16BE", Coding::Known(UTF_16BE)),
            s => match std::str::from_utf8(s) {
                Ok(_) => Self::utf8(),
                // A character cut off at the end of the sample.
                Err(e) if e.error_len().is_none() && s.len() as u64 == SAMPLE => Self::utf8(),
                Err(_) => Self::new("windows-1252", Coding::Known(WINDOWS_1252)),
            },
        })
    }
}

impl Coding {
    /// The encoding a byte order mark stands for, and the mark's length.
    fn from_mark(start: &[u8]) -> Option<(Self, usize)> {
        Some(match start {
            [0xEF, 0xBB, 0xBF, ..] => (Coding::Known(UTF_8), 3),
            [0xFF, 0xFE, 0, 0, ..] => (Coding::Utf32 { big_endian: false }, 4),
            [0, 0, 0xFE, 0xFF, ..] => (Coding::Utf32 { big_endian: true }, 4),
            [0xFF, 0xFE, ..] => (Coding::Known(UTF_16LE), 2),
            [0xFE, 0xFF, ..] => (Coding::Known(UTF_16BE), 2),
            _ => return None,
        })
    }

    fn decoder(self) -> Decoder {
        match self {
            Coding::Known(e) => Decoder::Known(e.new_decoder_without_bom_handling()),
            Coding::Latin1 => Decoder::Latin1,
            Coding::Utf32 { big_endian } => Decoder::Utf32 { big_endian, rest: vec![] },
        }
    }
}

enum Decoder {
    Known(encoding_rs::Decoder),
    Latin1,
    Utf32 { big_endian: bool, rest: Vec<u8> },
}

impl Decoder {
    /// Appends decoded text; invalid bytes become U+FFFD.
    fn decode(&mut self, bytes: &[u8], last: bool, out: &mut String) {
        match self {
            Decoder::Known(d) => {
                out.reserve(d.max_utf8_buffer_length(bytes.len()).unwrap_or(bytes.len() * 3 + 16));
                let _ = d.decode_to_string(bytes, out, last); // the buffer has room for everything
            }
            Decoder::Latin1 => out.extend(bytes.iter().map(|b| *b as char)),
            Decoder::Utf32 { big_endian, rest } => {
                rest.extend_from_slice(bytes);
                let (units, tail) = rest.as_chunks::<4>();
                out.extend(units.iter().map(|u| {
                    let code = if *big_endian { u32::from_be_bytes(*u) } else { u32::from_le_bytes(*u) };
                    char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)
                }));
                let tail = tail.to_vec();
                if last && !tail.is_empty() {
                    out.push(char::REPLACEMENT_CHARACTER);
                }
                *rest = tail;
            }
        }
    }
}

/// Decodes a stream of bytes. A byte order mark wins over the given encoding and is not part of the text.
/// As a [`BufRead`] it gives the text as UTF-8.
pub struct TextReader {
    src: Box<dyn Read + Send>,
    decoder: Decoder,
    raw: Vec<u8>,
    text: String,
    pos: usize,
    eof: bool,
    /// How many bytes may still be read, see [`TextReader::allow`].
    allowance: u64,
}

impl TextReader {
    pub fn new(mut src: Box<dyn Read + Send>, charset: &Charset) -> io::Result<Self> {
        let mut start = vec![];
        src.by_ref().take(4).read_to_end(&mut start)?;
        let (coding, mark) = Coding::from_mark(&start).unwrap_or((charset.coding, 0));
        let mut decoder = coding.decoder();
        let mut text = String::new();
        decoder.decode(&start[mark..], false, &mut text);
        Ok(TextReader { src, decoder, raw: vec![0; BLOCK], text, pos: 0, eof: false, allowance: u64::MAX })
    }

    pub fn open(path: &Path, charset: &Charset) -> io::Result<Self> {
        Self::new(Box::new(File::open(path)?), charset)
    }

    /// Reading fails once `bytes` more bytes were read. Renewed for every record, it bounds the memory one can take.
    pub fn allow(&mut self, bytes: u64) {
        self.allowance = bytes;
    }

    /// Makes sure that there is text at hand, unless the file has ended.
    fn fill(&mut self) -> io::Result<()> {
        while self.pos >= self.text.len() && !self.eof {
            let n = match self.src.read(&mut self.raw) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            self.allowance = self.allowance.checked_sub(n as u64).ok_or_else(|| io::Error::other("The file has too much data in one place."))?;
            self.eof = n == 0;
            self.text.clear();
            self.pos = 0;
            self.decoder.decode(&self.raw[..n], self.eof, &mut self.text);
        }
        Ok(())
    }

    /// The text that is at hand; empty only at the end.
    pub fn chunk(&mut self) -> io::Result<&str> {
        self.fill()?;
        Ok(&self.text[self.pos..])
    }

    pub fn peek(&mut self) -> io::Result<Option<char>> {
        Ok(self.chunk()?.chars().next())
    }

    /// Moves on by `bytes` bytes of the current chunk.
    pub fn skip(&mut self, bytes: usize) {
        self.pos += bytes;
    }
}

impl Read for TextReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.fill_buf()?.read(buf)?; // may end inside a character
        self.skip(n);
        Ok(n)
    }
}

impl BufRead for TextReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.fill()?;
        Ok(&self.text.as_bytes()[self.pos..])
    }
    fn consume(&mut self, n: usize) {
        self.skip(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8], charset: &str) -> String {
        let mut out = String::new();
        let src = Box::new(io::Cursor::new(bytes.to_vec()));
        TextReader::new(src, &Charset::by_name(charset).unwrap()).unwrap().read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn decodes_with_the_given_encoding_unless_there_is_a_byte_order_mark() {
        let cases: &[(&[u8], &str, &str)] = &[
            (b"za\xbf\xf3\xb3\xe6", "windows-1250", "zażółć"),
            (b"\x80\xe9", "iso-8859-1", "\u{80}é"),
            (b"\x80\x81", "windows-1252", "€\u{81}"),
            (b"a\xffb", "utf-8", "a\u{fffd}b"),
            (b"\xef\xbb\xbf\xc5\xbc", "windows-1250", "ż"),
            (b"a\0b\0", "utf-16le", "ab"),
            (b"\xfe\xff\0a", "utf-8", "a"),
            (b"\xff\xfea\0\0\xd8b\0", "utf-8", "a\u{fffd}b"),
            (b"\xff\xfe\0\0a\0\0\0", "utf-8", "a"),
            (b"", "utf-8", ""),
        ];
        for (bytes, charset, text) in cases {
            assert_eq!(&decode(bytes, charset), text, "{bytes:x?}");
        }
        let long = "ż€😀".repeat(50_000);
        assert_eq!(decode(long.as_bytes(), "utf-8"), long);
        assert!(Charset::by_name("klingon").unwrap_err().to_string().contains("Unknown encoding: klingon"));
    }

    #[test]
    fn the_allowance_limits_what_is_read() {
        let mut r = TextReader::new(Box::new(io::repeat(b'x')), &Charset::utf8()).unwrap();
        r.allow(1 << 20);
        assert!(r.read_to_string(&mut String::new()).is_err());
    }
}
