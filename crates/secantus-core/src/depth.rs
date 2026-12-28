//! How deep the documents the server builds may nest.
//!
//! A request's own nesting is bounded as it is read (`secantus_wire::depth`);
//! a pipeline can wrap a document once more at every stage. The bounds are
//! mongod's, measured 8.2.11 on 2026-12-28, but for [`MAX_BUILT`].

use bson::{Bson, Document};

use crate::fallback::Fallback;

/// The levels a stored document may have, the document itself counting as
/// one.
pub const MAX_STORED: usize = 180;
/// The levels a document may have as it becomes BSON: a pipeline's result,
/// and what `$match` or `$bsonSize` reads.
pub const MAX_BSON: usize = 200;
/// The levels a value may have between two stages. mongod documents no such
/// bound (it was measured to run 3,600); this one is the server's own.
pub const MAX_BUILT: usize = 4_000;

/// Whether `doc` has more than `limit` levels, itself counting as one. The
/// walk goes no deeper than `limit`.
pub fn exceeds(doc: &Document, limit: usize) -> bool {
    limit == 0 || doc.values().any(|v| value_exceeds(v, limit - 1))
}

/// Whether `value` has more than `limit` levels. A scalar has none.
pub fn value_exceeds(value: &Bson, limit: usize) -> bool {
    match value {
        Bson::Document(d) => exceeds(d, limit),
        Bson::Array(a) => limit == 0 || a.iter().any(|v| value_exceeds(v, limit - 1)),
        _ => false,
    }
}

/// Whether `doc` has more levels than a stored document may. A container
/// mongod finds nothing in takes no level: 180 levels around an empty one
/// are stored, and around `1` in place of it (measured 8.2.11, 2026-12-28).
pub fn exceeds_stored(doc: &Document) -> bool {
    doc.values()
        .any(|v| stored_value_exceeds(v, MAX_STORED - 1))
}

fn stored_value_exceeds(value: &Bson, limit: usize) -> bool {
    match value {
        Bson::Document(d) if limit == 0 => !d.is_empty(),
        Bson::Array(a) if limit == 0 => !a.is_empty(),
        Bson::Document(d) => d.values().any(|v| stored_value_exceeds(v, limit - 1)),
        Bson::Array(a) => a.iter().any(|v| stored_value_exceeds(v, limit - 1)),
        _ => false,
    }
}

/// mongod's message for a document too deep to become BSON.
pub fn not_bson_message() -> String {
    format!(
        "cannot convert document to BSON because it exceeds the limit of {MAX_BSON} levels of \
         nesting"
    )
}

/// The error (15) for a document too deep to become BSON. It is the
/// executor's, whatever the expression: no optimizer folds it.
pub fn not_bson() -> Fallback {
    Fallback::mongo(15, not_bson_message()).with_folded(false)
}

/// The levels mongod prints of a value inside a message.
pub const MAX_PRINTED: usize = 100;

/// What mongod answers in place of a message that quotes `value`, when the
/// value is too deep for it to print (measured 8.2.11, 2026-12-28).
pub fn unprintable(value: &Bson) -> Option<(i32, String)> {
    value_exceeds(value, MAX_PRINTED).then(|| {
        (
            16150,
            format!("Reached maximum recursion depth of {MAX_PRINTED}"),
        )
    })
}

/// The error `code` with `message`, which quotes `value`; or [`unprintable`].
pub(crate) fn quoting(value: &Bson, code: i32, message: impl FnOnce() -> String) -> Fallback {
    match unprintable(value) {
        Some((code, message)) => Fallback::mongo(code, message),
        None => Fallback::mongo(code, message()),
    }
}

/// Refuse a value no stage should be handed.
pub(crate) fn check_built(value: &Bson) -> Result<(), Fallback> {
    if value_exceeds(value, MAX_BUILT) {
        return Err(not_bson());
    }
    Ok(())
}

/// [`check_built`] over a stage's output.
pub(crate) fn check_stage(docs: &[Document]) -> Result<(), Fallback> {
    if docs.iter().any(|d| exceeds(d, MAX_BUILT)) {
        return Err(not_bson());
    }
    Ok(())
}

/// Refuse a document `$match` cannot read as BSON: one that is too deep in a
/// field the filter names. `$expr` may name any.
pub(crate) fn check_matched(doc: &Document, filter: &Document) -> Result<(), Fallback> {
    if !exceeds(doc, MAX_BSON) {
        return Ok(());
    }
    let deep = doc
        .iter()
        .any(|(name, v)| value_exceeds(v, MAX_BSON - 1) && names(filter, name));
    if deep {
        return Err(not_bson());
    }
    Ok(())
}

/// Whether `filter` reads the top-level field `name`.
fn names(filter: &Document, name: &str) -> bool {
    filter.iter().any(|(key, cond)| match cond {
        _ if !key.starts_with('$') => key.split('.').next() == Some(name),
        Bson::Array(branches) if key != "$expr" => branches
            .iter()
            .filter_map(Bson::as_document)
            .any(|b| names(b, name)),
        _ => true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{bson, doc};

    fn nested(levels: usize) -> Document {
        (1..levels).fold(doc! {"a": 1}, |d, i| {
            if i % 2 == 0 {
                doc! {"a": [d]}
            } else {
                doc! {"a": d}
            }
        })
    }

    #[test]
    fn the_document_itself_is_a_level() {
        assert!(!exceeds(&doc! {"a": 1}, 1));
        assert!(exceeds(&doc! {"a": {}}, 1));
        assert!(!value_exceeds(&bson!(1), 0));
        assert!(value_exceeds(&bson!([]), 0));
        assert!(!exceeds(&doc! {"a": [{"b": 1}]}, 3));
        assert!(exceeds(&doc! {"a": [{"b": 1}]}, 2));
    }

    #[test]
    fn an_empty_container_takes_no_level_of_a_stored_document() {
        let around = |levels: usize, leaf: Bson| {
            (0..levels).fold(leaf, |v, _| Bson::Document(doc! {"a": v}))
        };
        let refused = |v: Bson| exceeds_stored(v.as_document().unwrap());
        for leaf in [bson!(1), bson!({}), bson!([])] {
            assert!(!refused(around(MAX_STORED, leaf.clone())), "{leaf}");
            assert!(refused(around(MAX_STORED + 1, leaf.clone())), "{leaf}");
        }
        assert!(refused(around(MAX_STORED, bson!([1]))));
    }

    #[test]
    fn a_filter_reads_the_fields_it_names() {
        let doc = doc! {"deep": nested(MAX_BSON), "flat": 1};
        for reads in [
            doc! {"deep.x": 1},
            doc! {"$or": [{"flat": 1}, {"deep": 1}]},
            doc! {"$expr": {"$eq": ["$flat", 1]}},
        ] {
            assert!(check_matched(&doc, &reads).is_err(), "{reads}");
        }
        assert!(check_matched(&doc, &doc! {"flat": 1}).is_ok());
    }
}
