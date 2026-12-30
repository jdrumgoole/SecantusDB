//! Hashed indexes over this engine's values: which specs are hashed, and the
//! number an index holds ([`crate::hashed_key`]).

use bson::Bson;

use crate::collation::Collation;
use crate::engine_text::EngineText;
use crate::hashed_key;

pub use crate::hashed_key::array_on_path;

/// Whether an index spec's field is `"hashed"`.
pub fn is_hashed_spec(v: &Bson) -> bool {
    matches!(v, Bson::String(s) if s == "hashed")
}

/// The key a hashed index holds for a field's value, a `NumberLong`. A
/// missing field is null; a collation's index hashes sort keys of strings.
pub fn index_key(v: Option<&Bson>, collation: Option<&Collation>) -> Bson {
    let text = EngineText::collated(collation);
    Bson::Int64(hashed_key::index_number(v, &text))
}

/// What `$toHashedIndexKey` gives for a value (`None`: missing).
pub fn operator_key(v: Option<&Bson>) -> Bson {
    Bson::Int64(hashed_key::operator_number(v, &EngineText::PLAIN))
}

/// A number as a count: a double loses its fraction, a decimal is rounded
/// half to even, and what is out of range becomes the nearest int64. `None`
/// for what is not a number.
pub fn whole_number(v: &Bson) -> Option<i64> {
    match v {
        // The hash takes 2**63 as its negative; a count does not.
        Bson::Double(d) => Some(*d as i64),
        _ => hashed_key::whole_number(v),
    }
}
