//! The keys a document gives an ordinary index, and why one is refused, on
//! top of the walk in [`crate::array_keys`].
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

use crate::array_keys::{ambiguous_message, keys, Refusal};

/// How a refusal's message prints a value this engine holds in a form of its
/// own ([`crate::bsondoc`]); `None` for any other.
pub(crate) fn print_own(v: &Bson) -> Option<String> {
    (crate::bsondoc::as_invalid_utf8(v).is_some() || crate::bsondoc::as_raw_text(v).is_some())
        .then(|| crate::query::bson_value_repr(v))
}

/// mongod's code and message for a document an index refuses.
pub fn index_refusal(refusal: &Refusal) -> (i32, String) {
    let code = match refusal {
        Refusal::TwoArrays { .. } => 171,
        Refusal::Ambiguous { .. } => 16746,
    };
    (code, refusal.index_message(&print_own))
}

/// mongod's code and message for a document a sort refuses: the same
/// documents as an index on the sort's paths, two arrays worded differently.
pub fn sort_refusal(refusal: &Refusal) -> (i32, String) {
    match refusal {
        Refusal::TwoArrays { .. } => (2, SORT_OF_TWO_ARRAYS.to_string()),
        Refusal::Ambiguous { part, array } => (16746, ambiguous_message(part, array, &print_own)),
    }
}

/// The message of a sort whose paths meet two different arrays.
pub const SORT_OF_TWO_ARRAYS: &str = "cannot sort with keys that are parallel arrays";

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
/// array are keyed together ([`crate::array_keys::keys`]).
pub fn field_keys(doc: &Document, path: &str, sparse: bool) -> FieldKeys {
    let (mut mongod, multikey): (Vec<Bson>, bool) = match keys(doc, &[path], sparse) {
        Ok(k) => (
            k.keys.iter().map(|key| key[0].clone()).collect(),
            !k.spread[0].is_empty(),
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

/// The keys of a document [`crate::array_keys::keys`] refuses that an index holds
/// all the same -- one the PostgreSQL server wrote, whose array columns are
/// values: every value of each path with every value of the others. `None`
/// when that is more than `limit` keys: none is dropped to fit.
pub fn combined_keys(
    doc: &Document,
    paths: &[&str],
    sparse: bool,
    limit: usize,
) -> Option<Vec<Vec<Bson>>> {
    let mut combined: Vec<Vec<Bson>> = vec![Vec::new()];
    for path in paths {
        let values = field_keys(doc, path, sparse).mongod;
        if combined.len().saturating_mul(values.len()) > limit {
            return None;
        }
        combined = combined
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
    Some(combined)
}

/// The keys `doc` gives an index on `paths`, one value per path: mongod's,
/// or [`combined_keys`] of a document its generator refuses (none past
/// 100,000, which no index holds).
pub fn key_tuples(doc: &Document, paths: &[&str], sparse: bool) -> Vec<Vec<Bson>> {
    match keys(doc, paths, sparse) {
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
    use crate::array_keys::refusal;
    use bson::doc;

    /// `d`'s keys under `paths`, as the arrays mongod's
    /// `$_internalIndexKey` answered them as (8.2.11), repeats once.
    fn compound(d: Document, paths: &[&str], sparse: bool) -> Vec<Vec<Bson>> {
        let mut out: Vec<Vec<Bson>> = Vec::new();
        for key in crate::array_keys::keys(&d, paths, sparse).unwrap().keys {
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
        let k = crate::array_keys::keys(&d, &["a.0.x", "a.y"], false).unwrap();
        assert!(k.spread[0].is_empty());
        assert_eq!(k.spread[1].iter().copied().collect::<Vec<_>>(), [0]);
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
            let k = crate::array_keys::keys(&d, &[path], false).unwrap();
            k.spread[0].iter().copied().collect()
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
            crate::array_keys::keys(&d, &["a.x", "a.y"], false).err(),
            Some(Refusal::TwoArrays {
                second: "y",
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

    /// What mongod 8.2.1 answers for a sort over each document, measured
    /// 2026-11-08 (RM-332): `P` is 2 "parallel arrays", `A` is 16746, `-`
    /// is a sort.
    #[test]
    fn the_refusals_of_a_sort_are_mongods() {
        let cases: Vec<(bson::Document, Vec<&str>, char)> = vec![
            (doc! {"a": [1, 2], "b": [3, 4]}, vec!["a", "b"], 'P'),
            (doc! {"a": [1, 2], "b": 3}, vec!["a", "b"], '-'),
            (doc! {"a": [], "b": [3, 4]}, vec!["a", "b"], 'P'),
            (doc! {"a": [], "b": []}, vec!["a", "b"], 'P'),
            (
                doc! {"a": [{"x": 1, "y": 2}, {"x": 3, "y": 0}]},
                vec!["a.x", "a.y"],
                '-',
            ),
            (doc! {"a": {"b": [1], "c": [2]}}, vec!["a.b", "a.c"], 'P'),
            (
                doc! {"a": [{"b": [1, 2], "c": [3, 4]}]},
                vec!["a.b", "a.c"],
                'P',
            ),
            (doc! {"a": [{"b": [1, 2], "c": 3}]}, vec!["a.b", "a.c"], '-'),
            (doc! {"a": [{"b": 1}], "c": [1]}, vec!["a.b", "c"], 'P'),
            (doc! {"a": [[1, 2], [3]], "b": [1]}, vec!["a", "b"], 'P'),
            (doc! {"a": [1, 2], "b": [3, 4]}, vec!["a.0", "b"], 'P'),
            (
                doc! {"a": [{"b": {"c": [1, 2], "d": [3]}}]},
                vec!["a.b.c", "a.b.d"],
                'P',
            ),
            (doc! {"a": [1], "b": 2, "c": [3]}, vec!["a", "b", "c"], 'P'),
            (doc! {"a": [{"b": 1}]}, vec!["a", "a.b"], '-'),
            (doc! {"a": {"b": [1]}}, vec!["a", "a.b"], '-'),
            (
                doc! {"a": [{"b": [1]}, {"c": [2]}]},
                vec!["a.b", "a.c"],
                '-',
            ),
            (doc! {"b": [1]}, vec!["a", "b"], '-'),
            (doc! {"a": null, "b": [1]}, vec!["a", "b"], '-'),
            (doc! {"a": [1, 2], "b": [3, 4]}, vec!["a"], '-'),
            (doc! {"a": [{"x": [1], "y": 2}]}, vec!["a.x", "a.y"], '-'),
            (
                doc! {"a": [{"x": 1}, [{"x": 2}]], "b": 1},
                vec!["a.x", "b"],
                '-',
            ),
            (doc! {"a": [[1, 2], [3, 4]]}, vec!["a.0", "a.1"], 'P'),
            (doc! {"a": [[1, 2]]}, vec!["a.0", "a.1"], '-'),
            (
                doc! {"a": [{"c": [1], "d": [2]}]},
                vec!["a.0.c", "a.0.d"],
                'P',
            ),
            (
                doc! {"a": [{"c": [1], "d": [2]}]},
                vec!["a.0.c", "a.c"],
                '-',
            ),
            (
                doc! {"a": [{"c": [1]}, {"c": [2]}]},
                vec!["a.0.c", "a.c"],
                'P',
            ),
            (
                doc! {"a": [{"c": [1]}, {"c": [2]}]},
                vec!["a.1.c", "a.c"],
                'P',
            ),
            (doc! {"a": [{"0": 1}, 2], "b": [1]}, vec!["a.0", "b"], 'P'),
            (
                doc! {"a": [{"0": 1, "x": [1], "y": [2]}]},
                vec!["a.0", "a.x", "a.y"],
                'A',
            ),
            (
                doc! {"a": [{"0": 1, "x": [1], "y": [2]}]},
                vec!["a.x", "a.y", "a.0"],
                'P',
            ),
            (doc! {"a": [5, 6], "b": 1}, vec!["a.0", "a.1"], '-'),
            (doc! {"a": [[{"x": [1]}]], "b": [2]}, vec!["a.x"], '-'),
            (doc! {"a": [[[1], [2]]]}, vec!["a.0.0", "a.0.1"], 'P'),
            (doc! {"a": [[1, 2], [3]]}, vec!["a.0", "a"], '-'),
            (
                doc! {"a": [{"x": [1]}, {"x": [2]}]},
                vec!["a.0.x", "a.1.x"],
                'P',
            ),
            // The ambiguity half (8.2.11, 2026-09-09).
            (doc! {"x": [{"a": 5}, {"0": 6}]}, vec!["x.0"], 'A'),
            (doc! {"x": [{"1": 5}]}, vec!["x.1"], '-'),
            (doc! {"x": [{"00": 5}]}, vec!["x.0"], '-'),
            (doc! {"x": [[5]]}, vec!["x.0"], '-'),
        ];
        for (doc, paths, want) in cases {
            let got = match refusal(&doc, &paths) {
                None => '-',
                Some(Refusal::TwoArrays { .. }) => 'P',
                Some(Refusal::Ambiguous { .. }) => 'A',
            };
            assert_eq!(got, want, "{doc} sorted by {paths:?}");
        }
    }

    /// The names an index's `cannot index parallel arrays [found] [first]`
    /// prints, measured on mongod 8.2.11 (2026-12-10, RM-1110).
    #[test]
    fn parallel_arrays_message_names_the_fields_as_mongod_does() {
        let cases: Vec<(bson::Document, Vec<&str>, &str)> = vec![
            (
                doc! {"a": [1, 2], "b": [3, 4]},
                vec!["a", "b"],
                "cannot index parallel arrays [b] [a]",
            ),
            (
                doc! {"a": [1, 2], "b": [3, 4]},
                vec!["b", "a"],
                "cannot index parallel arrays [a] [b]",
            ),
            (
                doc! {"x": {"y": [1]}, "z": [2]},
                vec!["x.y", "z"],
                "cannot index parallel arrays [z] [y]",
            ),
            (
                doc! {"x": [{"y": 1}], "z": [{"w": 2}]},
                vec!["x.y", "z.w"],
                "cannot index parallel arrays [z] [x]",
            ),
            (
                doc! {"a": [{"b": [1], "c": [2]}]},
                vec!["a.b", "a.c"],
                "cannot index parallel arrays [c] [b]",
            ),
        ];
        for (doc, paths, want) in cases {
            let got = refusal(&doc, &paths).map(|r| index_refusal(&r));
            assert_eq!(
                got,
                Some((171, want.to_string())),
                "{doc} indexed by {paths:?}"
            );
        }
        // Not parallel: one array met twice, a scalar beside an array.
        assert_eq!(
            refusal(&doc! {"a": [{"x": 1, "y": 2}]}, &["a.x", "a.y"]),
            None
        );
        assert_eq!(refusal(&doc! {"a": [1], "b": 2}, &["a", "b"]), None);
    }
}
