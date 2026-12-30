//! The fields of a collection's documents an aggregate's stages read.
//!
//! When the stages after the query need only some fields of each document,
//! mongod adds a projection of those fields to the query (measured 8.2.11
//! with `explain`): `[{$replaceRoot: {newRoot: "$n"}}]` reads the
//! collection through `PROJECTION_SIMPLE {n: 1, _id: 0}`. The stages are
//! walked front to back until one that says exactly what it outputs (a
//! `$project`, `$replaceRoot`, `$group` ...); without one, the whole
//! document is needed and there is no projection.

use super::hoist::{expr_paths, filter_paths, unwind_paths};
use crate::util::truthy;
use bson::{Bson, Document};
use std::collections::{BTreeSet, HashSet};

/// What the stages read so far.
#[derive(Default)]
struct Deps {
    fields: BTreeSet<String>,
    /// `_id`, or the paths inside it.
    id: BTreeSet<String>,
    /// Paths an earlier stage wrote: a later read of them reads no source
    /// field.
    written: HashSet<String>,
}

/// Whether `holds` a path that `path` is inside of.
fn has_parent(path: &str, holds: impl Fn(&str) -> bool) -> bool {
    path.match_indices('.').any(|(at, _)| holds(&path[..at]))
}

impl Deps {
    fn read(&mut self, paths: Vec<String>) {
        for path in paths {
            if self.written.contains(&path) || has_parent(&path, |p| self.written.contains(p)) {
                continue;
            }
            if path == "_id" || path.starts_with("_id.") {
                self.id.insert(path);
            } else {
                self.fields.insert(path);
            }
        }
    }

    fn expr(&mut self, v: &Bson) -> Option<()> {
        let mut paths = Vec::new();
        expr_paths(v, &mut paths)?;
        self.read(paths);
        Some(())
    }

    /// The projection: `_id` first when it is read, the fields in order, a
    /// field read whole standing for the paths inside it. `None`: nothing
    /// to project.
    fn projection(self) -> Option<Document> {
        let kept: Vec<&String> = self
            .fields
            .iter()
            .filter(|f| !has_parent(f, |p| self.fields.contains(p)))
            .collect();
        if kept.is_empty() && self.id.is_empty() {
            return None;
        }
        let mut out = Document::new();
        if self.id.contains("_id") {
            out.insert("_id", 1_i32);
        } else {
            for path in &self.id {
                if !has_parent(path, |p| self.id.contains(p)) {
                    out.insert(path.clone(), 1_i32);
                }
            }
        }
        for f in kept {
            out.insert(f, 1_i32);
        }
        if self.id.is_empty() {
            out.insert("_id", 0_i32);
        }
        Some(out)
    }
}

/// An inclusion or computed `$project`'s reads. `_id` is kept unless the
/// stage says otherwise, a value of its own included. A field computed
/// inside another reads the top-level field it is put in (measured 8.2.11,
/// 2026-12-01, RM-920: `{"b.c.k": "$a"}` reads `a` and `b`). `None`: an
/// exclusion, which passes the rest of the document along, or a read of
/// the whole document.
fn project_reads(spec: &Document, deps: &mut Deps) -> Option<()> {
    let keeps_id = match spec.get("_id") {
        Some(v) => is_on(v) == Some(true),
        None => !spec.keys().any(|k| k.starts_with("_id.")),
    };
    let mut included = false;
    for (field, value) in spec {
        if field == "_id" && is_on(value).is_some() {
            continue;
        }
        included = true;
        let nested = field.contains('.');
        if field_reads(field, value, nested, deps)? {
            let top = field.split('.').next().unwrap_or(field);
            deps.read(vec![top.to_string()]);
        }
    }
    if !included && !keeps_id {
        return None;
    }
    if keeps_id {
        deps.read(vec!["_id".to_string()]);
    }
    Some(())
}

/// The flag a projection value is, if it is one.
fn is_on(v: &Bson) -> Option<bool> {
    match v {
        Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => Some(truthy(v)),
        _ => None,
    }
}

/// What the projection value at `path` reads, and whether it computes a
/// field inside another (`nested`: `path` is inside one). `None` as
/// [`project_reads`].
fn field_reads(path: &str, value: &Bson, nested: bool, deps: &mut Deps) -> Option<bool> {
    match (is_on(value), value) {
        (Some(true), _) => {
            deps.read(vec![path.to_string()]);
            Some(false)
        }
        (Some(false), _) => None,
        // A nested projection (`{n: {k: 1}}`).
        (None, Bson::Document(d)) if !d.keys().any(|k| k.starts_with('$')) => {
            let mut computes = false;
            for (k, v) in d {
                computes |= field_reads(&format!("{path}.{k}"), v, true, deps)?;
            }
            Some(computes)
        }
        (None, expr) => {
            deps.expr(expr)?;
            Some(nested)
        }
    }
}

/// What a run of stages reads of each document.
enum Reads {
    /// These fields, and no others.
    Fields(Deps),
    /// The whole document.
    Whole,
    /// A stage whose reads are not modelled here.
    Unknown,
}

/// The projection mongod adds to the query for `rest`, the stages it did
/// not take into it.
pub(crate) fn projection(rest: &[Document]) -> Option<Document> {
    match reads(rest) {
        Reads::Fields(deps) => deps.projection(),
        Reads::Whole | Reads::Unknown => None,
    }
}

/// Whether mongod takes an exclusion (`$project` or `$unset`) into the query
/// when `after` follows it. It does when `after` needs the whole document;
/// when it needs only some fields, the query projects those and the
/// exclusion stays in the pipeline (measured 8.2.11, 2026-11-30, RM-827).
/// `None`: `after` has a stage whose reads are not modelled.
///
/// A `$sample` behind stages that keep each document moves ahead of them and
/// of the exclusion, which stays behind it (measured 8.2.11, 2026-12-29).
pub(crate) fn takes_exclusion(after: &[Document]) -> Option<bool> {
    let keeps = |stage: &&Document| {
        stage.keys().next().is_some_and(|name| {
            matches!(
                name.as_str(),
                "$lookup" | "$addFields" | "$set" | "$project" | "$unset"
            )
        })
    };
    if after
        .iter()
        .find(|stage| !keeps(stage))
        .is_some_and(|stage| stage.contains_key("$sample"))
    {
        return Some(false);
    }
    match reads(after) {
        Reads::Fields(_) => Some(false),
        Reads::Whole => Some(true),
        Reads::Unknown => None,
    }
}

fn reads(rest: &[Document]) -> Reads {
    let mut deps = Deps::default();
    for stage in rest {
        match stage_reads(stage, &mut deps) {
            Step::On => {}
            Step::Ends => return Reads::Fields(deps),
            Step::Whole => return Reads::Whole,
            Step::Unknown => return Reads::Unknown,
        }
    }
    Reads::Whole
}

/// What one stage's reads say of the stages after it.
enum Step {
    /// It hands on its input's other fields.
    On,
    /// It says exactly what it outputs.
    Ends,
    Whole,
    Unknown,
}

/// The reads of a stage that says exactly what it outputs: an expression
/// reads fields, or the whole document (`$$ROOT`).
fn ends(read: Option<()>) -> Step {
    read.map_or(Step::Whole, |()| Step::Ends)
}

fn accumulators(outputs: &Document, deps: &mut Deps) -> Option<()> {
    outputs
        .values()
        .filter_map(Bson::as_document)
        .flat_map(Document::values)
        .try_for_each(|arg| deps.expr(arg))
}

fn stage_reads(stage: &Document, deps: &mut Deps) -> Step {
    let Some((name, arg)) = stage.iter().next() else {
        return Step::Unknown;
    };
    match (name.as_str(), arg) {
        // A `$match` moved ahead of a `$replaceRoot` reads as any other
        // (measured 8.2.11, RM-536).
        (
            "$match" | super::hoist::PUSHED_MATCH | super::hoist::REDACT_MATCH,
            Bson::Document(filter),
        ) => {
            let mut paths = Vec::new();
            if filter_paths(filter, &mut paths).is_none() {
                return Step::Unknown;
            }
            deps.read(paths);
            Step::On
        }
        ("$unwind", spec) => {
            let Some(paths) = unwind_paths(spec) else {
                return Step::Unknown;
            };
            deps.read(vec![paths[0].clone()]);
            deps.written.extend(paths.into_iter().skip(1));
            Step::On
        }
        ("$sort" | super::shape::WINDOW_SORT, Bson::Document(spec)) => {
            deps.read(spec.keys().cloned().collect());
            Step::On
        }
        ("$limit" | "$skip" | "$sample" | "$unionWith" | "$out" | "$merge", _) => Step::On,
        // A recursive join reads what it starts with; its other fields are
        // the other collection's (measured 8.2.11, 2026-12-29).
        ("$graphLookup", Bson::Document(spec)) => {
            let (Some(start), Ok(joined)) = (spec.get("startWith"), spec.get_str("as")) else {
                return Step::Unknown;
            };
            if deps.expr(start).is_none() {
                return Step::Whole;
            }
            deps.written.insert(joined.to_string());
            Step::On
        }
        // A window reads its partition, its order and its functions'
        // arguments, and writes its outputs (measured 8.2.11, 2026-12-29).
        ("$setWindowFields" | "$_internalSetWindowFields", Bson::Document(spec)) => {
            let outputs = spec.get_document("output").cloned().unwrap_or_default();
            let functions: Vec<(&String, &Bson)> = outputs
                .values()
                .filter_map(Bson::as_document)
                .flatten()
                .filter(|(name, _)| *name != "window")
                .collect();
            // One that ranks reads the sort key kept beside the document,
            // and asks for all of it.
            if functions.iter().any(|(name, _)| {
                matches!(name.as_str(), "$rank" | "$denseRank" | "$documentNumber")
            }) {
                return Step::Whole;
            }
            // `$top` and the like order by fields named, not read as
            // expressions.
            let mut read_by = |arg: &Bson| -> Option<()> {
                let Some(arg) = arg.as_document().filter(|d| d.contains_key("sortBy")) else {
                    return deps.expr(arg);
                };
                for (name, value) in arg {
                    match value {
                        Bson::Document(by) if name == "sortBy" => {
                            deps.read(by.keys().cloned().collect());
                        }
                        value => deps.expr(value)?,
                    }
                }
                Some(())
            };
            let functions = functions.iter().try_for_each(|(_, arg)| read_by(arg));
            if let Ok(by) = spec.get_document("sortBy") {
                deps.read(by.keys().cloned().collect());
            }
            let read = spec
                .get("partitionBy")
                .map_or(Some(()), |by| deps.expr(by))
                .and(functions);
            if read.is_none() {
                return Step::Whole;
            }
            deps.written.extend(outputs.keys().cloned());
            Step::On
        }
        ("$addFields" | "$set", Bson::Document(fields)) => {
            for (_, v) in fields {
                if deps.expr(v).is_none() {
                    return Step::Whole;
                }
            }
            deps.written.extend(fields.keys().cloned());
            Step::On
        }
        // A join on fields reads the local one and writes `as`.
        ("$lookup", Bson::Document(spec)) if !spec.contains_key("pipeline") => {
            match (spec.get_str("localField"), spec.get_str("as")) {
                (Ok(local), Ok(joined)) => {
                    deps.read(vec![local.to_string()]);
                    deps.written.insert(joined.to_string());
                    Step::On
                }
                _ => Step::Unknown,
            }
        }
        // A join with a `pipeline` reads its `let` variables (and its
        // `localField`, when it has one) and writes `as`; the sub-pipeline
        // sees the local document only through `let` (measured 8.2.11,
        // RM-1006: `[{$lookup: {from, as, pipeline}}, {$group: {_id: "$a"}}]`
        // projects `{a: 1, _id: 0}`).
        ("$lookup", Bson::Document(spec)) => {
            let Ok(joined) = spec.get_str("as") else {
                return Step::Unknown;
            };
            if let Some(local) = spec.get("localField") {
                let Bson::String(local) = local else {
                    return Step::Unknown;
                };
                deps.read(vec![local.clone()]);
            }
            match spec.get("let") {
                None => {}
                Some(Bson::Document(vars)) => {
                    for v in vars.values() {
                        if deps.expr(v).is_none() {
                            return Step::Whole;
                        }
                    }
                }
                Some(_) => return Step::Unknown,
            }
            deps.written.insert(joined.to_string());
            Step::On
        }
        // An exclusion hides no later read: `[{$unset: "d"}, {$group: {_id:
        // "$d"}}]` reads `d` (measured 8.2.11, RM-827).
        ("$unset", _) => Step::On,
        ("$project", Bson::Document(spec)) if secantus_core::sbe::is_exclusion(spec) => Step::On,
        ("$project", Bson::Document(spec)) => ends(project_reads(spec, deps)),
        ("$replaceRoot", Bson::Document(spec)) => match spec.get("newRoot") {
            Some(v) => ends(deps.expr(v)),
            None => Step::Unknown,
        },
        ("$replaceWith", v) | ("$sortByCount", v) => ends(deps.expr(v)),
        ("$group", Bson::Document(spec)) => {
            for (k, v) in spec {
                let read = match (k.as_str(), v) {
                    ("_id", v) => deps.expr(v),
                    (_, Bson::Document(acc)) => acc.values().try_for_each(|a| deps.expr(a)),
                    _ => return Step::Unknown,
                };
                if read.is_none() {
                    return Step::Whole;
                }
            }
            Step::Ends
        }
        ("$bucket" | "$bucketAuto", Bson::Document(spec)) => {
            let Some(by) = spec.get("groupBy") else {
                return Step::Unknown;
            };
            let outputs = spec.get_document("output").cloned().unwrap_or_default();
            ends(deps.expr(by).and_then(|()| accumulators(&outputs, deps)))
        }
        ("$count", _) => Step::Ends,
        ("$redact", _) => Step::Whole,
        // Its pipelines' reads together: the whole document if one needs it.
        ("$facet", Bson::Document(facets)) => {
            let mut whole = false;
            for sub in facets.values() {
                let Some(stages) = sub.as_array() else {
                    return Step::Unknown;
                };
                let stages: Vec<Document> = stages
                    .iter()
                    .filter_map(|s| s.as_document().cloned())
                    .collect();
                match reads(&stages) {
                    Reads::Fields(inner) => {
                        deps.read(inner.fields.into_iter().collect());
                        deps.read(inner.id.into_iter().collect());
                    }
                    Reads::Whole => whole = true,
                    Reads::Unknown => return Step::Unknown,
                }
            }
            if whole {
                Step::Whole
            } else {
                Step::Ends
            }
        }
        _ => Step::Unknown,
    }
}

/// Whether `rest`, the stages mongod did not take into the query, read each
/// document's sort key, which the query must then compute
/// (`DepsTracker`'s `sortKey` metadata; measured 8.2.11, RM-428): a
/// `{$meta: "sortKey"}`, a `$rank`, `$denseRank` or `$documentNumber`
/// window, or a `$rankFusion`, in a stage or in a `$facet`'s pipelines,
/// before a stage that drops the metadata (a `$group`). A `$lookup`'s or
/// `$unionWith`'s pipeline reads other documents; a `$sort` in front
/// that produces the key does not stop the need.
pub(crate) fn reads_sort_key(rest: &[Bson]) -> bool {
    needs(rest, &reads_key)
}

/// Whether `rest` reads metadata the query sets, which stays with a whole
/// document only: mongod then adds no projection to the query (measured
/// 8.2.11, 2026-12-29).
pub(crate) fn reads_metadata(rest: &[Bson]) -> bool {
    needs(rest, &reads_meta)
}

/// [`reads_metadata`], of any kind but the sort key.
pub(crate) fn reads_held_metadata(rest: &[Bson]) -> bool {
    needs(rest, &|v| reads_kind(v, &|kind| kind != "sortKey"))
}

/// Whether `rest` reads the score of the query's `$text`.
pub(crate) fn reads_text_score(rest: &[Bson]) -> bool {
    needs(rest, &crate::text::reads_score)
}

fn meta(kind: &str) -> Bson {
    Bson::Document(bson::doc! { "$meta": kind })
}

/// Whether a stage of `rest` reads what `reads` looks for, ahead of one that
/// hands on none of it. What a `$redact` reads is not asked for.
fn needs(rest: &[Bson], reads: &dyn Fn(&Bson) -> bool) -> bool {
    for stage in rest {
        let Some((name, arg)) = stage.as_document().and_then(|d| d.iter().next()) else {
            return false;
        };
        match name.as_str() {
            "$lookup" | "$unionWith" | "$graphLookup" => continue,
            "$facet" => {
                return arg.as_document().is_some_and(|facets| {
                    facets.values().any(|sub| match sub {
                        Bson::Array(stages) => needs(stages, reads),
                        _ => false,
                    })
                });
            }
            "$redact" => return false,
            // Its rank window reads the sort key, and no other metadata; what
            // it groups hands on none.
            "$rankFusion" => return reads(&meta("sortKey")),
            // A `$rankFusion` a `$facet`'s pipeline holds is listed here
            // as the stages it expands into.
            "$_secantusFusePrep"
                if arg
                    .as_document()
                    .is_some_and(|p| p.get_str("kind") == Ok("rank")) =>
            {
                return reads(&meta("sortKey"))
            }
            // The stages of a `$score` read the one its first sets (measured
            // 8.2.11, 2026-12-29).
            "$_secantusScore" if reads(&meta("score")) => return true,
            _ => {}
        }
        if reads(arg) {
            return true;
        }
        if matches!(
            name.as_str(),
            "$group" | "$bucket" | "$bucketAuto" | "$sortByCount" | "$count"
        ) {
            return false;
        }
    }
    false
}

/// Whether an expression reads any metadata.
fn reads_meta(v: &Bson) -> bool {
    reads_kind(v, &|_| true)
}

/// Whether an expression reads metadata of a kind `wanted` takes.
fn reads_kind(v: &Bson, wanted: &dyn Fn(&str) -> bool) -> bool {
    match v {
        Bson::Document(d) => match (d.len(), d.get("$meta")) {
            (1, Some(Bson::String(kind))) => wanted(kind),
            _ => {
                !(d.len() == 1 && (d.contains_key("$literal") || d.contains_key("$const")))
                    && d.values().any(|v| reads_kind(v, wanted))
            }
        },
        Bson::Array(items) => items.iter().any(|v| reads_kind(v, wanted)),
        _ => false,
    }
}

/// Whether an argument reads a sort key: `{$meta: "sortKey"}`, or a
/// window function that ranks by it.
fn reads_key(v: &Bson) -> bool {
    match v {
        Bson::Document(d) => {
            if d.len() == 1 && d.get_str("$meta") == Ok("sortKey") {
                return true;
            }
            d.iter().any(|(k, x)| {
                matches!(k.as_str(), "$rank" | "$denseRank" | "$documentNumber")
                    || (k == "$_secantusFusePrep"
                        && x.as_document()
                            .is_some_and(|p| p.get_str("kind") == Ok("rank")))
                    || reads_key(x)
            })
        }
        Bson::Array(items) => items.iter().any(reads_key),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn p(stages: Vec<Document>) -> Option<Document> {
        projection(&stages)
    }

    #[test]
    fn the_score_is_asked_for_ahead_of_a_group_only() {
        let score = || doc! { "$meta": "textScore" };
        let of = |v: Vec<Document>| v.into_iter().map(Bson::Document).collect::<Vec<_>>();
        let project = doc! { "$project": { "s": score() } };
        assert!(reads_text_score(&of(vec![
            doc! { "$unwind": "$a" },
            project.clone()
        ])));
        assert!(reads_text_score(&of(vec![
            doc! { "$group": { "_id": null, "s": { "$sum": score() } } }
        ])));
        assert!(!reads_text_score(&of(vec![
            doc! { "$group": { "_id": "$a" } },
            project.clone()
        ])));
        assert!(!reads_text_score(&of(vec![doc! { "$redact": score() }])));
        assert!(!reads_text_score(&of(vec![doc! { "$project": {
            "s": { "$literal": score() }
        } }])));
        // A sort key is not metadata a held document carries.
        let key = of(vec![doc! { "$project": { "s": { "$meta": "sortKey" } } }]);
        assert!(reads_metadata(&key));
        assert!(!reads_held_metadata(&key));
        assert!(reads_held_metadata(&of(vec![project])));
    }

    // Every expectation is mongod 8.2.11's `PROJECTION_*` `transformBy`.
    #[test]
    fn reads_what_the_stages_need() {
        assert_eq!(
            p(vec![doc! { "$replaceRoot": { "newRoot": "$n" } }]),
            Some(doc! { "n": 1, "_id": 0 })
        );
        assert_eq!(
            p(vec![
                doc! { "$unwind": "$t" },
                doc! { "$project": { "y": 1, "b": 1, "a": 1 } }
            ]),
            Some(doc! { "_id": 1, "a": 1, "b": 1, "t": 1, "y": 1 })
        );
        assert_eq!(
            p(vec![
                doc! { "$addFields": { "z": "$a" } },
                doc! { "$project": { "z": 1 } }
            ]),
            Some(doc! { "_id": 1, "a": 1 })
        );
        assert_eq!(
            p(vec![
                doc! { "$replaceRoot": { "newRoot": { "x": "$n.k", "y": "$n" } } }
            ]),
            Some(doc! { "n": 1, "_id": 0 })
        );
        assert_eq!(
            p(vec![
                doc! { "$unwind": { "path": "$t", "includeArrayIndex": "i" } },
                doc! { "$project": { "i": 1 } }
            ]),
            Some(doc! { "_id": 1, "t": 1 })
        );
    }

    /// What a computed `$project` left in the pipeline reads (8.2.11,
    /// 2026-12-01; RM-920).
    #[test]
    fn a_computed_project_reads_its_paths() {
        let cases = [
            (doc! { "_id": "$a" }, Some(doc! { "a": 1, "_id": 0 })),
            (doc! { "_id": { "$literal": 1 } }, None),
            (
                doc! { "_id": { "z": "$a" } },
                Some(doc! { "_id": 1, "a": 1 }),
            ),
            (doc! { "_id": "$_id.q" }, Some(doc! { "_id.q": 1 })),
            (
                doc! { "_id": { "x": 1 }, "k": "$a" },
                Some(doc! { "_id.x": 1, "a": 1 }),
            ),
            (
                doc! { "b.c.k": "$a", "b.d": 1 },
                Some(doc! { "_id": 1, "a": 1, "b": 1 }),
            ),
            (
                doc! { "b": { "c": { "k": "$a" } } },
                Some(doc! { "_id": 1, "a": 1, "b": 1 }),
            ),
            (
                doc! { "b": { "_id": 1 }, "k": "$a" },
                Some(doc! { "_id": 1, "a": 1, "b._id": 1 }),
            ),
        ];
        for (spec, want) in cases {
            assert_eq!(p(vec![doc! { "$project": spec.clone() }]), want, "{spec}");
        }
    }

    #[test]
    fn the_whole_document_needs_no_projection() {
        assert_eq!(p(vec![doc! { "$unwind": "$t" }]), None);
        assert_eq!(
            p(vec![
                doc! { "$unwind": "$t" },
                doc! { "$project": { "a": 0 } }
            ]),
            None
        );
        assert_eq!(
            p(vec![doc! { "$replaceRoot": { "newRoot": "$$ROOT" } }]),
            None
        );
        assert_eq!(
            p(vec![
                doc! { "$addFields": { "z": 1 } },
                doc! { "$replaceRoot": { "newRoot": "$z" } }
            ]),
            None
        );
    }

    /// Each answer is mongod 8.2.11's, measured 2026-11-30 (RM-827).
    #[test]
    fn an_exclusion_is_taken_when_the_whole_document_is_read() {
        let join = doc! { "$lookup": {
        "from": "f", "localField": "a", "foreignField": "k", "as": "z" } };
        let after = |stage: Document| takes_exclusion(&[join.clone(), stage]);
        assert_eq!(takes_exclusion(std::slice::from_ref(&join)), Some(true));
        for stage in [
            doc! { "$unset": "z" },
            doc! { "$redact": "$$KEEP" },
            doc! { "$unionWith": "f" },
            doc! { "$addFields": { "q": "$$ROOT" } },
            doc! { "$replaceWith": { "x": "$$CURRENT" } },
            doc! { "$facet": { "x": [{ "$group": { "_id": "$b" } }], "y": [{ "$limit": 1 }] } },
            doc! { "$group": { "_id": null, "x": { "$push": "$$ROOT" } } },
        ] {
            assert_eq!(after(stage.clone()), Some(true), "{stage}");
        }
        for stage in [
            doc! { "$group": { "_id": "$z" } },
            doc! { "$count": "n" },
            doc! { "$sortByCount": "$a" },
            doc! { "$bucketAuto": { "groupBy": "$a", "buckets": 2 } },
            doc! { "$facet": { "x": [{ "$count": "n" }] } },
            doc! { "$project": { "_id": 0, "k": { "$add": ["$b", 1] } } },
        ] {
            assert_eq!(after(stage.clone()), Some(false), "{stage}");
        }
        // A `$sample` behind the join goes ahead of the exclusion.
        assert_eq!(after(doc! { "$sample": { "size": 1 } }), Some(false));
    }

    /// A `$lookup` with a `pipeline` reads only its `let` and `localField`
    /// (measured 8.2.11, RM-1006).
    #[test]
    fn a_pipeline_lookup_reads_its_let() {
        let group = doc! { "$group": { "_id": "$a" } };
        let join = doc! { "$lookup": { "from": "f", "as": "j", "pipeline": [] } };
        assert_eq!(
            p(vec![join, group.clone()]),
            Some(doc! { "a": 1, "_id": 0 })
        );
        let join = doc! { "$lookup": {
        "from": "f", "as": "j", "let": { "v": "$$ROOT" }, "pipeline": [] } };
        assert_eq!(p(vec![join, group]), None);
    }

    /// A `$lookup` reads its local field and writes its `as`, and an
    /// exclusion hides no later read (measured 8.2.11, RM-827).
    #[test]
    fn a_lookup_writes_its_as_and_an_exclusion_hides_nothing() {
        let join = doc! { "$lookup": {
        "from": "f", "localField": "a", "foreignField": "k", "as": "d.z" } };
        assert_eq!(
            p(vec![join.clone(), doc! { "$group": { "_id": "$d" } }]),
            Some(doc! { "a": 1, "d": 1, "_id": 0 })
        );
        assert_eq!(
            p(vec![join, doc! { "$group": { "_id": "$d.z.k" } }]),
            Some(doc! { "a": 1, "_id": 0 })
        );
        for hidden in [doc! { "$unset": "d" }, doc! { "$project": { "d": 0 } }] {
            assert_eq!(
                p(vec![hidden, doc! { "$group": { "_id": "$d" } }]),
                Some(doc! { "d": 1, "_id": 0 })
            );
        }
    }

    #[test]
    fn a_rank_in_a_facet_reads_the_sort_key_and_a_group_stops_the_need() {
        let rank = bson::doc! { "$setWindowFields": {
        "sortBy": { "x": 1 }, "output": { "r": { "$rank": {} } } } };
        let facet = Bson::Document(bson::doc! { "$facet": { "f": [rank.clone()] } });
        assert!(reads_sort_key(&[facet]));
        let group = Bson::Document(bson::doc! { "$group": { "_id": "$x" } });
        assert!(!reads_sort_key(&[group, Bson::Document(rank.clone())]));
        let lookup = Bson::Document(bson::doc! { "$lookup": {
        "from": "s", "pipeline": [rank], "as": "j" } });
        assert!(!reads_sort_key(&[lookup]));
    }
}
