//! mongod's `Document::getApproximateSize()` (r8.2.11), the weight a cursor
//! stage's buffer counts each result by (`DocumentSourceCursor::Batch`
//! adds it up and stops loading once it passes
//! `internalDocumentSourceCursorBatchSizeBytes`, 4 MB).
//!
//! The sizes are those of the Linux x86-64 build, the exemplar: a `Value` is
//! 16 bytes, a `Document` 8 (one pointer), a `DocumentStorage` 96 (vtable
//! pointer and count, the cache's two pointers and three counters, a 16-byte
//! `BSONObj`, the bytes taken from it, three flags, the 16-byte
//! `DocumentMetadataFields` and the snapshotted size), an `RCVector<Value>` 40, an
//! `RCString` 24 and an `RCDecimal` 32.
//!
//! A plan executor in the slot-based engine hands back an `Object`, which
//! `convertToDocument` makes a `Document` whose fields are all in its cache
//! (`DocumentStorage::appendField`, with `alloc`'s power-of-two growth and
//! its hash table); a value inside it that the engine holds as BSON is a
//! `Document` over a copy of the BSON, which has nothing cached.

use bson::{Bson, Document};

const VALUE: usize = 16;
const DOCUMENT: usize = 8;
const DOCUMENT_STORAGE: usize = 96;
const RC_VECTOR: usize = 16 + 24;
const RC_STRING: usize = 16 + 8;
const RC_DECIMAL: usize = 16 + 16;
/// `sizeof(ValueElement)`: a packed `Value`, `Position`, `int` and `char`,
/// and the name's first byte.
const VALUE_ELEMENT: usize = VALUE + 4 + 4 + 1 + 1;
/// A string up to this long is held inside its `Value`.
const SHORT_STRING: usize = 12;
/// What an empty `BSONObj` is.
const EMPTY_BSON: usize = 5;

/// `DocumentStorage::allocatedBytes()` of a document whose fields, named
/// `names`, were added to its cache one by one.
fn allocated(names: impl Iterator<Item = usize>) -> usize {
    let (mut used, mut cap, mut fields, mut mask) = (0usize, 0usize, 0usize, 0usize);
    let mut cache_end = 0usize;
    for len in names {
        let new_used = (used + VALUE_ELEMENT + len + 7) & !7;
        if new_used > cache_end {
            // `alloc`: the table doubles while it is over half full, and to
            // 8 buckets at the least; the cache is a power of two over 128.
            while fields * 2 > mask + 1 || mask + 1 < 8 {
                mask = (mask + 1) * 2 - 1;
            }
            let table = (mask + 1) * 4;
            cap = 128;
            while cap < new_used + table {
                cap *= 2;
            }
            cache_end = cap - table;
        }
        used = new_used;
        fields += 1;
    }
    cap
}

fn bson_len(d: &Document) -> Option<usize> {
    secantus_core::bsondoc::to_vec(d).ok().map(|v| v.len())
}

/// `Value::getApproximateSize()` of a value the engine held as BSON.
fn value(b: &Bson) -> Option<usize> {
    Some(match b {
        Bson::Document(d) => VALUE + DOCUMENT + DOCUMENT_STORAGE + bson_len(d)?,
        Bson::Array(a) => {
            let mut size = VALUE + RC_VECTOR;
            for v in a {
                size += value(v)?;
            }
            size
        }
        Bson::String(s) | Bson::Symbol(s) | Bson::JavaScriptCode(s) => {
            VALUE
                + if s.len() <= SHORT_STRING {
                    0
                } else {
                    RC_STRING + s.len()
                }
        }
        Bson::Binary(b) => VALUE + RC_STRING + b.bytes.len(),
        Bson::Decimal128(_) => VALUE + RC_DECIMAL,
        Bson::Double(_)
        | Bson::Boolean(_)
        | Bson::Int32(_)
        | Bson::Int64(_)
        | Bson::Null
        | Bson::Undefined
        | Bson::MinKey
        | Bson::MaxKey
        | Bson::ObjectId(_)
        | Bson::DateTime(_)
        | Bson::Timestamp(_) => VALUE,
        // Held as other reference-counted values: not worked out here.
        _ => return None,
    })
}

/// `Document::getApproximateSize()` of an engine `Object`: every field in
/// the cache. What `$lookup` joins in is held as BSON (measured 8.2.11,
/// 2026-12-12: the joined documents of a result weigh as `Document`s over
/// their BSON, not as cached objects), as is any value taken from a stored
/// document.
pub(crate) fn object(d: &Document) -> Option<usize> {
    let mut size = DOCUMENT + DOCUMENT_STORAGE + EMPTY_BSON;
    size += allocated(d.keys().map(String::len));
    for v in d.values() {
        size += value(v)? - VALUE;
    }
    Some(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn a_small_object_is_one_allocation() {
        // Three fields fit the first 128 bytes (96 of cache, 32 of table).
        assert_eq!(allocated([3, 1, 1].into_iter()), 128);
        // A fourth does not: the cache doubles.
        assert_eq!(allocated([3, 1, 1, 1].into_iter()), 256);
        assert_eq!(allocated(std::iter::empty()), 0);
    }

    #[test]
    fn a_joined_document_weighs_what_mongod_adds_up() {
        // One joined `{_id, x}`: a `Value` (16) over a `Document` (8) over
        // its storage (96) and its 21 bytes of BSON.
        let one = doc! {"_id": 1, "x": 1};
        assert_eq!(value(&Bson::Document(one.clone())), Some(141));
        let joined: Vec<Bson> = (0..300).map(|_| Bson::Document(one.clone())).collect();
        let result = doc! {"_id": 1, "x": 1, "j": joined};
        assert_eq!(object(&result), Some(8 + 96 + 128 + 5 + 40 + 300 * 141));
    }
}
