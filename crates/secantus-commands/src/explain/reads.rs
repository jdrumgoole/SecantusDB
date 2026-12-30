//! Which fields an explained request can read of a document, told from the
//! names in it: a large collection's documents are held with those alone.

use super::node::IndexInfo;
use super::shape::Kind;
use super::Request;
use bson::{Bson, Document};
use std::collections::BTreeSet;
use std::sync::Arc;

/// Operators that read fields without naming them.
const UNNAMED: &[&str] = &[
    "$accumulator",
    "$bsonSize",
    "$function",
    "$getField",
    "$jsonSchema",
    "$objectToArray",
    "$text",
    "$where",
];

/// Accumulators that keep a whole document and read nothing in it. `_id` is
/// always kept, so two that differ still do.
const KEEPING: &[&str] = &["$addToSet", "$first", "$last", "$max", "$min", "$push"];

/// Every name `v` holds, as a key or in a path; `false`: it may read a field
/// it does not name.
fn names(v: &Bson, under: &str, out: &mut BTreeSet<String>) -> bool {
    fn parts(s: &str, out: &mut BTreeSet<String>) {
        out.extend(s.split('.').map(|p| p.trim_start_matches('$').to_string()));
    }
    match v {
        Bson::String(s) if s == "$$ROOT" || s == "$$CURRENT" => KEEPING.contains(&under),
        Bson::String(s) => {
            parts(s, out);
            true
        }
        Bson::Array(items) => items.iter().all(|v| names(v, "", out)),
        Bson::Document(d) => d.iter().all(|(k, v)| {
            parts(k, out);
            !UNNAMED.contains(&k.as_str()) && names(v, k, out)
        }),
        _ => true,
    }
}

/// The fields `r` may read of its collection's documents; `None`: any.
pub(super) fn fields(r: &Request, catalog: &[Arc<IndexInfo>]) -> Option<BTreeSet<String>> {
    let s = &r.shape;
    if r.geo_near.is_some()
        || !matches!(s.kind, Kind::Find | Kind::Count | Kind::Distinct(_))
        || catalog.iter().any(|ix| ix.wildcard.is_some())
    {
        return None;
    }
    let mut out = BTreeSet::from(["_id".to_string()]);
    if let Kind::Distinct(key) = &s.kind {
        out.extend(key.split('.').map(str::to_string));
    }
    let mut all = |d: &Document| {
        d.iter().all(|(k, v)| {
            let one = Document::from_iter([(k.clone(), v.clone())]);
            names(&Bson::Document(one), "", &mut out)
        })
    };
    let told = [
        Some(&s.filter),
        s.sort.as_ref(),
        s.projection.as_ref(),
        Some(&s.options),
    ]
    .into_iter()
    .flatten()
    .chain(&r.pipeline)
    .chain(catalog.iter().map(|ix| &ix.key))
    .chain(catalog.iter().filter_map(|ix| ix.partial.as_ref()))
    .all(&mut all);
    told.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn read(stage: Document) -> Option<Vec<String>> {
        let mut out = BTreeSet::new();
        names(&Bson::Document(stage), "", &mut out).then(|| out.into_iter().collect())
    }

    #[test]
    fn a_stage_names_what_it_reads() {
        let named = read(doc! { "$group": { "_id": "$a.b", "d": { "$first": "$$ROOT" } } });
        for name in ["_id", "a", "b"] {
            assert!(named.as_ref().is_some_and(|n| n.iter().any(|n| n == name)));
        }
        // Each of these can tell apart documents that agree in what is held.
        for stage in [
            doc! { "$project": { "n": { "$bsonSize": "$$ROOT" } } },
            doc! { "$match": { "$expr": { "$eq": ["$$ROOT", { "a": 1 }] } } },
            doc! { "$replaceRoot": { "newRoot": { "$mergeObjects": ["$$ROOT", "$a"] } } },
            doc! { "$match": { "$expr": { "$max": ["$$ROOT", "$a"] } } },
            doc! { "$match": { "$where": "this.a" } },
        ] {
            assert_eq!(read(stage.clone()), None, "{stage}");
        }
    }
}
