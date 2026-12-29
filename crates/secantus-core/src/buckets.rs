//! What a document must hold to be stored among a time-series collection's
//! buckets, whoever writes it.

use bson::{Bson, Document};

/// What keeps mongod from storing `doc` as a bucket: it keys one by
/// `control.min.<time>` as well as its `_id` (measured 8.2.11, 2026-12-29).
/// A document that passes the buckets' validator has that date;
/// `bypassDocumentValidation` lets others come this far. mongod's code and
/// message, or `None` for a document it stores.
pub fn key_problem(doc: &Document, time: &str) -> Option<(i32, &'static str)> {
    let Ok(control) = doc.get_document("control") else {
        return Some((
            6781400,
            "Time series bucket document is missing 'control' field",
        ));
    };
    let Ok(min) = control.get_document("min") else {
        return Some((
            6781401,
            "Time series bucket document is missing 'control.min' field",
        ));
    };
    match min.get(time) {
        Some(Bson::DateTime(_)) => None,
        _ => Some((
            6781402,
            "Time series bucket document does not have a valid min time element",
        )),
    }
}
