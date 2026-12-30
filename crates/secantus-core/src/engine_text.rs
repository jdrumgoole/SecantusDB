//! How this engine holds text the `bson` crate has no value for, told to the modules that write
//! and measure bytes: index keys ([`crate::index_key`]) and update entries
//! ([`crate::update_log`]). The forms themselves are [`crate::bsondoc`]'s.

use std::borrow::Cow;

use bson::Bson;

use crate::bsondoc;
use crate::collation::{self, Collation};
use crate::resume_token::{Refused, Token};

/// The engine's text, collated in an index that has a collation.
#[derive(Clone, Copy, Default)]
pub struct EngineText<'c> {
    pub collation: Option<&'c Collation>,
}

impl<'c> EngineText<'c> {
    /// Strings compared by their bytes.
    pub const PLAIN: EngineText<'static> = EngineText { collation: None };

    pub fn collated(collation: Option<&'c Collation>) -> Self {
        EngineText { collation }
    }
}

/// [`crate::resume_token::read`], printing this engine's own values.
pub fn read_resume_token(token: &bson::Document) -> Result<Token, Refused> {
    crate::resume_token::read(token, &crate::index_keys::print_own)
}

impl crate::index_key::Text for EngineText<'_> {
    fn string_bytes<'a>(&self, v: &'a Bson) -> Option<&'a [u8]> {
        bsondoc::str_bytes(v)
    }

    fn string_value(&self, bytes: Vec<u8>) -> Bson {
        bsondoc::string_from_bytes(bytes)
    }

    fn collate(&self, text: &[u8]) -> Option<Vec<u8>> {
        self.collation
            .map(|c| collation::sort_key(&bsondoc::lossy(text), c))
    }

    fn name_bytes<'a>(&self, name: &'a str) -> Option<Cow<'a, [u8]>> {
        bsondoc::key_bytes(name)
    }

    fn name_value(&self, bytes: Vec<u8>) -> Option<String> {
        Some(bsondoc::escape_key(&bytes))
    }

    fn raw_value<'a>(&self, v: &'a Bson) -> Option<(u8, &'a [u8])> {
        bsondoc::as_raw_text(v)
    }

    fn from_raw_value(&self, bson_type: u8, bytes: Vec<u8>) -> Option<Bson> {
        Some(bsondoc::raw_text(bson_type, bytes))
    }
}

impl crate::hashed_key::Text for EngineText<'_> {
    fn string_bytes<'a>(&self, v: &'a Bson) -> Option<&'a [u8]> {
        bsondoc::str_bytes(v)
    }

    fn name_bytes<'a>(&self, name: &'a str) -> Cow<'a, [u8]> {
        bsondoc::key_bytes(name).unwrap_or(Cow::Borrowed(name.as_bytes()))
    }

    fn raw_value<'a>(&self, v: &'a Bson) -> Option<(u8, &'a [u8])> {
        bsondoc::as_raw_text(v)
    }

    fn collate(&self, text: &[u8]) -> Option<Vec<u8>> {
        self.collation
            .map(|c| collation::sort_key(&bsondoc::lossy(text), c))
    }
}

impl crate::update_log::Values for EngineText<'_> {
    fn payload_len(&self, v: &Bson) -> Option<usize> {
        // A string's payload has its length before it and a NUL after it.
        bsondoc::as_invalid_utf8(v)
            .map(|bytes| bytes.len() + 5)
            .or_else(|| bsondoc::as_raw_text(v).map(|(_, bytes)| bytes.len()))
    }

    fn name_bytes<'a>(&self, name: &'a str) -> Cow<'a, [u8]> {
        bsondoc::key_bytes(name).unwrap_or(Cow::Borrowed(name.as_bytes()))
    }
}
