//! Small helpers shared by several modules.

/// `n` random bytes from the operating system.
pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("the operating system provides random numbers");
    b
}

pub fn hex_lower(bytes: &[u8]) -> String {
    hex(bytes, b"0123456789abcdef")
}

pub fn hex_upper(bytes: &[u8]) -> String {
    hex(bytes, b"0123456789ABCDEF")
}

fn hex(bytes: &[u8], digits: &[u8; 16]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(digits[(b >> 4) as usize] as char);
        s.push(digits[(b & 15) as usize] as char);
    }
    s
}

/// A new random identifier: 32 lower-case hex digits.
pub fn new_id() -> String {
    hex_lower(&random_bytes(16))
}

/// "s" unless there is exactly one.
pub fn plural(n: impl Into<i128>) -> &'static str {
    if n.into() == 1 { "" } else { "s" }
}

/// Unix time in milliseconds.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The user's home directory.
pub fn home_dir() -> Option<std::path::PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).filter(|v| !v.is_empty()).map(Into::into)
}

pub fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Length in UTF-16 units, as the page counts characters.
pub fn utf16_len(s: &str) -> usize {
    if s.is_ascii() { s.len() } else { s.encode_utf16().count() }
}

/// The start of a text, at most `max` UTF-16 units long.
pub fn cut_utf16(s: &str, max: usize) -> &str {
    let mut units = 0;
    let end = s.char_indices().find(|(_, c)| {
        units += c.len_utf16();
        units > max
    });
    end.map_or(s, |(i, _)| &s[..i])
}

/// A key under which texts that only differ in upper and lower case are equal.
pub fn fold_case(s: &str) -> String {
    s.chars()
        .map(|c| {
            let mut upper = c.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(u), None) => u,
                _ => c, // ß and the like have no single upper-case letter
            }
        })
        .collect()
}

/// A number with thousands separators: 1,234,567.
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() * 4 / 3);
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

/// Writes a warning to the console.
pub fn warn(message: impl std::fmt::Display) {
    eprintln!("warn: {message}");
}

/// Deserializers for numbers that may arrive as JSON strings ("3306"), as form fields do.
pub mod lenient {
    use serde::{Deserialize, Deserializer, de::Error};
    use serde_json::Value;

    pub fn number<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(d: D) -> Result<T, D::Error> {
        let v = Value::deserialize(d)?;
        let v = match &v {
            Value::String(s) => s.trim().parse::<serde_json::Number>().map(Value::Number).map_err(D::Error::custom)?,
            _ => v,
        };
        serde_json::from_value(v).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_are_cut_between_characters() {
        assert_eq!((cut_utf16("zażółć", 3), cut_utf16("ab", 5), cut_utf16("a😀b", 2)), ("zaż", "ab", "a"));
        assert_eq!((utf16_len("a😀"), utf16_len("abc")), (3, 3));
    }

    #[test]
    fn case_is_folded_letter_by_letter() {
        assert_eq!(fold_case("Ażß"), fold_case("aŻß"));
        assert_ne!(fold_case("ß"), fold_case("SS"));
    }

    #[test]
    fn thousands_are_separated() {
        for (n, s) in [(0, "0"), (999, "999"), (1000, "1,000"), (1234567, "1,234,567")] {
            assert_eq!(thousands(n), s);
        }
    }
}
