//! Bits shared by the readers of XML files.

use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesRef, BytesStart};
use quick_xml::{Error, XmlVersion};

/// An attribute's value.
pub fn attribute(e: &BytesStart, name: &str) -> Result<Option<String>, Error> {
    Ok(match e.try_get_attribute(name)? {
        Some(a) => Some(a.normalized_value(XmlVersion::Implicit1_0)?.into_owned()),
        None => None,
    })
}

/// Appends what `&amp;`, `&#x41;` and the like stand for. Entities a document defines itself are not expanded, so
/// a small file can't grow into a huge text: they are an error.
pub fn push_reference(out: &mut String, r: &BytesRef) -> Result<(), Error> {
    match r.resolve_char_ref()? {
        Some(c) => out.push(c),
        None => out.push_str(resolve_predefined_entity(r).ok_or_else(|| {
            let name: &str = r;
            Error::Escape(quick_xml::escape::EscapeError::UnrecognizedEntity(0..name.len(), name.to_string()))
        })?),
    }
    Ok(())
}
