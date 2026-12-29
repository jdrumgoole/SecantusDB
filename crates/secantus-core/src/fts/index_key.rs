//! The term of a text index's key, as mongod 8.2.11 writes it: a term of up
//! to 224 bytes whole; a longer one as its first 224 bytes, wherever they end,
//! and the MD5 of the whole of it in hex.

use bson::Bson;
use md5::{Digest, Md5};

const WHOLE: usize = 224;

/// The value a text index's key holds for `term`.
pub fn key_term(term: &str) -> Bson {
    if term.len() <= WHOLE {
        return Bson::String(term.to_string());
    }
    let mut key = term.as_bytes()[..WHOLE].to_vec();
    for byte in Md5::digest(term.as_bytes()) {
        key.extend_from_slice(format!("{byte:02x}").as_bytes());
    }
    match String::from_utf8(key) {
        Ok(key) => Bson::String(key),
        // The cut fell inside a character: mongod keeps the bytes.
        Err(e) => crate::bsondoc::invalid_utf8(e.into_bytes()),
    }
}
