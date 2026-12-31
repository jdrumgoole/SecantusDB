//! Reads and writes the compressed column of a time-series bucket, BinData subtype 7.
//!
//! [`Writer`] takes the entries of one field in order and gives the bytes that `mongod` 8.2 gives.
//! [`Reader`] gives the entries back one by one.
//!
//! * `value`: lengths of BSON values, and an object as a flat list of its fields.
//! * `block`: the 8-byte blocks, their tables, and which row a block uses.
//! * `number`: the number that stands for a value, and the scales of doubles.
//! * `stream`: writes the entries of one scalar field.
//! * `section`: writes a run of objects or arrays, one stream for each leaf.
//! * `writer`, `reader`: the whole column.

use std::fmt;

use bson::Bson;

mod block;
mod number;
mod reader;
mod section;
mod stream;
mod value;
mod writer;

pub use reader::{read_all, Reader};
pub(crate) use stream::grown;
pub use writer::Writer;

/// One BSON value as its type byte and its payload bytes: what follows the field name in a document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Element<'a> {
    pub ty: u8,
    pub payload: &'a [u8],
}

/// The same as [`Element`], owned: what reading gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Value {
    pub ty: u8,
    pub payload: Vec<u8>,
}

impl Value {
    pub fn element(&self) -> Element<'_> {
        Element {
            ty: self.ty,
            payload: &self.payload,
        }
    }

    /// The value as `Bson`; `None` when the bytes are no valid value, such as text that is not UTF-8.
    pub fn to_bson(&self) -> Option<Bson> {
        if !value::is_sound(self.ty, &self.payload) {
            return None;
        }
        let length = i32::try_from(self.payload.len().checked_add(7)?).ok()?;
        let mut document = Vec::with_capacity(self.payload.len() + 7);
        document.extend_from_slice(&length.to_le_bytes());
        document.extend_from_slice(&[self.ty, 0]);
        document.extend_from_slice(&self.payload);
        document.push(0);
        crate::bsondoc::from_bytes(&document[..]).ok()?.remove("")
    }
}

/// Why a column cannot be read: the server's error code, and a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub code: i32,
    pub message: String,
}

impl Error {
    fn new(code: i32, message: &str) -> Error {
        Error {
            code,
            message: message.to_string(),
        }
    }

    /// The bytes do not have the form of a column.
    fn malformed() -> Error {
        Error::new(378, "Invalid BSON column")
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for Error {}
