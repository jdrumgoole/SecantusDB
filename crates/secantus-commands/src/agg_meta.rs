//! `{$meta: "recordId"}` and `{$meta: "indexKey"}` in an `aggregate`.
//!
//! The pipeline engine keeps no metadata with a document, so `$meta`
//! evaluates to MISSING there. mongod has the two where its query executor
//! hands the document over (measured 8.2.11, 2026-10-16):
//!
//! * the record id only in a `$project` the query layer takes -- the first
//!   stage after nothing but `$match`es. `$addFields` / `$set` add nothing,
//!   and neither does a `$project` behind a `$sort` or another stage;
//! * the index key, when the read is one index scan, in the stages that
//!   pass the document on with its metadata (`$project`, `$addFields`,
//!   `$set`, `$match`, `$sort`, ...), however many of them come first.
//!
//! Here each such `$meta` is rewritten into a read of a field the documents
//! are given before the pipeline runs, and the fields are taken off again
//! after the stages that read them.

use bson::{Bson, Document};

/// The field a document's record id is handed to the pipeline under.
pub(crate) const RECORD_ID: &str = "__secantus_meta_recordId";
/// The field a document's index key is handed to the pipeline under.
pub(crate) const INDEX_KEY: &str = "__secantus_meta_indexKey";
/// The field a `$sort` (or `$geoNear`) leaves its sort key in.
pub(crate) const SORT_KEY: &str = secantus_core::SORT_KEY_FIELD;
/// The field that marks a document with no sort key at all (RM-522).
pub(crate) const NO_SORT_KEY: &str = secantus_core::NO_SORT_KEY_FIELD;
/// The fields a `$geoNear` leaves its distance and point in.
pub(crate) const GEO_DISTANCE: &str = "__secantus_meta_geoNearDistance";
pub(crate) const GEO_POINT: &str = "__secantus_meta_geoNearPoint";
const GEO_FIELDS: [(&str, &str); 2] = [
    ("geoNearDistance", GEO_DISTANCE),
    ("geoNearPoint", GEO_POINT),
];

/// The stages a document's sort key and `$geoNear` metadata pass through
/// (measured 8.2.11: `$match`, `$limit`, `$skip`, `$addFields`, `$project`,
/// `$unwind` and a later `$sort` keep them; a `$group` reads them and drops
/// them; a second `$_internalSetWindowFields` ranks by the key the first
/// passed on, 2026-11-10, RM-410). A `$replaceRoot` / `$replaceWith`, a
/// `$lookup` (in either engine) and a `$setWindowFields` keep them too, a
/// `$setWindowFields` that sorts with the key of its own `$sort`
/// (2026-11-13, RM-520).
const KEEPS_SORT_METADATA: &[&str] = &[
    "$project",
    "$addFields",
    "$set",
    "$match",
    "$unset",
    "$sort",
    "$limit",
    "$skip",
    "$unwind",
    "$_internalSetWindowFields",
    "$replaceRoot",
    "$replaceWith",
    "$lookup",
    "$setWindowFields",
    "$_secantusCarry",
    // The outer documents keep theirs; the ones it adds carry their
    // sub-pipeline's (8.2.11, 2026-11-18, RM-630; see `key_union_documents`).
    "$unionWith",
    // Each keeps the key it is handed; a `$fill` that fills by a `method`
    // runs a window and sets that window's key (8.2.11, 2026-11-23, RM-632;
    // see `fill_sort_key`).
    "$graphLookup",
    "$fill",
    // Where the stages move between mongod's engines: no stage of its own.
    secantus_core::sbe::ENGINE_STAGE,
    // Passes each document on as it is.
    secantus_core::aggregate::INHIBIT_OPTIMIZATION,
    // Each hands its documents on with the key they came with, the score one
    // sets beside it (8.2.11, 2026-12-29).
    "$sample",
    "$_secantusSetMetadata",
    "$_secantusScore",
    "$densify",
    crate::vector_pipeline::RELEASE,
];

/// The stages that make documents of their own out of the ones they read,
/// their key among the rest (measured 8.2.11, 2026-12-29).
const GATHERS: &[&str] = &["$group", "$bucket", "$bucketAuto", "$sortByCount", "$count"];

/// The `$_secantusSortKey` that writes the key of the `$sort` mongod runs a
/// `$setWindowFields` behind, on its partition and then its `sortBy` (a
/// computed partition is a field mongod sets for it first, and a constant one
/// is none); `None` when the stage sorts on neither and passes on the key it
/// is handed (measured 8.2.11, 2026-11-13, RM-520).
fn window_sort_key(spec: &Bson) -> Option<Bson> {
    let spec = spec.as_document()?;
    let sort_by = match spec.get("sortBy") {
        None => None,
        // A `sortBy` the stage refuses is left for it to refuse.
        Some(by) => {
            secantus_core::aggregate::sort_fields(by).ok()?;
            Some(by.as_document()?)
        }
    };
    // A constant partition is no partition: mongod sorts on none.
    let partition = spec
        .get("partitionBy")
        .filter(|by| !secantus_core::aggregate::is_constant_expression(by, &[]));
    if sort_by.is_none() && partition.is_none() {
        return None;
    }
    let mut by = Document::new();
    let mut computed = None;
    match partition {
        Some(Bson::String(p)) if p.starts_with('$') && !p.starts_with("$$") => {
            by.insert(&p[1..], 1);
        }
        Some(expr) => computed = Some(expr.clone()),
        None => {}
    }
    for (k, v) in sort_by.into_iter().flatten() {
        by.insert(k.clone(), v.clone());
    }
    let mut stage = bson::doc! { "into": SORT_KEY };
    if !by.is_empty() {
        stage.insert("by", by);
    }
    if let Some(expr) = computed {
        stage.insert("partitionBy", expr);
    }
    Some(Bson::Document(bson::doc! { "$_secantusSortKey": stage }))
}

/// The `$_secantusSortKey` for a `$fill`: mongod runs one that fills an
/// output by a `method` as a `$setWindowFields`, which sets that window's
/// key; a `$fill` of values only is an `$addFields` and keeps the key it is
/// handed (measured 8.2.11, 2026-11-23, RM-632).
fn fill_sort_key(spec: &Bson) -> Option<Bson> {
    let window = secantus_core::fill::window(spec.as_document()?)?;
    window_sort_key(&Bson::Document(window))
}

/// The stages whose documents carry no sort key at all, not even the empty
/// one: each makes new documents, and a `$sort` behind it gives them none
/// either (measured 8.2.11, 2026-11-13, RM-522: `$_internalSetWindowFields`
/// refuses a `$rank`, `$denseRank` or `$documentNumber` behind each, and
/// `{$meta: "sortKey"}` is missing).
const DROPS_SORT_KEY: &[&str] = &[
    "$group",
    "$bucket",
    "$bucketAuto",
    "$sortByCount",
    "$count",
    "$facet",
    "$redact",
    "$documents",
];

/// The metadata a stage must find set, by a `$text`, a `$geoNear` or a
/// `$score`, and mongod's name for each in the refusal (40218).
const REQUIRED: [(&str, &str); 5] = [
    ("textScore", "text score"),
    ("score", "score"),
    ("scoreDetails", "scoreDetails"),
    ("geoNearDistance", "$geoNear distance"),
    ("geoNearPoint", "$geoNear point"),
];

fn unavailable(kind: &str) -> (i32, String) {
    (
        40218,
        format!("query requires {kind} metadata, but it is not available"),
    )
}

/// mongod's refusal of a `$match` whose `$expr` reads metadata, made as the
/// stage parses: it is checked against what a query of its own could supply,
/// so a `$text` or a `$geoNear` in front of it does not help. A `$text` in the
/// same filter does, and the read is missing (measured 8.2.11, 2026-12-29).
pub(crate) fn filter_problem(filter: &Document) -> Option<(i32, String)> {
    let searches = crate::text::holds(filter);
    let filter = Bson::Document(filter.clone());
    REQUIRED
        .iter()
        .filter(|(kind, _)| !(searches && matches!(*kind, "textScore" | "score")))
        .find(|(kind, _)| mentions(&filter, kind))
        .map(|(_, name)| unavailable(name))
}

/// mongod's refusal of a pipeline that reads metadata no stage of it sets,
/// made once the whole of it has parsed (measured 8.2.11, 2026-12-29). A
/// `$redact` reads it as missing. The read of a `$sort` behind nothing but
/// `$match`es comes last, from the query system (`pushed_prefix`).
pub(crate) fn unavailable_read(pipeline: &[Bson]) -> Option<(i32, String)> {
    let searches = crate::text_pipeline::leads(pipeline);
    let vector = crate::vector_pipeline::leads(pipeline);
    let near = pipeline.first().is_some_and(|s| name(s) == "$geoNear");
    let scored = pipeline.iter().any(|s| crate::hybrid::sets_score(name(s)));
    // At the stage `at`, whose documents may have the score of a search.
    let missing = |spec: &Bson, at: usize| {
        REQUIRED
            .iter()
            .filter(|(kind, _)| match *kind {
                "textScore" => !searches,
                "score" => !searches && !scored && !crate::vector_pipeline::scores(&pipeline[..at]),
                "scoreDetails" => !scored,
                _ => !near && !vector,
            })
            .find(|(kind, _)| mentions(spec, kind))
            .map(|(_, name)| unavailable(name))
    };
    let mut only_matches = true;
    let mut pushed = None;
    for (at, stage) in pipeline.iter().enumerate() {
        let (name, Some(spec)) = (
            name(stage),
            stage.as_document().and_then(|d| d.values().next()),
        ) else {
            continue;
        };
        let found = match name {
            "$match" | "$redact" | "$unionWith" => None,
            // Its pipeline has metadata of its own.
            "$lookup" => spec
                .as_document()
                .and_then(|d| d.get("let"))
                .and_then(|bound| missing(bound, at)),
            _ => missing(spec, at),
        };
        match found {
            Some((code, message)) if name == "$sort" && only_matches => {
                pushed = Some((
                    code,
                    format!(
                        "Failed to determine whether query system can provide a DISTINCT_SCAN \
                         grouping :: caused by :: {message}"
                    ),
                ));
            }
            Some(problem) => return Some(problem),
            None => {}
        }
        only_matches &= name == "$match";
    }
    pushed
}

/// The reads [`unavailable_read`] leaves, made reads of nothing: those of a
/// `$redact`, an order by metadata only a search service sets, and one by a
/// `randVal` behind a stage that hands on no metadata. `whole` is the
/// pipeline with the stages of the view it reads in front.
pub(crate) fn settle_missing(pipeline: &mut [Bson], whole: &[Bson]) {
    let searches = crate::text_pipeline::leads(whole);
    let near = whole.first().is_some_and(|s| name(s) == "$geoNear");
    let set = Set {
        text: searches,
        search: crate::vector_pipeline::leads(whole),
        vector: crate::vector_pipeline::leads(whole),
        near,
    };
    settle_missing_in(pipeline, set);
}

/// The metadata the first stage of a pipeline sets.
#[derive(Clone, Copy)]
struct Set {
    text: bool,
    /// A `$vectorSearch`.
    search: bool,
    /// The score of one may be in reach.
    vector: bool,
    near: bool,
}

fn settle_missing_in(pipeline: &mut [Bson], mut have: Set) {
    let mut dropped = false;
    for stage in pipeline {
        let name = name(stage).to_string();
        // What an order by which is an order by nothing. A `$unionWith` may
        // bring documents a search found (`vector_pipeline::united`).
        have.vector |= name == "$unionWith";
        let unset = |kind: &str| match kind {
            "vectorSearchScore" => !have.vector,
            // Behind a search it parses, and nothing sets it.
            "geoNearDistance" => have.search && !have.near,
            _ => true,
        };
        match name.as_str() {
            "$group" | "$bucket" | "$bucketAuto" | "$sortByCount" | "$count" => dropped = true,
            "$sort" => {
                if let Some(Bson::Document(by)) =
                    stage.as_document_mut().and_then(|d| d.get_mut("$sort"))
                {
                    for kind in UNSET_ORDERS {
                        if unset(kind) && (dropped || kind != "randVal") {
                            sort_by_field(by, kind, UNSET, 1);
                        }
                    }
                }
            }
            "$redact" => {
                for (kind, _) in REQUIRED {
                    let set = match kind {
                        "textScore" => have.text,
                        "score" => have.text || have.search,
                        "scoreDetails" => false,
                        _ => have.near,
                    };
                    if !set {
                        replace_with(stage, kind, &Bson::String("$$REMOVE".into()));
                    }
                }
            }
            "$setWindowFields" | "$fill" => {
                for kind in UNSET_ORDERS.into_iter().filter(|kind| unset(kind)) {
                    window_order(stage, kind, UNSET, 1);
                }
            }
            "$lookup" | "$unionWith" => {
                if let Some(Bson::Array(inner)) = stage
                    .as_document_mut()
                    .and_then(|d| d.get_mut(&name))
                    .and_then(Bson::as_document_mut)
                    .and_then(|d| d.get_mut("pipeline"))
                {
                    let whole = inner.clone();
                    settle_missing(inner, &whole);
                }
            }
            "$facet" => {
                if let Some(Bson::Document(facets)) =
                    stage.as_document_mut().and_then(|d| d.get_mut("$facet"))
                {
                    for (_, inner) in facets.iter_mut() {
                        if let Bson::Array(inner) = inner {
                            settle_missing_in(inner, have);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// The metadata an order may be by that a pipeline may not set.
const UNSET_ORDERS: [&str; 4] = [
    "searchScore",
    "vectorSearchScore",
    "randVal",
    "geoNearDistance",
];

/// A field no document has.
pub(crate) const UNSET: &str = "__secantus_meta_unset";

/// `sort` with its `{$meta: kind}` keys the field `field`'s, in `direction`.
pub(crate) fn sort_by_field(sort: &mut Document, kind: &str, field: &str, direction: i32) {
    let by_kind = |v: &Bson| {
        v.as_document()
            .is_some_and(|d| d.len() == 1 && d.get_str("$meta") == Ok(kind))
    };
    if sort.values().any(by_kind) {
        *sort = std::mem::take(sort)
            .into_iter()
            .map(|(k, v)| {
                if by_kind(&v) {
                    (field.to_string(), Bson::Int32(direction))
                } else {
                    (k, v)
                }
            })
            .collect();
    }
}

/// The spec of a `$setWindowFields` with each metadata key of its `sortBy` a
/// field's, for the checks of the rest.
pub(crate) fn sort_by_any_field(spec: &mut Bson) {
    if let Some(Bson::Document(by)) = spec.as_document_mut().and_then(|d| d.get_mut("sortBy")) {
        for (at, (_, v)) in by.iter_mut().enumerate() {
            if v.as_document()
                .is_some_and(|d| d.len() == 1 && d.contains_key("$meta"))
            {
                *v = Bson::Int32(if at == 0 { 1 } else { -1 });
            }
        }
    }
}

/// [`sort_by_field`] for the `sortBy` of a `$setWindowFields` or a `$fill`.
pub(crate) fn window_order(stage: &mut Bson, kind: &str, field: &str, direction: i32) {
    let spec = stage
        .as_document_mut()
        .and_then(|d| d.iter_mut().next())
        .filter(|(name, _)| matches!(name.as_str(), "$setWindowFields" | "$fill"))
        .map(|(_, spec)| spec);
    if let Some(Bson::Document(sort)) = spec
        .and_then(Bson::as_document_mut)
        .and_then(|d| d.get_mut("sortBy"))
    {
        sort_by_field(sort, kind, field, direction);
    }
}

/// The stages that keep a document's metadata as they pass it on.
const KEEPS_METADATA: &[&str] = &[
    "$project",
    "$addFields",
    "$set",
    "$match",
    "$unset",
    "$sort",
    "$limit",
    "$skip",
    secantus_core::aggregate::INHIBIT_OPTIMIZATION,
];

/// What [`rewrite`] did.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Rewritten {
    /// The documents need [`RECORD_ID`].
    pub record_id: bool,
    /// The documents need [`INDEX_KEY`].
    pub index_key: bool,
}

fn name(stage: &Bson) -> &str {
    stage
        .as_document()
        .and_then(|d| d.keys().next())
        .map_or("", String::as_str)
}

/// Whether `v` reads `field` (a `"$field"` [`replace`] left there).
pub(crate) fn reads(v: &Bson, field: &str) -> bool {
    match v {
        Bson::String(s) => s.strip_prefix('$') == Some(field),
        Bson::Document(d) => d.values().any(|x| reads(x, field)),
        Bson::Array(items) => items.iter().any(|x| reads(x, field)),
        _ => false,
    }
}

/// Replace each `{$meta: kind}` in `v` with a read of `field`.
pub(crate) fn replace(v: &mut Bson, kind: &str, field: &str) -> bool {
    match v {
        Bson::Document(d) => {
            if d.len() == 1 {
                if let Some(Bson::String(k)) = d.get("$meta") {
                    if k == kind {
                        *v = Bson::String(format!("${field}"));
                        return true;
                    }
                    return false;
                }
                if d.contains_key("$literal") || d.contains_key("$const") {
                    return false;
                }
            }
            let mut any = false;
            for (_, x) in d.iter_mut() {
                any |= replace(x, kind, field);
            }
            any
        }
        Bson::Array(items) => {
            let mut any = false;
            for x in items.iter_mut() {
                any |= replace(x, kind, field);
            }
            any
        }
        _ => false,
    }
}

/// Rewrite the `$meta`s mongod answers in `remaining`, the stages left
/// after the read of `pipeline` (the whole pipeline, a view's in front).
pub(crate) fn rewrite(pipeline: &[Bson], remaining: &mut Vec<Bson>) -> Rewritten {
    let mut done = Rewritten::default();
    // The record id: a `$project` behind nothing but `$match`es.
    let first_other = pipeline.iter().find(|s| name(s) != "$match");
    if let (Some(first), Some(stage)) = (first_other, remaining.first_mut()) {
        if name(first) == "$project" && first == &*stage {
            done.record_id = replace(stage, "recordId", RECORD_ID);
        }
    }
    // The index key, through the run of stages that keep it.
    let run = remaining
        .iter()
        .take_while(|s| KEEPS_METADATA.contains(&name(s)))
        .count();
    for stage in remaining.iter_mut().take(run) {
        done.index_key |= replace(stage, "indexKey", INDEX_KEY);
    }
    if done.record_id || done.index_key {
        let mut gone: Vec<Bson> = Vec::new();
        if done.record_id {
            gone.push(Bson::String(RECORD_ID.to_string()));
        }
        if done.index_key {
            gone.push(Bson::String(INDEX_KEY.to_string()));
        }
        let at = run.max(1).min(remaining.len());
        remaining.insert(at, Bson::Document(bson::doc! { "$unset": gone }));
    }
    done
}

/// Whether `v` holds a `{$meta: kind}`.
pub(crate) fn mentions(v: &Bson, kind: &str) -> bool {
    match v {
        Bson::Document(d) => {
            if d.len() == 1 {
                if let Some(Bson::String(k)) = d.get("$meta") {
                    return k == kind;
                }
                if d.contains_key("$literal") || d.contains_key("$const") {
                    return false;
                }
            }
            d.values().any(|x| mentions(x, kind))
        }
        Bson::Array(items) => items.iter().any(|x| mentions(x, kind)),
        _ => false,
    }
}

/// A `{$meta: "sortKey"}` read of [`SORT_KEY`]. The field holds the key as
/// a `$_internalSetWindowFields` compares it, an empty array's part the real
/// `undefined` mongod gives it (RM-525: this engine used to read that part
/// as MISSING, and gave it as null).
///
/// A document with no key (one a `$densify` made, RM-631) gives it missing.
fn sort_key_read() -> Bson {
    let key = format!("${SORT_KEY}");
    Bson::Document(bson::doc! { "$cond": [
        { "$eq": [{ "$type": &key }, "missing"] },
        "$$REMOVE",
        &key,
    ] })
}

/// Whether `stage` reads a document's sort-key metadata: a `{$meta:
/// "sortKey"}`, or a `$_internalSetWindowFields` whose `$rank` or
/// `$denseRank` compares the key a `$sort` in front attached (mongod 8.2.1
/// and 8.2.11, RM-410; `$setWindowFields` ranks behind its own `$sort`),
/// or whose `$documentNumber` asks for it as they do: the documents its
/// partition cache holds carry it (8.2.11, RM-10051: twelve documents
/// under a `[k, n]` key hold 1356 bytes on Windows, with none 1292).
pub(crate) fn reads_sort_key(stage: &Bson) -> bool {
    if mentions(stage, "sortKey") {
        return true;
    }
    let Some(Bson::Document(spec)) = stage
        .as_document()
        .and_then(|d| d.get("$_internalSetWindowFields"))
    else {
        return false;
    };
    spec.get_document("output").is_ok_and(|output| {
        output.values().filter_map(Bson::as_document).any(|f| {
            f.contains_key("$rank")
                || f.contains_key("$denseRank")
                || f.contains_key("$documentNumber")
        })
    })
}

/// Whether `stage` has the pipeline it is in give its documents a sort key.
/// What a `$unionWith`'s or a `$lookup`'s own pipeline reads is asked of
/// that one.
fn asks_for_sort_key(stage: &Bson) -> bool {
    let spec = stage.as_document().and_then(|d| d.values().next());
    let spec = spec.and_then(Bson::as_document);
    match name(stage) {
        "$unionWith" => false,
        "$lookup" => spec
            .and_then(|spec| spec.get("let"))
            .is_some_and(|bound| mentions(bound, "sortKey")),
        "$setWindowFields" => {
            let output = spec.and_then(|spec| spec.get_document("output").ok());
            let ranks = |f: &Document| {
                let by_key = ["$rank", "$denseRank", "$documentNumber"];
                by_key.iter().any(|how| f.contains_key(how))
            };
            mentions(stage, "sortKey")
                || output.is_some_and(|o| o.values().filter_map(Bson::as_document).any(ranks))
        }
        _ => reads_sort_key(stage),
    }
}

/// Whether `stage` is a `$_internalSetWindowFields` whose output reads each
/// document's sort key to number it: `$rank`, `$denseRank`, and
/// `$documentNumber`, which mongod refuses as they do with no key at all
/// (8.2.11, RM-522), though it ranks nothing by it.
fn ranks_by_sort_key(stage: &Bson) -> bool {
    let Some(Bson::Document(spec)) = stage
        .as_document()
        .and_then(|d| d.get("$_internalSetWindowFields"))
    else {
        return false;
    };
    spec.get_document("output").is_ok_and(|output| {
        output.values().filter_map(Bson::as_document).any(|f| {
            f.contains_key("$rank")
                || f.contains_key("$denseRank")
                || f.contains_key("$documentNumber")
        })
    })
}

/// Whether a stage in `stages` ranks documents that may carry no sort key:
/// it comes behind a stage in [`DROPS_SORT_KEY`] or a `$unionWith`.
pub(crate) fn ranks_with_no_sort_key(stages: &[Bson]) -> bool {
    stages.iter().enumerate().any(|(i, s)| {
        ranks_by_sort_key(s)
            && stages[..i].iter().any(|b| {
                DROPS_SORT_KEY.contains(&name(b)) || matches!(name(b), "$unionWith" | "$densify")
            })
    })
}

/// Whether the rewrite has anything to do in `stages`.
pub(crate) fn needs_sort_metadata(stages: &[Bson]) -> bool {
    stages.iter().any(|s| {
        reads_sort_key(s)
            || ["sortKey", "geoNearDistance", "geoNearPoint"]
                .iter()
                .any(|k| mentions(s, k))
    }) || ranks_with_no_sort_key(stages)
        || stages.iter().any(is_loose_hand_on)
}

/// Whether the documents `$unionWith` at `stages[at]` adds reach a rank
/// with no sort key. mongod's sub-pipeline gives them the empty key only
/// when a `{$meta: "sortKey"}` reads them before the rank does, and never
/// when it ends behind a stage in [`DROPS_SORT_KEY`] (8.2.11, 2026-11-13,
/// RM-522: `$unionWith`, then a rank, is refused; with an `$addFields` of
/// the key in between, it ties).
fn union_adds_no_sort_key(stages: &[Bson], at: usize) -> bool {
    let rest = &stages[at + 1..];
    let Some(rank) = rest.iter().position(ranks_by_sort_key) else {
        return false;
    };
    let between = &rest[..rank];
    if between.iter().any(|s| DROPS_SORT_KEY.contains(&name(s))) {
        // New documents: those are refused whatever this stage added.
        return false;
    }
    let sub: &[Bson] = stages[at]
        .as_document()
        .and_then(|d| d.get_document("$unionWith").ok())
        .and_then(|spec| spec.get_array("pipeline").ok())
        .map_or(&[], |sub| sub.as_slice());
    let sub_drops = sub.iter().any(|s| DROPS_SORT_KEY.contains(&name(s)));
    // A reader at the end of the sub-pipeline gives its documents the empty
    // key as one between does, and it is where mongod moves a reader that
    // followed the `$unionWith` (8.2.11, 2026-12-03, RM-1007:
    // `[{$unionWith: {coll, pipeline: [{$addFields: {m: {$meta:
    // "sortKey"}}}]}}, rank]` ties).
    let read = |s: &Bson| mentions(s, "sortKey");
    // A search gives them one (measured 8.2.11, 2026-12-29).
    if !sub_drops && crate::vector_pipeline::leads(sub) {
        return false;
    }
    sub_drops || !(between.iter().any(read) || sub.iter().any(read))
}

/// Whether the documents a `$unionWith` adds come with a sort key a stage of
/// its pipeline set (measured 8.2.11, 2026-12-29).
fn union_sets_key(stage: &Bson) -> bool {
    let sub = stage
        .as_document()
        .and_then(|d| d.get_document("$unionWith").ok())
        .and_then(|spec| spec.get_array("pipeline").ok());
    let Some(sub) = sub else { return false };
    // Its documents have the empty one, at least.
    if sub.iter().any(asks_for_sort_key) {
        return true;
    }
    sub.iter().enumerate().any(|(at, s)| match name(s) {
        // The one the query layer runs.
        "$sort" | "$densify" => sub[..at].iter().all(|s| name(s) == "$match"),
        "$geoNear" | "$unionWith" => true,
        "$setWindowFields" | "$fill" => sets_own_key(s),
        other => other == crate::vector_pipeline::STAGE,
    })
}

/// The `$sort` mongod runs a `$densify` behind, on its partition and then its
/// field.
fn densify_sort(stage: &Bson) -> Option<Document> {
    let spec = stage.as_document()?.get_document("$densify").ok()?;
    let field = spec.get_str("field").ok();
    let field = field.filter(|f| !f.is_empty() && !f.starts_with('$'))?;
    let partition = spec.get_array("partitionByFields").into_iter().flatten();
    let mut by: Document = partition
        .filter_map(|f| Some((f.as_str()?.to_string(), Bson::Int32(1))))
        .collect();
    by.insert(field, 1);
    Some(by)
}

/// The `$sort` mongod's query layer runs of `pipeline` over `coll`, that of a
/// `$densify`, a `$setWindowFields` or a `$fill` among them.
pub(crate) fn query_sort(coll: &str, pipeline: &[Bson]) -> Option<Document> {
    // `None`: by a value it computes, which no query sorts by.
    let own = |s: &Bson| -> Option<Option<Document>> {
        if let Some(by) = densify_sort(s) {
            return Some(Some(by));
        }
        let key = key_of_own_sort(s)?;
        let key = key.as_document()?.get_document("$_secantusSortKey").ok()?;
        let by = key.get_document("by").ok().cloned();
        Some(by.filter(|_| !key.contains_key("partitionBy")))
    };
    let first = pipeline
        .iter()
        .enumerate()
        .find_map(|(at, s)| Some((at, own(s)?)));
    let Some((at, by)) = first else {
        return crate::explain::pipeline_canonical(coll, pipeline).sort;
    };
    let mut front = pipeline[..at].to_vec();
    if let Some(by) = by {
        // It sorts again what a `$sort` just ahead of it sorted.
        while front.last().is_some_and(|s| name(s) == "$sort") {
            front.pop();
        }
        front.push(Bson::Document(bson::doc! { "$sort": by }));
    }
    crate::explain::pipeline_canonical(coll, &front).sort
}

/// The key of the sort a `$setWindowFields` or a `$fill` runs behind
/// ([`window_sort_key`], [`fill_sort_key`]).
fn key_of_own_sort(stage: &Bson) -> Option<Bson> {
    let spec = |name| stage.as_document().and_then(|d| d.get(name));
    let window = spec("$setWindowFields").and_then(window_sort_key);
    window.or_else(|| spec("$fill").and_then(fill_sort_key))
}

/// Whether `stage` runs behind a sort of its own, whose key its documents
/// then carry ([`window_sort_key`], [`fill_sort_key`]).
fn sets_own_key(stage: &Bson) -> bool {
    key_of_own_sort(stage).is_some()
}

/// Replace each `{$meta: kind}` the stage reads of its own documents with
/// `with`: a `$lookup`'s `let`, which its pipeline reads its variables from
/// and not their metadata (RM-521), and nothing of a `$unionWith`.
fn replace_reads(stage: &mut Bson, kind: &str, with: &Bson) {
    match name(stage) {
        "$unionWith" => {}
        "$lookup" => {
            let spec = stage.as_document_mut().and_then(|d| d.get_mut("$lookup"));
            let bound = spec
                .and_then(Bson::as_document_mut)
                .and_then(|d| d.get_mut("let"));
            if let Some(bound) = bound {
                replace_with(bound, kind, with);
            }
        }
        _ => replace_with(stage, kind, with),
    }
}

/// Whether no stage writes a sort key because mongod's dependency analysis
/// never asked for one. It walks the stages front to back and stops at the
/// first `$_internalInhibitOptimization`, which says nothing of what it
/// needs; a sort key read only behind that stage is not asked for, so the
/// read and every `$sort` leave the documents with none at all (mongod
/// 8.2.11, RM-518: `{$meta: "sortKey"}` there is missing and a rank is
/// refused). A reader ahead of it asks, a `$lookup` or `$unionWith`
/// sub-pipeline's for its own documents only, and a `$geoNear` sets the key
/// whatever is asked.
fn sort_key_unrequested(stages: &[Bson]) -> bool {
    let Some(at) = stages
        .iter()
        .position(|s| name(s) == secantus_core::aggregate::INHIBIT_OPTIMIZATION)
    else {
        return false;
    };
    !stages[..at].iter().any(|s| {
        name(s) == "$geoNear" || (!matches!(name(s), "$lookup" | "$unionWith") && reads_sort_key(s))
    })
}

/// Mark the documents `$unionWith` adds as carrying no sort key: a stage
/// at the end of its sub-pipeline, which the stage gets when it has none.
fn mark_union_documents(stage: &mut Bson) {
    let mark = Bson::Document(bson::doc! { "$set": { NO_SORT_KEY: true } });
    let Some(outer) = stage.as_document_mut() else {
        return;
    };
    match outer.get_mut("$unionWith") {
        Some(Bson::String(coll)) => {
            let coll = coll.clone();
            outer.insert(
                "$unionWith",
                bson::doc! { "coll": coll, "pipeline": [mark] },
            );
        }
        Some(Bson::Document(spec)) => match spec.get_mut("pipeline") {
            Some(Bson::Array(sub)) => sub.push(mark),
            _ => {
                spec.insert("pipeline", vec![mark]);
            }
        },
        _ => {}
    }
}

/// Give the documents `$unionWith` adds the sort key their sub-pipeline
/// leaves them, as mongod passes it on to a later `{$meta: "sortKey"}`
/// (8.2.11, 2026-11-18, RM-630): the key of the `$sort` its query layer runs,
/// of a window or of a search, and none behind a stage that makes new
/// documents. Where nothing set one a document has none; `inside`, it gives
/// the empty key, as the read at the sub-pipeline's end does.
fn key_union_documents(stage: &mut Bson, inside: bool) {
    let Some(outer) = stage.as_document_mut() else {
        return;
    };
    let spec = match outer.get_mut("$unionWith") {
        Some(Bson::String(coll)) => {
            let coll = coll.clone();
            outer.insert("$unionWith", bson::doc! { "coll": coll, "pipeline": [] });
            match outer.get_mut("$unionWith") {
                Some(Bson::Document(spec)) => spec,
                _ => return,
            }
        }
        Some(Bson::Document(spec)) => spec,
        _ => return,
    };
    if !matches!(spec.get("pipeline"), Some(Bson::Array(_))) {
        spec.insert("pipeline", Vec::<Bson>::new());
    }
    let Some(Bson::Array(sub)) = spec.get_mut("pipeline") else {
        return;
    };
    sub.push(if inside {
        strict_hand_on()
    } else {
        loose_hand_on()
    });
}

/// The stage that ends a sub-pipeline by handing on its documents' sort
/// keys, the empty one for a document nothing gave one.
fn strict_hand_on() -> Bson {
    Bson::Document(bson::doc! { "$set": { SORT_KEY: { "$meta": "sortKey" } } })
}

/// The stage that ends a sub-pipeline by handing on the sort keys its
/// documents have, and none for a document without one.
fn loose_hand_on() -> Bson {
    Bson::Document(bson::doc! { "$set": { SORT_KEY: format!("${SORT_KEY}") } })
}

pub(crate) fn is_loose_hand_on(stage: &Bson) -> bool {
    *stage == loose_hand_on()
}

/// Whether `stages` end by handing their documents' sort key on
/// ([`key_union_documents`]). The `$unionWith`s that stage was moved ahead of
/// have it in their own pipelines.
fn hands_on_sort_key(stages: &[Bson]) -> bool {
    let end = stages.iter().rposition(|s| name(s) != "$unionWith");
    let stages = &stages[..end.map_or(0, |at| at + 1)];
    crate::vector_pipeline::handed_on(stages).any(|field| field == SORT_KEY)
}

/// Replace each `{$meta: kind}` in `v` with `with`.
pub(crate) fn replace_with(v: &mut Bson, kind: &str, with: &Bson) {
    match v {
        Bson::Document(d) => {
            if d.len() == 1 {
                if let Some(Bson::String(k)) = d.get("$meta") {
                    if k == kind {
                        *v = with.clone();
                    }
                    return;
                }
                if d.contains_key("$literal") || d.contains_key("$const") {
                    return;
                }
            }
            for (_, x) in d.iter_mut() {
                replace_with(x, kind, with);
            }
        }
        Bson::Array(items) => {
            for x in items.iter_mut() {
                replace_with(x, kind, with);
            }
        }
        _ => {}
    }
}

/// An inclusion `$project` (one that names a field to keep or compute).
pub(crate) fn is_inclusion(spec: &Document) -> bool {
    spec.iter().any(|(k, v)| {
        k != "_id"
            && !matches!(v, Bson::Int32(0) | Bson::Int64(0) | Bson::Boolean(false))
            && !matches!(v, Bson::Double(d) if *d == 0.0)
    })
}

/// `{$meta: "sortKey"}`, `"geoNearDistance"` and `"geoNearPoint"`, which
/// mongod keeps from a `$sort` or a `$geoNear` through the stages in
/// [`KEEPS_SORT_METADATA`] and into a `$group`. Each is rewritten into a read
/// of a field the stage that sets it is made to write, and the fields come
/// off again where the metadata ends. With no sort key in reach, `$addFields`
/// and `$group` give `[]` (mongod 8.2.11) and the other stages are left to
/// refuse it; in `$match` and `$redact` the sort key is always missing (a
/// leading `$match` becomes the query, whose `$expr` sees it missing too).
///
/// A document with no sort key at all -- behind a stage in
/// [`DROPS_SORT_KEY`], or added by a `$unionWith` -- gives `{$meta:
/// "sortKey"}` as missing and has a rank refused (RM-522).
///
/// Only the `$sort` mongod's query layer runs sets the key: `query_sort`
/// gives its pattern, mongod's pipeline front as `explain` models it
/// (`explain::pipeline_canonical`, which moves a `$sort` ahead of an
/// `$unwind` that leaves its fields alone), and the first `$sort` of
/// `stages` with that pattern is the one. A `$sort` the pipeline runs itself
/// sorts and leaves the key it was handed: the query layer's sort's, `[]`, or
/// a `$geoNear`'s distance (mongod 8.2.11, 2026-11-13, RM-523: its
/// `DocumentSourceSort` writes the key only when built to, as the one a
/// `$setWindowFields` runs behind is). `query_sort` is asked only when a
/// stage reads the metadata.
pub(crate) fn rewrite_sort_metadata(
    stages: &mut Vec<Bson>,
    query_sort: impl FnOnce() -> Option<Document>,
) {
    if !needs_sort_metadata(stages) {
        return;
    }
    // The query layer's sort, until the `$sort` that is it has run.
    rewrite_reads(stages, query_sort(), Reach::default());
}

/// The metadata in reach of the first stage of a pipeline.
#[derive(Clone, Copy, Default)]
struct Reach {
    /// The hidden fields in place: the sort key's, and the `$geoNear`'s.
    sort_live: bool,
    geo_live: bool,
    /// The `$geoNear`'s end at a stage ahead.
    geo_ended: bool,
    /// No document has a sort key at all (behind a stage in
    /// `DROPS_SORT_KEY`).
    keyless: bool,
    /// The pipeline is one of a `$facet`'s in one whose documents may bring
    /// their metadata back: it stays on them.
    held: bool,
    /// A search found the documents: a `$redact` keeps their metadata, and
    /// reads it (measured 8.2.11, 2026-12-29).
    found: bool,
}

/// [`rewrite_sort_metadata`] of `stages`, whose documents come with `reach`.
/// A `$facet`'s pipelines continue from the reach of the `$facet`: a
/// `{$meta: "sortKey"}` there reads the key the documents carry (mongod
/// 8.2.11, 2026-11-18, RM-625).
fn rewrite_reads(stages: &mut Vec<Bson>, mut query_sort: Option<Document>, reach: Reach) {
    let mut out: Vec<Bson> = Vec::with_capacity(stages.len() + 4);
    let within = reach.held;
    let Reach {
        mut sort_live,
        mut geo_live,
        mut geo_ended,
        mut keyless,
        mut found,
        held: _,
    } = reach;
    // The documents a `$unionWith` added carry `NO_SORT_KEY` (RM-522).
    let mut marked = false;
    let n = stages.len();
    let mut all = std::mem::take(stages);
    // A sort gives its documents their key where a stage of the same
    // pipeline asks for it, and the documents have the empty one there
    // without a sort; one behind a `$unionWith` asks for no key of its
    // sub-pipeline's (measured 8.2.11, 2026-12-29).
    let asked = within
        || crate::vector_pipeline::releases(&all)
        || all
            .iter()
            .any(|s| !is_loose_hand_on(s) && asks_for_sort_key(s));
    // The sort of a window that the query layer does not run writes the key
    // whether or not one asks (measured 8.2.11, 2026-12-29).
    let front = query_sort.clone();
    let writes = |key: &Bson| {
        let key = key
            .as_document()
            .and_then(|d| d.get_document("$_secantusSortKey").ok());
        let computed = key.is_some_and(|key| key.contains_key("partitionBy"));
        let by = key.and_then(|key| key.get_document("by").ok());
        asked || computed || by != front.as_ref()
    };
    if !asked {
        query_sort = None;
    } else if let Some(last) = all.iter_mut().find(|s| is_loose_hand_on(s)) {
        *last = strict_hand_on();
    }
    if sort_key_unrequested(&all) {
        keyless = true;
    }
    let unions: Vec<bool> = (0..all.len())
        .map(|i| name(&all[i]) == "$unionWith" && union_adds_no_sort_key(&all, i))
        .collect();
    // A rank lies behind each stage.
    let all_ranks_ahead: Vec<bool> = (0..all.len())
        .map(|i| all[i + 1..].iter().any(ranks_by_sort_key))
        .collect();
    let all_reads: Vec<bool> = all
        .iter()
        .map(|s| mentions(s, "sortKey") || is_loose_hand_on(s))
        .collect();
    // What a stage behind one that makes documents of its own may bring back.
    let held = within || crate::vector_pipeline::releases(&all);
    let all_loose: Vec<bool> = all.iter().map(is_loose_hand_on).collect();
    let swap = crate::vector_pipeline::SWAPS_WITH_UNION;
    let all_swap: Vec<bool> = all.iter().map(|s| swap.contains(&name(s))).collect();
    let handed = within || hands_on_sort_key(&all);
    for (i, stage) in all.iter().enumerate() {
        let mut stage = stage.clone();
        let name = name(&stage).to_string();
        let keeps = KEEPS_SORT_METADATA.contains(&name.as_str())
            || (found && matches!(name.as_str(), "$redact"));
        // The `$sort` a `$setWindowFields` parses into writes each document's
        // sort key itself (`outputSortKeyMetadata`), so a window `explain` runs
        // behind `$_internalInhibitOptimization` as its two stages still ranks
        // by it: the dependency analysis that left the key unasked-for ends
        // there (mongod 8.2.11: the window reports its memory, RM-1098).
        if name == "$sort"
            && stage
                .as_document()
                .and_then(|d| d.get("$sort"))
                .is_some_and(secantus_core::aggregate::is_window_sort)
        {
            keyless = false;
        }
        // So does the one a `$setWindowFields` (or a `$fill` in an order)
        // runs behind, over documents that had no key: those of a `$group`,
        // or all of them where no key was asked for (mongod 8.2.12,
        // 2026-12-30: `[{$redact}, {$setWindowFields: {sortBy: {b: 1}}},
        // {$project: {k: {$meta: "sortKey"}}}]` gives `[b]`).
        let key = |field: &str| stage.as_document().and_then(|d| d.get(field));
        if key("$setWindowFields").and_then(window_sort_key).is_some()
            || key("$fill").and_then(fill_sort_key).is_some()
        {
            keyless = false;
        }
        // The key an outer rewrite gave a `$unionWith`'s documents
        // ([`key_union_documents`]) is in place behind it, for a reader
        // mongod moved into the sub-pipeline (RM-1007).
        if name == "$_secantusSortKey" && !keyless {
            found |= crate::vector_pipeline::is_search_key(&stage);
            out.push(stage);
            sort_live = true;
            continue;
        }
        // With no key at all, `{$meta: "sortKey"}` is missing in every stage
        // (a `$group`'s `_id` null, a `$push` of it nothing), behind a later
        // `$sort` too; and a rank is refused, for which the documents are
        // marked as they reach it (mongod 8.2.11, RM-522).
        if keyless {
            if (keeps || GATHERS.contains(&name.as_str())) && !sets_own_key(&stage) {
                let none = Bson::String("$$REMOVE".into());
                replace_reads(&mut stage, "sortKey", &none);
            }
            if ranks_by_sort_key(&stage) {
                out.push(Bson::Document(bson::doc! { "$set": { NO_SORT_KEY: true } }));
            }
        }
        if name == "$unionWith" && !keyless {
            let read = all_reads[i + 1..].iter().position(|reads| *reads);
            if let Some(read) = read {
                // mongod reads it in the sub-pipeline, where a document with
                // no key gives the empty one; behind any other stage, one it
                // added with none gives nothing (measured 8.2.11,
                // 2026-12-29).
                let loose = all_loose[i + 1 + read];
                let inside = !loose && all_swap[i + 1..=i + 1 + read].iter().all(|swaps| *swaps);
                let keyed = union_sets_key(&stage);
                if !sort_live && (keyed || !inside) {
                    // The documents ahead of it read as they do with no key:
                    // none where the read is of one made the root again.
                    let mut until = all[i + 1..=i + read].iter().map(self::name);
                    let ended = until.any(|name| DROPS_SORT_KEY.contains(&name));
                    if !loose && !ended {
                        let none = bson::doc! { SORT_KEY: { "$literal": [] } };
                        out.push(Bson::Document(bson::doc! { "$set": none }));
                    }
                    sort_live = true;
                }
                if sort_live && (keyed || inside) {
                    key_union_documents(&mut stage, inside);
                }
            } else if sort_live {
                key_union_documents(&mut stage, false);
            }
        }
        if unions[i] && !keyless {
            mark_union_documents(&mut stage);
            marked = true;
        }
        if marked && name == "$project" {
            // An inclusion projection would drop the mark.
            if let Some(Bson::Document(spec)) =
                stage.as_document_mut().and_then(|d| d.get_mut("$project"))
            {
                if is_inclusion(spec) {
                    spec.insert(NO_SORT_KEY, 1);
                }
            }
        }
        // `$match` and `$redact` never see a sort key: there it is MISSING,
        // after a `$sort` too (mongod 8.2.11, 2026-10-22; RM-252).
        if name == "$match" || (name == "$redact" && !keeps) {
            replace_with(&mut stage, "sortKey", &Bson::String("$$REMOVE".into()));
        }
        // A window that sorts sets the key itself, in front of it (below);
        // any other stage reads the one it is handed (RM-621), the empty key
        // when nothing set one.
        let sorts_itself = sets_own_key(&stage);
        let key_here = sort_live || sorts_itself;
        if keeps || GATHERS.contains(&name.as_str()) {
            let empty = || Bson::Document(bson::doc! { "$literal": [] });
            let read = if key_here { sort_key_read() } else { empty() };
            replace_reads(&mut stage, "sortKey", &read);
            if geo_live {
                if let Some(Bson::Document(by)) =
                    stage.as_document_mut().and_then(|d| d.get_mut("$sort"))
                {
                    sort_by_field(by, "geoNearDistance", GEO_DISTANCE, -1);
                }
                window_order(&mut stage, "geoNearDistance", GEO_DISTANCE, -1);
                for (kind, field) in GEO_FIELDS {
                    replace_reads(&mut stage, kind, &Bson::String(format!("${field}")));
                }
            }
        }
        if name == "$redact" && geo_live {
            replace(&mut stage, "geoNearDistance", GEO_DISTANCE);
            replace(&mut stage, "geoNearPoint", GEO_POINT);
        } else if geo_ended && !matches!(name.as_str(), "$lookup" | "$unionWith") {
            // Behind the stage it ended at, the metadata is missing.
            for kind in ["geoNearDistance", "geoNearPoint"] {
                replace_with(&mut stage, kind, &Bson::String("$$REMOVE".into()));
            }
        }
        let mut unset_behind: Option<Vec<&str>> = None;
        if name == "$facet" {
            let reach = Reach {
                sort_live,
                geo_live,
                geo_ended,
                keyless,
                found,
                held,
            };
            let facets = stage.as_document_mut().and_then(|d| d.get_mut("$facet"));
            let facets = facets.and_then(Bson::as_document_mut);
            for (_, sub) in facets.into_iter().flat_map(Document::iter_mut) {
                if let Bson::Array(sub) = sub {
                    if sort_live || geo_live || needs_sort_metadata(sub) {
                        rewrite_reads(sub, None, reach);
                    }
                }
            }
        }
        let live: Vec<&str> = [
            (sort_live, SORT_KEY),
            (geo_live, GEO_DISTANCE),
            (geo_live, GEO_POINT),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, f)| *f)
        .collect();
        if !keeps && !live.is_empty() {
            if name == "$facet" {
                // Each facet pipeline takes the fields off itself.
            } else if name == "$redact" && geo_live {
                // It reads them, and the next stage does not.
                unset_behind = Some(live.clone());
            } else if !GATHERS.contains(&name.as_str()) {
                // The metadata ends here; take its fields off first.
                out.push(Bson::Document(bson::doc! { "$unset": live.clone() }));
            }
            sort_live = false;
            geo_ended |= geo_live;
            geo_live = false;
        } else if name == "$project" && !live.is_empty() {
            // An inclusion projection would drop the fields a later stage
            // still reads the metadata from.
            if let Some(Bson::Document(spec)) =
                stage.as_document_mut().and_then(|d| d.get_mut("$project"))
            {
                if is_inclusion(spec) {
                    for f in &live {
                        spec.insert(*f, 1);
                    }
                }
            }
        }
        match name.as_str() {
            "$sort" => {
                let by = stage
                    .as_document()
                    .and_then(|d| d.get_document("$sort").ok())
                    .filter(|by| query_sort.as_ref() == Some(*by))
                    .cloned();
                out.push(stage);
                if let Some(by) = by {
                    query_sort = None;
                    out.push(Bson::Document(
                        bson::doc! { "$_secantusSortKey": { "into": SORT_KEY, "by": by } },
                    ));
                    sort_live = true;
                }
                continue;
            }
            "$geoNear" => {
                let mut copy = bson::Document::new();
                if let Some(Bson::Document(spec)) =
                    stage.as_document_mut().and_then(|d| d.get_mut("$geoNear"))
                {
                    let dist = match spec.get("distanceField") {
                        Some(Bson::String(f)) => f.clone(),
                        _ => {
                            spec.insert("distanceField", GEO_DISTANCE);
                            GEO_DISTANCE.to_string()
                        }
                    };
                    let point = match spec.get("includeLocs") {
                        Some(Bson::String(f)) => f.clone(),
                        _ => {
                            spec.insert("includeLocs", GEO_POINT);
                            GEO_POINT.to_string()
                        }
                    };
                    if dist != GEO_DISTANCE {
                        copy.insert(GEO_DISTANCE, format!("${dist}"));
                    }
                    if point != GEO_POINT {
                        copy.insert(GEO_POINT, format!("${point}"));
                    }
                    copy.insert(SORT_KEY, vec![Bson::String(format!("${GEO_DISTANCE}"))]);
                }
                out.push(stage);
                if !copy.is_empty() {
                    // Two steps: the sort key reads the distance just copied.
                    let sort_key = copy.remove(SORT_KEY);
                    if !copy.is_empty() {
                        out.push(Bson::Document(bson::doc! { "$set": copy }));
                    }
                    if let Some(sk) = sort_key {
                        out.push(Bson::Document(bson::doc! { "$set": { SORT_KEY: sk } }));
                    }
                    geo_live = true;
                    sort_live = true;
                }
                continue;
            }
            // A stage that makes a new document from each: the metadata
            // goes with it, as mongod copies it over.
            // The mark a `$unionWith` left goes with it too (RM-522).
            "$replaceRoot" | "$replaceWith" if !live.is_empty() || marked => {
                let mut fields = live.clone();
                if marked {
                    fields.push(NO_SORT_KEY);
                }
                stage = Bson::Document(bson::doc! {
                    "$_secantusCarry": { "stage": stage, "fields": fields }
                });
            }
            "$_secantusCarry" if !live.is_empty() || marked => {
                if let Some(Bson::Document(spec)) = stage
                    .as_document_mut()
                    .and_then(|d| d.get_mut("$_secantusCarry"))
                {
                    let mut fields = spec.get_array("fields").cloned().unwrap_or_default();
                    fields.extend(live.iter().map(|f| Bson::String((*f).to_string())));
                    if marked {
                        fields.push(Bson::String(NO_SORT_KEY.to_string()));
                    }
                    spec.insert("fields", fields);
                }
            }
            // mongod 8.2.11 gives each document `$densify` passes on the
            // key of the field it densified by, `[n]` (not its partition's,
            // and over any key it was handed), and the documents it makes
            // none at all: `{$meta: "sortKey"}` is missing on them and a
            // rank refuses them (2026-11-18, RM-631).
            "$densify" => {
                // Its `$sort` sets one where the query layer runs it; else
                // the documents keep theirs, the empty one where nothing set
                // any (measured 8.2.11, 2026-12-29).
                let sort = densify_sort(&stage).filter(|by| query_sort.as_ref() == Some(by));
                if let Some(field) = sort.and_then(|by| by.keys().last().cloned()) {
                    query_sort = None;
                    out.push(Bson::Document(bson::doc! {
                        "$_secantusSortKey": { "into": SORT_KEY, "by": { field: 1 } }
                    }));
                } else if asked && !sort_live && !keyless {
                    let none = bson::doc! { SORT_KEY: { "$literal": [] } };
                    out.push(Bson::Document(bson::doc! { "$set": none }));
                }
                out.push(stage);
                if keyless {
                    continue;
                }
                if all_ranks_ahead[i] {
                    out.push(Bson::Document(bson::doc! { "$set": { NO_SORT_KEY: {
                        "$cond": [
                            { "$eq": [{ "$type": format!("${SORT_KEY}") }, "missing"] },
                            true,
                            "$$REMOVE",
                        ]
                    } } }));
                    marked = true;
                }
                sort_live = true;
                continue;
            }
            "$setWindowFields" => {
                if let Some(key) = stage
                    .as_document()
                    .and_then(|d| d.get("$setWindowFields"))
                    .and_then(window_sort_key)
                    .filter(writes)
                {
                    out.push(key);
                    sort_live = true;
                }
            }
            "$fill" => {
                if let Some(key) = stage
                    .as_document()
                    .and_then(|d| d.get("$fill"))
                    .and_then(fill_sort_key)
                    .filter(writes)
                {
                    out.push(key);
                    sort_live = true;
                }
            }
            _ => {}
        }
        let ranks = ranks_by_sort_key(&stage);
        out.push(stage);
        if let Some(fields) = unset_behind {
            out.push(Bson::Document(bson::doc! { "$unset": fields }));
        }
        if sorts_itself {
            // Its documents have a key again (measured 8.2.11, 2026-12-29).
            (keyless, marked) = (false, false);
        } else if keyless && held && crate::vector_pipeline::unwraps(&all[i]) {
            // A document the metadata went into another with.
            (keyless, sort_live) = (false, true);
        } else if DROPS_SORT_KEY.contains(&name.as_str()) && !keeps {
            keyless = true;
            marked = false;
        } else if ranks {
            // Every document that passed carried a key: one with none was
            // refused there.
            marked = false;
        }
        if i + 1 == n && (sort_live || geo_live) {
            let live: Vec<&str> = [
                (sort_live && !handed, SORT_KEY),
                (geo_live, GEO_DISTANCE),
                (geo_live, GEO_POINT),
            ]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, f)| *f)
            .collect();
            if !live.is_empty() {
                out.push(Bson::Document(bson::doc! { "$unset": live }));
            }
        }
    }
    // A pipeline ending on a `$sort` or `$geoNear` leaves its fields set.
    let tail_live: Vec<&str> = [
        (sort_live && !handed, SORT_KEY),
        (geo_live, GEO_DISTANCE),
        (geo_live, GEO_POINT),
    ]
    .iter()
    .filter(|(on, _)| *on)
    .map(|(_, f)| *f)
    .collect();
    let ends_unset = out.last().is_some_and(|s| name(s) == "$unset");
    if !tail_live.is_empty() && !ends_unset {
        out.push(Bson::Document(bson::doc! { "$unset": tail_live }));
    }
    *stages = out;
}

/// Give each of `docs` its record id and index key, where known.
pub(crate) fn attach(
    docs: &mut [Document],
    record_ids: Option<&[Option<crate::storage::RecordId>]>,
    index_keys: Option<&[Document]>,
) {
    for (i, doc) in docs.iter_mut().enumerate() {
        if let Some(Some(rid)) = record_ids.map(|r| &r[i]) {
            doc.insert(RECORD_ID, rid.to_bson());
        }
        if let Some(key) = index_keys.map(|k| &k[i]) {
            doc.insert(INDEX_KEY, Bson::Document(key.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn stages(v: Vec<Document>) -> Vec<Bson> {
        v.into_iter().map(Bson::Document).collect()
    }

    #[test]
    fn a_read_of_metadata_no_stage_sets_is_refused() {
        let score = || doc! { "$meta": "textScore" };
        let search = doc! { "$match": { "$text": { "$search": "x" } } };
        let project = doc! { "$project": { "s": score() } };
        assert_eq!(
            unavailable_read(&stages(vec![search, project.clone()])),
            None
        );
        let (code, message) = unavailable_read(&stages(vec![project])).unwrap_or_default();
        assert_eq!(code, 40218);
        assert!(message.starts_with("query requires text score metadata"));
        // From the query system, where the sort is the query's.
        let sort = doc! { "$sort": { "s": score() } };
        let (code, message) = unavailable_read(&stages(vec![sort])).unwrap_or_default();
        assert_eq!(code, 40218);
        assert!(message.starts_with("Failed to determine"));
    }

    #[test]
    fn a_sort_by_a_random_value_behind_a_group_reads_none() {
        let sort = doc! { "$sort": { "_id": 1, "r": { "$meta": "randVal" } } };
        let mut alone = stages(vec![sort.clone()]);
        let whole = alone.clone();
        settle_missing(&mut alone, &whole);
        assert_eq!(alone, whole);
        let mut grouped = stages(vec![doc! { "$group": { "_id": "$a" } }, sort]);
        let whole = grouped.clone();
        settle_missing(&mut grouped, &whole);
        assert_eq!(
            grouped[1],
            Bson::Document(doc! { "$sort": { "_id": 1, UNSET: 1 } })
        );
    }

    #[test]
    fn a_project_behind_matches_reads_the_record_id() {
        let pipeline = stages(vec![
            doc! { "$match": { "a": 1 } },
            doc! { "$project": { "r": { "$ifNull": [{ "$meta": "recordId" }, 0] } } },
        ]);
        let mut remaining = pipeline[1..].to_vec();
        let done = rewrite(&pipeline, &mut remaining);
        assert_eq!(
            done,
            Rewritten {
                record_id: true,
                index_key: false
            }
        );
        assert_eq!(
            remaining,
            stages(vec![
                doc! { "$project": { "r": { "$ifNull": [format!("${RECORD_ID}"), 0] } } },
                doc! { "$unset": [RECORD_ID] },
            ])
        );
    }

    #[test]
    fn add_fields_and_a_later_project_have_no_record_id() {
        for pipeline in [
            stages(vec![
                doc! { "$addFields": { "r": { "$meta": "recordId" } } },
            ]),
            stages(vec![
                doc! { "$sort": { "a": 1 } },
                doc! { "$project": { "r": { "$meta": "recordId" } } },
            ]),
        ] {
            let mut remaining = pipeline.clone();
            assert_eq!(rewrite(&pipeline, &mut remaining), Rewritten::default());
            assert_eq!(remaining, pipeline);
        }
    }

    #[test]
    fn the_index_key_reaches_through_stages_that_keep_it() {
        let pipeline = stages(vec![
            doc! { "$addFields": { "q": 1 } },
            doc! { "$project": { "k": { "$meta": "indexKey" } } },
            doc! { "$group": { "_id": { "$meta": "indexKey" } } },
        ]);
        let mut remaining = pipeline.clone();
        let done = rewrite(&pipeline, &mut remaining);
        assert_eq!(
            done,
            Rewritten {
                record_id: false,
                index_key: true
            }
        );
        assert_eq!(
            remaining[1],
            Bson::Document(doc! { "$project": { "k": format!("${INDEX_KEY}") } })
        );
        assert_eq!(remaining[2], Bson::Document(doc! { "$unset": [INDEX_KEY] }));
        // Past a `$group` the key is gone, as it is on mongod.
        assert_eq!(remaining[3], pipeline[2]);
    }

    #[test]
    fn a_sort_key_is_written_after_the_sort_and_taken_off_at_a_group() {
        let mut stages = stages(vec![
            doc! { "$sort": { "a": 1 } },
            doc! { "$project": { "a": 1 } },
            doc! { "$project": { "k": { "$meta": "sortKey" } } },
            doc! { "$group": { "_id": { "$meta": "sortKey" } } },
            doc! { "$project": { "k": { "$meta": "sortKey" } } },
        ]);
        rewrite_sort_metadata(&mut stages, || Some(doc! { "a": 1 }));
        let read = sort_key_read();
        assert_eq!(
            stages,
            self::stages(vec![
                doc! { "$sort": { "a": 1 } },
                doc! { "$_secantusSortKey": { "into": SORT_KEY, "by": { "a": 1 } } },
                // An inclusion projection carries the key on.
                doc! { "$project": { "a": 1, SORT_KEY: 1 } },
                doc! { "$project": { "k": read.clone(), SORT_KEY: 1 } },
                doc! { "$group": { "_id": read } },
                // Past the `$group` there is no sort key: it is missing
                // (mongod 8.2.11, RM-522).
                doc! { "$project": { "k": "$$REMOVE" } },
            ])
        );
    }

    /// A `$_internalSetWindowFields` that ranks reads the sort key the
    /// `$sort` in front left, through stages that keep it and through
    /// itself to a second window (RM-410), and so does one that numbers
    /// documents, whose cache holds them with it (RM-10051); one that only
    /// computes, and a `$setWindowFields`, which ranks behind its own
    /// `$sort`, read none.
    #[test]
    fn an_internal_window_that_ranks_reads_the_sort_key() {
        let rank = doc! { "$_internalSetWindowFields": {
        "sortBy": { "n": 1 }, "output": { "r": { "$rank": {} } } } };
        let number = doc! { "$_internalSetWindowFields": {
        "sortBy": { "n": 1 }, "output": { "x": { "$documentNumber": {} } } } };
        assert!(reads_sort_key(&Bson::Document(rank.clone())));
        assert!(reads_sort_key(&Bson::Document(number.clone())));
        let sum = doc! { "$_internalSetWindowFields": {
        "sortBy": { "n": 1 }, "output": { "x": { "$sum": "$n" } } } };
        assert!(!reads_sort_key(&Bson::Document(sum)));
        let public = doc! { "$setWindowFields": {
        "sortBy": { "n": 1 }, "output": { "r": { "$rank": {} } } } };
        assert!(!reads_sort_key(&Bson::Document(public)));

        let mut piped = stages(vec![
            doc! { "$sort": { "k": 1 } },
            doc! { "$addFields": { "z": 1 } },
            number.clone(),
            rank.clone(),
        ]);
        rewrite_sort_metadata(&mut piped, || Some(doc! { "k": 1 }));
        assert_eq!(
            piped,
            stages(vec![
                doc! { "$sort": { "k": 1 } },
                doc! { "$_secantusSortKey": { "into": SORT_KEY, "by": { "k": 1 } } },
                doc! { "$addFields": { "z": 1 } },
                number,
                rank.clone(),
                doc! { "$unset": [SORT_KEY] },
            ])
        );

        // No `$sort` in reach: nothing to read, and every document ties.
        let mut alone = stages(vec![rank.clone()]);
        rewrite_sort_metadata(&mut alone, || None);
        assert_eq!(alone, stages(vec![rank]));
    }

    /// A `$replaceRoot` / `$replaceWith`, a `$lookup` and a
    /// `$setWindowFields` that does not sort pass the key on; a
    /// `$replaceRoot` runs carried so its new documents keep it, and a
    /// `$lookup`'s sub-pipeline is not rewritten (RM-520).
    #[test]
    fn the_sort_key_passes_through_stages_that_keep_it() {
        let meta = doc! { "$addFields": { "m": { "$meta": "sortKey" } } };
        let lookup = doc! { "$lookup": { "from": "c", "pipeline": [
        { "$addFields": { "m": { "$meta": "sortKey" } } }], "as": "j" } };
        let window = doc! { "$setWindowFields": { "output": { "x": { "$sum": 1 } } } };
        let mut piped = stages(vec![
            doc! { "$sort": { "k": 1 } },
            doc! { "$replaceWith": "$$ROOT" },
            lookup.clone(),
            secantus_core_engine(),
            window.clone(),
            meta,
        ]);
        rewrite_sort_metadata(&mut piped, || Some(doc! { "k": 1 }));
        assert_eq!(
            piped,
            stages(vec![
                doc! { "$sort": { "k": 1 } },
                doc! { "$_secantusSortKey": { "into": SORT_KEY, "by": { "k": 1 } } },
                doc! { "$_secantusCarry": {
                "stage": { "$replaceWith": "$$ROOT" }, "fields": [SORT_KEY] } },
                lookup,
                secantus_core_engine(),
                window,
                doc! { "$addFields": { "m": sort_key_read() } },
                doc! { "$unset": [SORT_KEY] },
            ])
        );
    }

    fn secantus_core_engine() -> Document {
        doc! { secantus_core::sbe::ENGINE_STAGE: true }
    }

    /// A `$setWindowFields` on a partition or a `sortBy` sets the key of the
    /// `$sort` mongod runs it behind; a constant partition is none (mongod
    /// 8.2.11, 2026-11-13, RM-520).
    #[test]
    fn a_window_that_sorts_sets_its_own_key() {
        let key = |spec: Document| window_sort_key(&Bson::Document(spec));
        assert_eq!(
            key(doc! { "partitionBy": "$p", "sortBy": { "n": -1 }, "output": {} }),
            Some(Bson::Document(doc! { "$_secantusSortKey": {
            "into": SORT_KEY, "by": { "p": 1, "n": -1 } } }))
        );
        assert_eq!(
            key(doc! { "partitionBy": { "$mod": ["$n", 2] }, "output": {} }),
            Some(Bson::Document(doc! { "$_secantusSortKey": {
            "into": SORT_KEY, "partitionBy": { "$mod": ["$n", 2] } } }))
        );
        assert_eq!(
            key(doc! { "partitionBy": { "$literal": "x" }, "sortBy": { "n": 1 }, "output": {} }),
            Some(Bson::Document(doc! { "$_secantusSortKey": {
            "into": SORT_KEY, "by": { "n": 1 } } }))
        );
        assert_eq!(key(doc! { "partitionBy": "x", "output": {} }), None);
        assert_eq!(key(doc! { "output": {} }), None);
        // A `sortBy` the stage refuses is its to refuse.
        assert_eq!(key(doc! { "sortBy": { "n": 2 }, "output": {} }), None);

        let window = doc! { "$setWindowFields": {
        "sortBy": { "n": 1 }, "output": { "x": { "$push": { "$meta": "sortKey" } } } } };
        let mut piped = stages(vec![
            window.clone(),
            doc! { "$addFields": { "m": { "$meta": "sortKey" } } },
        ]);
        rewrite_sort_metadata(&mut piped, || None);
        assert_eq!(
            piped,
            stages(vec![
                doc! { "$_secantusSortKey": { "into": SORT_KEY, "by": { "n": 1 } } },
                // Its own `$meta` reads the key it sets (RM-621).
                doc! { "$setWindowFields": { "sortBy": { "n": 1 },
                "output": { "x": { "$push": sort_key_read() } } } },
                doc! { "$addFields": { "m": sort_key_read() } },
                doc! { "$unset": [SORT_KEY] },
            ])
        );
    }

    /// Behind a `$group` no document has a sort key, a later `$sort`
    /// gives it none (only the query layer's sets one, RM-523), `{$meta:
    /// "sortKey"}` is missing and a rank is refused: the documents are
    /// marked as they reach it (RM-522).
    #[test]
    fn behind_a_group_there_is_no_sort_key() {
        let rank = doc! { "$_internalSetWindowFields": {
        "sortBy": { "_id": 1 }, "output": { "r": { "$documentNumber": {} } } } };
        let mut piped = stages(vec![
            doc! { "$group": { "_id": "$k", "m": { "$push": { "$meta": "sortKey" } } } },
            doc! { "$sort": { "_id": 1 } },
            doc! { "$project": { "m": { "$meta": "sortKey" } } },
            rank.clone(),
        ]);
        assert!(needs_sort_metadata(&piped));
        rewrite_sort_metadata(&mut piped, || None);
        assert_eq!(
            piped,
            stages(vec![
                // Read from the collection with no `$sort`: the empty key.
                doc! { "$group": { "_id": "$k", "m": { "$push": { "$literal": [] } } } },
                doc! { "$sort": { "_id": 1 } },
                doc! { "$project": { "m": "$$REMOVE" } },
                doc! { "$set": { NO_SORT_KEY: true } },
                rank,
            ])
        );
    }

    /// A `$fill` by a `method` keys its documents as the window it runs as;
    /// one of values only keeps the key it is handed (RM-632).
    #[test]
    fn a_fill_by_a_method_keys_as_its_window() {
        let fill = |spec: Document| fill_sort_key(&Bson::Document(spec));
        assert_eq!(
            fill(bson::doc! { "sortBy": { "n": 1 }, "output": { "a": { "value": 0 } } }),
            None
        );
        assert_eq!(
            fill(bson::doc! { "sortBy": { "n": 1 }, "output": { "a": { "method": "locf" } } }),
            window_sort_key(&Bson::Document(bson::doc! { "sortBy": { "n": 1 } }))
        );
        assert_eq!(
            fill(bson::doc! {
                "partitionByFields": ["p"],
                "sortBy": { "n": 1 },
                "output": { "a": { "method": "linear" } },
            }),
            window_sort_key(&Bson::Document(bson::doc! {
                "partitionBy": { "p": "$p" },
                "sortBy": { "n": 1 },
            }))
        );
    }

    /// A `$densify` keys each document it passes on by its field and marks
    /// the ones it makes as having none, for a rank to refuse (RM-631).
    #[test]
    fn a_densify_keys_by_its_field() {
        let rank = doc! { "$_internalSetWindowFields": {
        "sortBy": { "_id": 1 }, "output": { "r": { "$rank": {} } } } };
        let densify =
            doc! { "$densify": { "field": "n", "range": { "step": 1, "bounds": "full" } } };
        let key = format!("${SORT_KEY}");
        // Where the query layer runs its `$sort`; the documents have the empty
        // key behind any other (measured 8.2.11, 2026-12-29).
        let first = |sorted| match sorted {
            Some(by) => doc! { "$_secantusSortKey": { "into": SORT_KEY, "by": by } },
            None => doc! { "$set": { SORT_KEY: { "$literal": [] } } },
        };
        for sorted in [Some(doc! { "n": 1 }), None] {
            let mut piped = stages(vec![densify.clone(), rank.clone()]);
            assert!(needs_sort_metadata(&piped));
            rewrite_sort_metadata(&mut piped, || sorted.clone());
            assert_eq!(
                piped,
                stages(vec![
                    first(sorted),
                    densify.clone(),
                    doc! { "$set": { NO_SORT_KEY: { "$cond": [
                        { "$eq": [{ "$type": &key }, "missing"] }, true, "$$REMOVE",
                    ] } } },
                    rank.clone(),
                    doc! { "$unset": [SORT_KEY] },
                ])
            );
        }
    }

    /// The documents a `$unionWith` adds have no sort key when a rank
    /// reads them first, and the empty one when a `{$meta: "sortKey"}`
    /// does (RM-522).
    #[test]
    fn a_union_adds_documents_with_no_sort_key() {
        let rank = doc! { "$_internalSetWindowFields": {
        "sortBy": { "_id": 1 }, "output": { "r": { "$rank": {} } } } };
        let mut piped = stages(vec![
            doc! { "$unionWith": "c" },
            doc! { "$project": { "n": 1 } },
            rank.clone(),
        ]);
        rewrite_sort_metadata(&mut piped, || None);
        assert_eq!(
            piped,
            stages(vec![
                doc! { "$unionWith": { "coll": "c",
                "pipeline": [{ "$set": { NO_SORT_KEY: true } }] } },
                doc! { "$project": { "n": 1, NO_SORT_KEY: 1 } },
                rank.clone(),
            ])
        );

        let meta = doc! { "$addFields": { "m": { "$meta": "sortKey" } } };
        let mut read = stages(vec![doc! { "$unionWith": "c" }, meta, rank.clone()]);
        rewrite_sort_metadata(&mut read, || None);
        assert_eq!(
            read,
            stages(vec![
                doc! { "$unionWith": "c" },
                doc! { "$addFields": { "m": { "$literal": [] } } },
                rank,
            ])
        );
    }

    /// Only the `$sort` mongod's query layer runs sets the key: one the
    /// pipeline runs behind another stage sorts and leaves the key it was
    /// handed, the query layer's or none (mongod 8.2.11, RM-523).
    #[test]
    fn only_the_query_layers_sort_sets_the_key() {
        let meta = doc! { "$addFields": { "m": { "$meta": "sortKey" } } };
        let mut piped = stages(vec![
            doc! { "$sort": { "k": 1 } },
            doc! { "$addFields": { "q": 1 } },
            doc! { "$sort": { "n": 1 } },
            meta.clone(),
        ]);
        rewrite_sort_metadata(&mut piped, || Some(doc! { "k": 1 }));
        assert_eq!(
            piped,
            stages(vec![
                doc! { "$sort": { "k": 1 } },
                doc! { "$_secantusSortKey": { "into": SORT_KEY, "by": { "k": 1 } } },
                doc! { "$addFields": { "q": 1 } },
                doc! { "$sort": { "n": 1 } },
                doc! { "$addFields": { "m": sort_key_read() } },
                doc! { "$unset": [SORT_KEY] },
            ])
        );

        // The query layer took a later `$sort` (one an `$unwind` let ahead).
        let mut piped = stages(vec![
            doc! { "$sort": { "k": 1 } },
            doc! { "$unwind": "$a" },
            doc! { "$sort": { "n": 1 } },
            meta.clone(),
        ]);
        rewrite_sort_metadata(&mut piped, || Some(doc! { "n": 1 }));
        assert_eq!(
            piped[3],
            Bson::Document(doc! { "$_secantusSortKey": { "into": SORT_KEY, "by": { "n": 1 } } })
        );

        // No sort in the query layer: the documents keep the empty key.
        let mut piped = stages(vec![
            doc! { "$addFields": { "q": 1 } },
            doc! { "$sort": { "n": 1 } },
            meta,
        ]);
        rewrite_sort_metadata(&mut piped, || None);
        assert_eq!(
            piped,
            stages(vec![
                doc! { "$addFields": { "q": 1 } },
                doc! { "$sort": { "n": 1 } },
                doc! { "$addFields": { "m": { "$literal": [] } } },
            ])
        );
    }

    #[test]
    fn add_fields_with_no_sort_key_in_reach_gives_an_empty_array() {
        let mut stages = stages(vec![doc! { "$addFields": { "k": { "$meta": "sortKey" } } }]);
        rewrite_sort_metadata(&mut stages, || None);
        assert_eq!(
            stages,
            self::stages(vec![doc! { "$addFields": { "k": { "$literal": [] } } }])
        );
    }

    #[test]
    fn a_sort_key_read_only_behind_an_inhibit_is_never_asked_for() {
        let inhibit = doc! { "$_internalInhibitOptimization": {} };
        let meta = doc! { "$addFields": { "m": { "$meta": "sortKey" } } };
        let sort = doc! { "$sort": { "n": 1 } };
        let unrequested = |v: Vec<Document>| sort_key_unrequested(&stages(v));
        assert!(unrequested(vec![
            sort.clone(),
            inhibit.clone(),
            meta.clone()
        ]));
        assert!(unrequested(vec![
            inhibit.clone(),
            sort.clone(),
            meta.clone()
        ]));
        assert!(!unrequested(vec![
            sort.clone(),
            meta.clone(),
            inhibit.clone(),
            meta.clone()
        ]));
        assert!(!unrequested(vec![sort.clone(), meta.clone()]));
        // A `$lookup`'s reader asks for its own documents' key only.
        let lookup = doc! { "$lookup": { "from": "c", "pipeline": [meta.clone()], "as": "j" } };
        assert!(unrequested(vec![lookup, inhibit.clone(), meta.clone()]));
        // A `$geoNear` sets the key whatever is asked.
        let geo = doc! { "$geoNear": { "near": [0, 0], "distanceField": "d" } };
        assert!(!unrequested(vec![geo, inhibit.clone(), meta.clone()]));

        // The documents carry no key at all: the read is missing.
        let mut piped = stages(vec![sort.clone(), inhibit.clone(), meta]);
        rewrite_sort_metadata(&mut piped, || Some(doc! { "n": 1 }));
        assert!(!piped.iter().any(|s| mentions(s, "sortKey")));
        assert!(piped.contains(&Bson::Document(doc! { "$addFields": { "m": "$$REMOVE" } })));
    }
}
