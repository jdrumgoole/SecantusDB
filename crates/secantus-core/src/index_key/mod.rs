//! Index keys: byte strings whose plain byte order is the order of the values they stand for.
//!
//! A key is one code per indexed field, an end byte and, in most indexes, the id of the record.
//! What the sorted bytes cannot tell apart without breaking the order (is this 1 an int or a
//! double?) goes into a *type note*, stored beside the key.
//!
//! - [`write`](self) side: [`KeyWriter`], in `write.rs`; read side in `read.rs`.
//! - `number.rs` holds the one order shared by ints, longs, doubles and decimals, and
//!   `exact.rs` the exact arithmetic that decimals need there.
//! - `raw.rs` writes values that are still BSON, because `bson` cannot hold their text.
//! - `note.rs` packs type notes, `record_id.rs` the ids at the end of a key.

// `resume_token` reads the same bytes with other rules, and shares these.
pub(crate) mod exact;
pub(crate) mod note;
pub(crate) mod number;
pub(crate) mod raw;
mod read;
mod read_back;
mod record_id;
mod write;

#[cfg(test)]
mod tests;

use bson::Bson;
use std::borrow::Cow;
use std::fmt;

pub use note::note_len;
pub use read::{fields_len, read_fields};
pub use read_back::misread;
pub use record_id::{read_number_id, split_bytes_id, split_number_id};
pub use write::{class_byte, KeyWriter};

/// Containers inside containers that are still written and read. Documents are limited to fewer
/// levels than this, so only damaged or hostile keys meet it, and it bounds the recursion.
const MAX_DEPTH: usize = 200;

/// The first byte of a field code (inverted with the rest of it in a descending field). The
/// numbers between [`class::NAN`] and [`class::OVER_LONG`] are split up in `number.rs`.
pub mod class {
    pub const MIN_KEY: u8 = 0x0a;
    pub const UNDEFINED: u8 = 0x0f;
    pub const NULL: u8 = 0x14;
    pub const NAN: u8 = 0x1e;
    /// Magnitudes no 64-bit integer reaches; the last class of numbers.
    pub const OVER_LONG: u8 = 0x33;
    pub const TEXT: u8 = 0x3c;
    pub const DOCUMENT: u8 = 0x46;
    pub const ARRAY: u8 = 0x50;
    pub const BINARY: u8 = 0x5a;
    pub const OBJECT_ID: u8 = 0x64;
    pub const FALSE: u8 = 0x6e;
    pub const TRUE: u8 = 0x6f;
    pub const DATE: u8 = 0x78;
    pub const TIMESTAMP: u8 = 0x82;
    pub const REGEX: u8 = 0x8c;
    pub const POINTER: u8 = 0x96;
    pub const CODE: u8 = 0xa0;
    pub const SCOPED_CODE: u8 = 0xaa;
    pub const MAX_KEY: u8 = 0xf0;

    /// The byte written before the name of a document's element: one per *type*, so that
    /// documents compare by type, then name, then value.
    pub fn before_name(first_code_byte: u8) -> u8 {
        match first_code_byte {
            NAN..=OVER_LONG => NAN,
            TRUE => FALSE,
            other => other,
        }
    }
}

/// The `v` of the index: how its keys hold numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyVersion {
    One,
    Two,
}

/// The BSON type bytes that [`Text::raw_value`] deals in.
pub(crate) mod raw_type {
    pub const REGEX: u8 = 0x0b;
    pub const POINTER: u8 = 0x0c;
    pub const CODE: u8 = 0x0d;
    pub const SYMBOL: u8 = 0x0e;
    pub const SCOPED_CODE: u8 = 0x0f;
}

/// Which fields are descending. Up to 32 fields; the rest are ascending.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Directions(u32);

impl Directions {
    pub const ASCENDING: Self = Self(0);

    /// From the numbers of an index definition: negative means descending.
    pub fn new(dirs: &[i32]) -> Self {
        let descending = dirs.iter().take(32).enumerate().filter(|(_, d)| **d < 0);
        Self(descending.fold(0, |bits, (i, _)| bits | 1 << i))
    }

    /// What every byte of this field's code is xor-ed with.
    fn flip(self, field: usize) -> u8 {
        if field < 32 && self.0 >> field & 1 == 1 {
            0xff
        } else {
            0
        }
    }
}

/// How the caller's engine stores text the `bson` crate has no value for.
pub trait Text {
    /// The bytes of a string value; `None` if `v` is not a string. An engine may have values
    /// that stand for a string that is not UTF-8 (they look like a document).
    fn string_bytes<'a>(&self, v: &'a Bson) -> Option<&'a [u8]> {
        match v {
            Bson::String(s) => Some(s.as_bytes()),
            _ => None,
        }
    }

    /// The string value of these bytes, whether UTF-8 or not.
    fn string_value(&self, bytes: Vec<u8>) -> Bson {
        Bson::String(match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        })
    }

    /// A string's comparison bytes in a collated index; `None`: not collated.
    fn collate(&self, _text: &[u8]) -> Option<Vec<u8>> {
        None
    }

    /// The bytes of an element's name. The engine's names may be escaped; `None`: no name.
    /// A NUL ends the name in a key, so this must be `None` for bytes that hold one: they are
    /// not looked through a second time.
    fn name_bytes<'a>(&self, name: &'a str) -> Option<Cow<'a, [u8]>> {
        (!name.as_bytes().contains(&0)).then_some(Cow::Borrowed(name.as_bytes()))
    }

    /// The name of these bytes; `None` if the engine has none for them.
    fn name_value(&self, bytes: Vec<u8>) -> Option<String> {
        String::from_utf8(bytes).ok()
    }

    /// A regex, DBPointer, code, symbol or code with scope with text that is not UTF-8: its
    /// BSON type byte (0x0b..=0x0f) and the bytes of its BSON value. Only asked of documents,
    /// which is what the engine's value looks like.
    fn raw_value<'a>(&self, _v: &'a Bson) -> Option<(u8, &'a [u8])> {
        None
    }

    /// The value of such a type and bytes; `None` if the engine has none for them.
    // The engine makes the value, so it needs `self`.
    #[allow(clippy::wrong_self_convention)]
    fn from_raw_value(&self, _bson_type: u8, _bytes: Vec<u8>) -> Option<Bson> {
        None
    }
}

/// Strings as the `bson` crate has them, not collated.
pub struct Plain;

impl Text for Plain {}

/// Where a key lies relative to the entries that have its fields. The end byte is never
/// inverted; the two outer ones are only used to search, never stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    /// The end of a stored key.
    Exact,
    /// Just before every entry with these fields.
    Before,
    /// Just after every entry with these fields.
    After,
}

impl Edge {
    fn byte(self) -> u8 {
        match self {
            Edge::Before => 0x01,
            Edge::Exact => 0x04,
            Edge::After => 0xfe,
        }
    }

    /// No field code starts with one of these bytes, inverted or not, so an end byte is
    /// recognised without knowing how many fields there are.
    fn is_end(byte: u8) -> bool {
        matches!(byte, 0x01 | 0x04 | 0xfe)
    }
}

/// Why a key could not be written or read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// A decimal in a version 1 key.
    DecimalInVersionOne,
    /// A value that has no key, or a key whose value `bson` cannot hold.
    Unsupported(&'static str),
    /// Bytes that are not a key.
    Malformed(&'static str),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyError::DecimalInVersionOne => {
                f.write_str("Index version does not support NumberDecimal")
            }
            KeyError::Unsupported(why) => write!(f, "value has no index key: {why}"),
            KeyError::Malformed(why) => write!(f, "malformed index key: {why}"),
        }
    }
}

impl std::error::Error for KeyError {}
