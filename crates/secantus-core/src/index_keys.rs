//! The keys a document gives a B-tree index: mongod's
//! `BtreeKeyGenerator` ([`crate::btree_keys`]).
//!
//! Measured on 8.2.11 (`$_internalIndexKey`, 2026-12-29):
//!
//! - a leaf value is its own key; a leaf ARRAY gives one key per element (an
//!   element that is itself an array is kept whole), and an EMPTY leaf array
//!   gives `undefined`, which sorts after MinKey and before null;
//! - paths that pass through the same array are expanded together, element
//!   by element: `{a.x, a.y}` over `{a: [{x: 1, y: 1}, {x: 2, y: 2}]}` is
//!   two keys, never the four combinations. An element that does not reach a
//!   leaf -- no such field, or not a document -- gives null there;
//! - two DIFFERENT arrays are refused (171);
//! - a sparse index keys nothing where none of its paths reaches a value;
//! - a numeric component over an array reads that position (and a document
//!   element carrying the same name is refused, 16746).

use bson::{Bson, Document};

/// Whether an index spec's flag (`sparse`, `unique`, `hidden`,
/// `prepareUnique`) is set. mongod's catalog keeps `sparse` and
/// `background` as the request gave them -- a `1.0` stays a double -- and
/// reads a flag as true when it is `true` or any non-zero number (NaN
/// included), so a spec from `createIndexes` or from mongod's own catalog
/// answers alike (measured 8.2.11, 2026-11-24).
pub fn spec_flag(spec: &Document, field: &str) -> bool {
    match spec.get(field) {
        Some(Bson::Boolean(b)) => *b,
        Some(Bson::Int32(n)) => *n != 0,
        Some(Bson::Int64(n)) => *n != 0,
        Some(Bson::Double(d)) => *d != 0.0,
        Some(Bson::Decimal128(d)) => d.to_string().parse::<f64>() != Ok(0.0),
        _ => false,
    }
}

/// What one field of an index, taken alone, holds for a document.
pub struct FieldKeys {
    /// mongod's keys, in no particular order (repeats possible). Never empty:
    /// a field the document lacks is null.
    pub mongod: Vec<Bson>,
    /// The field makes the index multikey: an array was expanded.
    pub multikey: bool,
}

/// The keys `doc` gives an index on `path` alone; `sparse` for a sparse
/// index (its elements that lack the leaf give no null). The values of one
/// field of a COMPOUND index are not these, combined: paths that share an
/// array are keyed together ([`crate::btree_keys`]).
pub fn field_keys(doc: &Document, path: &str, sparse: bool) -> FieldKeys {
    let (mut mongod, multikey): (Vec<Bson>, bool) = match crate::btree_keys(doc, &[path], sparse) {
        Ok(k) => (
            k.keys.iter().map(|key| key[0].clone()).collect(),
            !k.multikey[0].is_empty(),
        ),
        // A position that is also an element's field name (16746): the
        // write of such a document is refused.
        Err(_) => (Vec::new(), false),
    };
    if mongod.is_empty() {
        mongod.push(Bson::Null);
    }
    FieldKeys { mongod, multikey }
}

/// The keys of a document [`crate::btree_keys`] refuses that an index holds
/// all the same -- one the PostgreSQL server wrote, whose array columns are
/// values: every value of each path with every value of the others. `None`
/// when that is more than `limit` keys: none is dropped to fit.
pub fn combined_keys(
    doc: &Document,
    paths: &[&str],
    sparse: bool,
    limit: usize,
) -> Option<Vec<Vec<Bson>>> {
    let mut keys: Vec<Vec<Bson>> = vec![Vec::new()];
    for path in paths {
        let values = field_keys(doc, path, sparse).mongod;
        if keys.len().saturating_mul(values.len()) > limit {
            return None;
        }
        keys = keys
            .into_iter()
            .flat_map(|k| {
                values.iter().map(move |v| {
                    let mut k = k.clone();
                    k.push(v.clone());
                    k
                })
            })
            .collect();
    }
    Some(keys)
}

/// The keys `doc` gives an index on `paths`, one value per path: mongod's,
/// or [`combined_keys`] of a document its generator refuses (none past
/// 100,000, which no index holds).
pub fn key_tuples(doc: &Document, paths: &[&str], sparse: bool) -> Vec<Vec<Bson>> {
    match crate::btree_keys(doc, paths, sparse) {
        Ok(k) => k
            .keys
            .into_iter()
            .map(|key| key.into_iter().cloned().collect())
            .collect(),
        Err(_) => combined_keys(doc, paths, sparse, 100_000).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    /// `d`'s keys under `paths`, as the arrays mongod's
    /// `$_internalIndexKey` answered them as (8.2.11), repeats once.
    fn compound(d: Document, paths: &[&str], sparse: bool) -> Vec<Vec<Bson>> {
        let mut out: Vec<Vec<Bson>> = Vec::new();
        for key in crate::btree_keys(&d, paths, sparse).unwrap().keys {
            let key: Vec<Bson> = key.into_iter().cloned().collect();
            if !out.contains(&key) {
                out.push(key);
            }
        }
        out
    }

    fn i(n: i32) -> Bson {
        Bson::Int32(n)
    }

    #[test]
    fn paths_sharing_an_array_expand_together() {
        let xy = ["a.x", "a.y"];
        let n = || Bson::Null;
        let pair = |d, sparse| compound(d, &xy, sparse);
        assert_eq!(
            pair(doc! {"a": [{"x": 1, "y": 1}, {"x": 2, "y": 2}]}, false),
            vec![vec![i(1), i(1)], vec![i(2), i(2)]]
        );
        let two = doc! {"a": [{"x": 1}, {"y": 2}]};
        assert_eq!(
            pair(two.clone(), false),
            vec![vec![i(1), n()], vec![n(), i(2)]]
        );
        assert_eq!(pair(two, true), vec![vec![i(1), n()], vec![n(), i(2)]]);
        assert_eq!(
            pair(doc! {"a": [{"x": 1}, {}]}, true),
            vec![vec![i(1), n()]]
        );
        assert_eq!(pair(doc! {"a": []}, false), vec![vec![n(), n()]]);
        assert!(pair(doc! {"a": []}, true).is_empty());
        assert!(pair(doc! {}, true).is_empty());
        assert_eq!(
            pair(
                doc! {"a": [{"x": [1, 2], "y": 3}, {"x": 4, "y": [5, 6]}]},
                false
            ),
            vec![
                vec![i(1), i(3)],
                vec![i(2), i(3)],
                vec![i(4), i(5)],
                vec![i(4), i(6)]
            ]
        );
        assert_eq!(
            compound(
                doc! {"a": [{"b": [{"c": 1, "d": 2}, {"c": 3, "d": 4}], "e": 5},
                {"b": [{"c": 6, "d": 7}], "e": 8}]},
                &["a.b.c", "a.b.d", "a.e"],
                false
            ),
            vec![
                vec![i(1), i(2), i(5)],
                vec![i(3), i(4), i(5)],
                vec![i(6), i(7), i(8)]
            ]
        );
        assert_eq!(
            compound(doc! {"a": {"x": 1}, "b": []}, &["a.x", "b", "a.y"], false),
            vec![vec![i(1), Bson::Undefined, n()]]
        );
    }

    #[test]
    fn a_position_in_an_array_is_not_expanded() {
        let d = doc! {"a": [{"x": 1, "y": 2}, {"x": 3, "y": 4}]};
        let element = Bson::Document(doc! {"x": 1, "y": 2});
        assert_eq!(
            compound(d.clone(), &["a.0", "a.x"], false),
            vec![vec![element.clone(), i(1)], vec![element, i(3)]]
        );
        let k = crate::btree_keys(&d, &["a.0.x", "a.y"], false).unwrap();
        assert!(k.multikey[0].is_empty());
        assert_eq!(k.multikey[1].iter().copied().collect::<Vec<_>>(), [0]);
        // An array read at a position is one key, whole.
        assert_eq!(
            compound(doc! {"a": [[1, 2], [3, 4]]}, &["a.0"], false),
            vec![vec![Bson::Array(vec![i(1), i(2)])]]
        );
        assert_eq!(
            compound(doc! {"a": [[{"x": 1}, {"x": 2}]]}, &["a.0.x"], false),
            vec![vec![i(1)], vec![i(2)]]
        );
    }

    /// mongod's `multikeyPaths` of a nested array read at a position: the
    /// position is recorded when the path goes on into it, unless it is
    /// empty.
    #[test]
    fn a_nested_array_read_past_its_position_is_recorded() {
        let at = |d: Document, path: &str| -> Vec<usize> {
            let k = crate::btree_keys(&d, &[path], false).unwrap();
            k.multikey[0].iter().copied().collect()
        };
        assert_eq!(at(doc! {"a": [[{"x": 1}]]}, "a.0.x"), [1]);
        assert_eq!(at(doc! {"a": [[{}, [1, 0]]]}, "a.0.x"), [1]);
        assert!(at(doc! {"a": [[]]}, "a.0.x").is_empty());
        assert!(at(doc! {"a": [[1, 2]]}, "a.0").is_empty());
    }

    #[test]
    fn two_arrays_are_refused() {
        let d = doc! {"a": [{"x": [1, 2], "y": [3, 4]}]};
        assert_eq!(
            crate::btree_keys(&d, &["a.x", "a.y"], false).err(),
            Some(crate::KeyWalkRefusal::Parallel {
                found: "y",
                first: "x"
            })
        );
    }

    fn keys(d: Document, path: &str, sparse: bool) -> Vec<Bson> {
        field_keys(&d, path, sparse).mongod
    }

    /// The shapes measured on mongod 8.2.11 (module notes).
    #[test]
    fn mongod_keys_for_awkward_shapes() {
        assert_eq!(keys(doc! {"a": []}, "a", false), vec![Bson::Undefined]);
        assert_eq!(keys(doc! {"a": []}, "a.b", false), vec![Bson::Null]);
        assert_eq!(keys(doc! {"a": [1]}, "a.b", false), vec![Bson::Null]);
        assert_eq!(
            keys(doc! {"a": [[{"b": 1}]]}, "a.b", false),
            vec![Bson::Null]
        );
        assert_eq!(
            keys(doc! {"a": [{"b": []}]}, "a.b", false),
            vec![Bson::Undefined]
        );
        assert_eq!(
            keys(doc! {"a": [{"c": 1}, {"b": 3}]}, "a.b", false),
            // In element order (mongod's own set is sorted, null first).
            vec![Bson::Null, Bson::Int32(3)]
        );
        assert_eq!(
            keys(doc! {"a": [{"c": 1}, {"b": 3}]}, "a.b", true),
            vec![Bson::Int32(3)]
        );
        assert_eq!(
            keys(doc! {"a": [{"b": [[]]}]}, "a.b", false),
            vec![Bson::Array(vec![])]
        );
        assert_eq!(keys(doc! {}, "a", false), vec![Bson::Null]);
        let t = field_keys(&doc! {"t": [1, [2]]}, "t", false);
        assert_eq!(
            t.mongod,
            vec![Bson::Int32(1), Bson::Array(vec![Bson::Int32(2)])]
        );
        assert!(t.multikey);
    }
}
