//! An `aggregate` cursor that reads on as `getMore` asks (RM-080).
//!
//! mongod reads an aggregate's collection one of two ways (measured 8.2.11,
//! 2026-10-24). A pipeline its query planner takes whole, or whose stages it
//! pushes into SBE with the read, is a plan executor read batch by batch, as
//! a `find` is. Any other reads through its cursor stage, which buffers the
//! query's documents: 32 at first, twice as many at each refill, and no more
//! once a buffer holds 4 MB. The stages after it run on each buffered
//! document only as the cursor needs it, so an error in a later document is
//! the `getMore`'s. A `$unionWith` passes the collection's documents on,
//! then opens its own collection when the cursor reaches it and reads that
//! through a cursor stage of its own. A `$group` mongod answers from a
//! DISTINCT_SCAN (`$groupByDistinctScan`) reads the scan the same way, its
//! groups in the scan's order. A pipeline with a stage that blocks
//! (`$group`, an unindexed `$sort`) reads everything for its first batch,
//! and is not streamed here.

use secantus_core::vars::Vars;
use std::collections::{HashMap, VecDeque};

use bson::{doc, Bson, Document};

use crate::cursors::{StreamCursor, StreamedBatch};
use crate::explain::stream::Stream;
use crate::pipe::Pipe;
use crate::storage::Storage;
use crate::{CommandContext, CommandError, MAX_GETMORE_BATCH_BYTES};

/// The cursor stage's first buffer, in documents; each refill doubles it.
const FIRST_BUFFER: usize = 32;
/// The bytes a cursor-stage buffer stops at.
const BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// The stages that pass each document on as it arrives. A pipeline of
/// anything else is read whole.
const STREAMING_STAGES: &[&str] = &[
    "$match",
    "$project",
    "$unset",
    "$addFields",
    "$set",
    "$replaceRoot",
    "$replaceWith",
    "$unwind",
    "$redact",
    "$skip",
    "$limit",
    "$lookup",
    "$unionWith",
    secantus_core::aggregate::INHIBIT_OPTIMIZATION,
];

/// The stages after a cursor stage whose `getNext` calls -- each one tick
/// of mongod's `ExpressionContext` interrupt checker -- are counted here
/// (RM-360): each passes on one document per call, or (`$skip`) drops some,
/// or (`$unwind`) makes several of one, or (`$limit`) stops asking its
/// source once it has passed its count, or (`$match`, `$redact`) passes on
/// some and pulls the next for each it drops. These are the stages mongod's
/// `explain` leaves after its `$cursor` stage, which this one's matches. A
/// pipeline with any other prints no count: a `$lookup` or `$unionWith`
/// reads through pipelines of its own.
const COUNTED_STAGES: &[&str] = &[
    "$match",
    "$redact",
    "$project",
    "$unset",
    "$addFields",
    "$set",
    "$replaceRoot",
    "$replaceWith",
    "$unwind",
    "$skip",
    "$limit",
];

fn has_lookup(stages: &[Bson]) -> bool {
    stages.iter().any(|s| stage_name(s) == "$lookup")
}

/// What the documents of one run may join before the next takes fewer.
const JOINED_AT_ONCE: usize = 4 * 1024 * 1024;

/// The most bytes of documents a pipeline's `getNext` calls are counted over
/// where counting runs its stages again over copies of them.
const MOST_COUNTED: i64 = 8 << 20;

/// What a document in memory takes beside its bytes, at the least.
const PER_DOCUMENT: i64 = 256;

/// Whether a stage reads metadata this cursor rewrites into stages of its
/// own (`agg_meta`), which mongod's pipeline does not have.
fn metas_or_sort_keys(stages: &[Bson]) -> bool {
    stages
        .iter()
        .any(|s| mentions_meta(s) || crate::agg_meta::reads_sort_key(s))
}

/// The collection a `$unionWith` stage reads when it is read as mongod
/// reads it through a cursor stage of its own: a collection that exists, or
/// a view of one (its pipeline run ahead of the union's own), whose
/// sub-pipeline holds only stages of the classic engine whose calls are
/// counted here; not a collation or a time-series collection (RM-1101).
fn plain_union<'a>(storage: &dyn Storage, db: &str, stage: &'a Bson) -> Option<&'a str> {
    let (from, user): (&str, &[Bson]) = match stage.as_document()?.get("$unionWith")? {
        Bson::String(s) => (s.as_str(), &[]),
        Bson::Document(d) => (
            d.get_str("coll").ok()?,
            d.get_array("pipeline").map_or(&[], Vec::as_slice),
        ),
        _ => return None,
    };
    // What its sub-pipeline runs after its cursor stage: the stages of the
    // views `from` names, then its own, all of the classic engine's counted
    // ones.
    let (base, view) = resolve_from(storage, db, from)?;
    // One that is a search is read whole.
    let first = view.first().or(user.first());
    if first.is_some_and(|s| crate::text_pipeline::searches(std::slice::from_ref(s))) {
        return None;
    }
    let counted = |s: &Bson| COUNTED_STAGES.contains(&stage_name(s));
    (storage.collection_exists(db, &base).unwrap_or(false) && view.iter().chain(user).all(counted))
        .then_some(from)
}

/// A `$unionWith` whose sub-pipeline is counted in parts: a collection that
/// is not there, stages the slot-based engine runs ahead of a cursor stage,
/// or a stage that reads all of its input (`$group`, `$sort`, `$count`).
struct StagedUnion {
    /// The collection read, beneath any view.
    base: String,
    exists: bool,
    /// The views' stages and the union's own, as the optimizer leaves them.
    stages: Vec<Bson>,
    /// How many of them the slot-based engine runs, whose results the rest
    /// pull through the cursor stage.
    pushed: usize,
}

/// [`split_blocking`] of the stages behind the `pushed` ones, where a `$sort`
/// is never the query's.
fn split_staged(stages: &[Bson], pushed: usize) -> (&[Bson], &[Bson]) {
    let rest = &stages[pushed..];
    let sort = (pushed > 0)
        .then(|| rest.iter().position(|s| stage_name(s) == "$sort"))
        .flatten();
    let (front, tail) = split_blocking(rest);
    match sort.filter(|at| *at < front.len()) {
        Some(at) => rest.split_at(at),
        None => (front, tail),
    }
}

/// The parts of `stage` where it is a [`StagedUnion`] every stage of which
/// is counted here. Each part costs what it does at the head of a pipeline
/// (measured 8.2.11, 2027-01-01).
fn staged_union(
    storage: &dyn Storage,
    db: &str,
    stage: &Bson,
    collation: Option<&secantus_core::collation::Collation>,
) -> Option<StagedUnion> {
    let (from, user): (&str, &[Bson]) = match stage.as_document()?.get("$unionWith")? {
        Bson::String(s) => (s.as_str(), &[]),
        Bson::Document(d) => (
            d.get_str("coll").ok()?,
            d.get_array("pipeline").map_or(&[], Vec::as_slice),
        ),
        _ => return None,
    };
    // Refused where it is read whole; one too large to hold is pulled.
    if from.is_empty()
        || crate::pipe::outgrows(storage, db, from, crate::explain::stream::LARGE).unwrap_or(true)
    {
        return None;
    }
    let (base, mut pipeline) = resolve_from(storage, db, from)?;
    pipeline.extend(user.iter().cloned());
    // A search is read whole; the last is refused as the stage opens it.
    if metas_or_sort_keys(&pipeline)
        || crate::text_pipeline::searches(&pipeline)
        || crate::aggregate::pushed_meta_sort_projection_problem(&base, &pipeline).is_some()
    {
        return None;
    }
    let stages = crate::explain::hoist::hoist_runnable(&pipeline);
    let exists = storage.collection_exists(db, &base).ok()?;
    let pushed = if exists {
        crate::explain::sbe_pushdown(storage, db, &base, &stages, None, collation)
            .filter(|k| {
                stages[..*k].iter().any(|s| {
                    matches!(
                        stage_name(s),
                        "$group" | "$count" | "$sortByCount" | "$lookup"
                    )
                })
            })
            .unwrap_or(0)
    } else {
        0
    };
    let (front, tail) = split_staged(&stages, pushed);
    // A `$sort` with nothing but `$match`es ahead of it is the query's.
    let counted = |(i, s): (usize, &Bson)| {
        COUNTED_STAGES.contains(&stage_name(s))
            // Nothing reaches it, or the classic engine runs it for each.
            || (stage_name(s) == "$lookup"
                && (!exists || pipeline_lookup(true, storage, db, s).is_some()))
            || (stage_name(s) == "$unionWith"
                && (plain_union(storage, db, s).is_some()
                    || staged_union(storage, db, s, collation).is_some()))
            || (stage_name(s) == "$sort"
                && pushed == 0
                && front[..i].iter().all(|b| stage_name(b) == "$match"))
    };
    (front.iter().enumerate().all(counted) && counts_blocking(tail)).then_some(StagedUnion {
        base,
        exists,
        stages,
        pushed,
    })
}

/// A `$unionWith` that reads a time-series collection's buckets
/// ([`time_series_union`]).
struct BucketUnion {
    from: String,
    /// The views' stages and the union's own.
    stages: Vec<Bson>,
    /// How many at the end are copies of the stages behind the union.
    kept: usize,
    classic: bool,
    /// The slot-based plan is read through a cursor stage of its own.
    sbe_cursor: bool,
}

/// The collection beneath the views `from` names, and their stages in order.
fn under_views(storage: &dyn Storage, db: &str, from: &str) -> Option<(String, Vec<Bson>)> {
    let (mut base, mut stages) = (from.to_string(), Vec::new());
    for _ in 0..20 {
        let options = storage.get_collection_options(db, &base).ok()?;
        let Ok(on) = options.get_str("viewOn") else {
            return Some((base, stages));
        };
        if options.contains_key("collation") {
            return None;
        }
        let mut whole = options
            .get_array("viewPipeline")
            .cloned()
            .unwrap_or_default();
        whole.append(&mut stages);
        (base, stages) = (on.to_string(), whole);
    }
    None
}

/// A `$unionWith` of a time-series collection, or of a view over one,
/// whose pipeline holds only stages [`time_series`] counts: mongod resolves
/// it as a view over the buckets, so its sub-pipeline is the unpacking, then
/// the union's own stages (RM-1101).
fn time_series_union(
    storage: &dyn Storage,
    db: &str,
    command: &Document,
    stage: &Bson,
) -> Option<BucketUnion> {
    let (from, user): (&str, &[Bson]) = match stage.as_document()?.get("$unionWith")? {
        Bson::String(s) => (s.as_str(), &[]),
        Bson::Document(d) => (
            d.get_str("coll").ok()?,
            d.get_array("pipeline").map_or(&[], Vec::as_slice),
        ),
        _ => return None,
    };
    // A view of one is its stages ahead of the union's own (measured 8.2.11,
    // 2027-01-01).
    let (from, view) = under_views(storage, db, from)?;
    let written = user;
    let user: &[Bson] = &view.iter().chain(user).cloned().collect::<Vec<_>>();
    let options = storage.get_collection_options(db, &from).ok()?;
    if options.contains_key("collation") || !options.contains_key("timeseries") {
        return None;
    }
    let meta = crate::timeseries::Fields::of(&options).and_then(|f| f.meta);
    // The stages behind the union that the optimizer moved ahead of it are
    // copied to the end of its pipeline (`DocumentSourceUnionWith::
    // doOptimizeAt`, `duplicateAcrossUnion`): they stay where they were put,
    // while a `$match` the user wrote behind another stage of it is moved
    // ahead (measured 8.2.11, 2026-12-13). Where the copies are themselves
    // a `$match` behind another stage, the sub-pipeline's optimization
    // moves that ahead too, as it does the user's own (`[$unionWith, $addFields,
    // $match]` counts as `[$unionWith, $match, $addFields]` does, 8.2.11,
    // 2026-12-13): they are no longer kept apart.
    let kept = union_copies(command, stage)?.min(written.len());
    let read = |kept: usize, classic: bool, sbe_cursor: bool| BucketUnion {
        from: from.clone(),
        stages: user.to_vec(),
        kept,
        classic,
        sbe_cursor,
    };
    // Past a `$project` the optimizer's reordering is not modelled.
    let later_match = |stages: &[Bson]| {
        stages.iter().enumerate().any(|(i, s)| {
            stage_name(s) == "$match" && stages[..i].iter().any(|b| stage_name(b) != "$match")
        })
    };
    let kept = if later_match(user.get(user.len().checked_sub(kept)?..)?) {
        0
    } else {
        kept
    };
    // The sub-pipeline is not the view's: it comes from the exception
    // `preparePipelineForExecution` throws for a view, whose pipeline has no
    // `assumeNoMixedSchemaData`, so a comparison on a measurement keeps its
    // mixed-schema guard (`$expr` over the types of `control.min` and
    // `control.max`) in the buckets' predicate, and a pipeline with a
    // `$match` on one, then a `$project`, is no slot-based one (8.2.11,
    // 2026-12-13: the same count as the same pipeline over a collection that
    // may hold mixed data, and `$addFields` for the `$project`). A `$match`
    // that names no guarded predicate (a time-field bound, `$ne`, `$exists`)
    // pushes the unpacking into the slot-based engine, which a union's
    // sub-pipeline is not modelled in: those decline.
    let time = crate::timeseries::Fields::of(&options).map(|f| f.time);
    let has = |name: &str| user.iter().any(|s| stage_name(s) == name);
    let classic = has("$project") && has("$match");
    // A `$match` that names no guarded predicate leaves the buckets'
    // predicate with no `$expr`, so the unpacking is pushed into the
    // slot-based engine, `$project` and all, as at the top level; but a
    // sub-pipeline is a `Pipeline` over a `$cursor` stage always, where the
    // top level hands the executor itself to the cursor when the whole
    // pipeline is pushed down. Modelled for a `$match` and a `$project`
    // alone: the slot-based plan, read through a cursor stage of its own.
    let kinds = |stage: &Bson| -> (bool, bool) {
        let m = stage
            .as_document()
            .and_then(|d| d.get_document("$match").ok());
        match m {
            Some(m) => {
                let guarded = bucket_predicate(m, meta.as_deref(), time.as_deref()) == Some(true);
                (guarded, !guarded)
            }
            None => (false, true),
        }
    };
    // A `$match` is guarded when its buckets' predicate has the guard
    // anywhere in it ([`bucket_predicate`]): `{x: {$lt: 9, $ne: 3}}` is, as
    // an `$and` of one with and one without, and `{$or: [{x: {$lt: 9}},
    // {x: {$ne: 3}}]}` is not, there being no predicate for the branch that
    // names `$ne` (measured 8.2.11, 2026-12-14: 48 mixed shapes).
    let matches = || user.iter().filter(|s| stage_name(s) == "$match");
    let any_guarded = matches().any(|s| kinds(s).0);
    let any_unguarded = matches().any(|s| kinds(s).1);
    // Not shown: a `$match` behind a `$project` whose fields the project
    // keeps in part, outside the two-stage pipeline [`split_around_a_project`]
    // lays out: those decline.
    // A `$match` the optimizer splits around an inclusion `$project`: the
    // part on kept fields is the one ahead of it, whose buckets' predicate
    // decides the plan as a `$match` and a `$project` do, and the part behind
    // is a classic stage after the cursor stage the plan is read through
    // (`open_union`). Modelled where the part ahead has no guard.
    if kept == 0 {
        if let Some((prefix, _)) = split_around_a_project(user) {
            return Some(if kinds(&prefix[0]).1 {
                read(0, false, true)
            } else {
                read(0, true, false)
            });
        }
    }
    if split_behind_a_project(user) {
        return None;
    }
    if classic && any_unguarded {
        let only = user
            .iter()
            .all(|s| matches!(stage_name(s), "$match" | "$project"));
        return (only && kept == 0 && !any_guarded).then(|| read(kept, false, true));
    }
    let own = &user[..user.len() - kept];
    if !classic && later_match(own) && own.iter().any(|s| stage_name(s) == "$project") {
        return None;
    }
    user.iter()
        .all(|s| {
            TIME_SERIES_COUNTED.contains(&stage_name(s))
                && (stage_name(s) == "$match" || !names_field(s, meta.as_deref()))
        })
        .then(|| read(kept, classic, false))
}

/// The predicate a `$match` leaves on the buckets of a time-series
/// collection, as `createPredicatesOnBucketLevelField` builds it (r8.2.11),
/// reduced to whether it has one and whether it keeps the mixed-schema guard
/// (an `$expr` over the types of `control.min` and `control.max`) that a
/// collection that may hold mixed data adds: `None` when there is no
/// bucket-level predicate, `Some(true)` when there is one with the guard in
/// it, `Some(false)` when it has none.
///
/// A comparison (`$lt`, `$lte`, `$gt`, `$gte`, `$eq`, `$in`, an implicit
/// equality) of a number or a string on a field that is neither the time
/// field nor the meta field has a predicate, with the guard in it; one on the
/// time field has one with none; a predicate on the meta field goes to the
/// buckets whole, with none; anything else (`$ne`, `$nin`, `$exists`, a
/// comparison with another type) has none. An `$and` has the predicates of
/// those of its branches that have one, and the guard when any does; an
/// `$or` has one only when every branch has, and the guard when any does.
fn bucket_predicate(filter: &Document, meta: Option<&str>, time: Option<&str>) -> Option<bool> {
    let plain = |v: &Bson| {
        matches!(
            v,
            Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::String(_)
        )
    };
    let and = |parts: Vec<Option<bool>>| -> Option<bool> {
        let present: Vec<bool> = parts.into_iter().flatten().collect();
        (!present.is_empty()).then(|| present.contains(&true))
    };
    let branches = |v: &Bson| -> Option<Vec<Option<bool>>> {
        v.as_array()?
            .iter()
            .map(|b| Some(bucket_predicate(b.as_document()?, meta, time)))
            .collect()
    };
    let parts = filter
        .iter()
        .map(|(path, v)| match path.as_str() {
            "$and" => branches(v).and_then(and),
            "$or" => branches(v).and_then(|parts| {
                parts
                    .iter()
                    .all(Option::is_some)
                    .then(|| parts.contains(&Some(true)))
            }),
            p if p.starts_with('$') => None,
            p if Some(root(p)) == meta => Some(false),
            p => {
                let on_time = Some(root(p)) == time;
                let one = |op: &str, arg: &Bson| -> Option<bool> {
                    let ok = match op {
                        "$lt" | "$lte" | "$gt" | "$gte" | "$eq" => {
                            plain(arg) || (on_time && matches!(arg, Bson::DateTime(_)))
                        }
                        "$in" => arg.as_array().is_some_and(|a| a.iter().all(plain)),
                        _ => false,
                    };
                    (ok && !(on_time && matches!(arg, Bson::Array(_)))).then_some(!on_time)
                };
                match v {
                    Bson::Document(ops) if ops.keys().all(|k| k.starts_with('$')) => {
                        and(ops.iter().map(|(op, arg)| one(op, arg)).collect())
                    }
                    other => one("$eq", other),
                }
            }
        })
        .collect();
    and(parts)
}

/// `filter` without the `$exists` predicates a time-series collection that
/// may hold mixed-schema buckets pushes nothing down for: an `$and`'s
/// branches have none, an `$or` with one has none whole.
fn without_exists(filter: &Document) -> Document {
    fn has(v: &Bson) -> bool {
        match v {
            Bson::Document(d) => d.iter().any(|(k, v)| k == "$exists" || has(v)),
            Bson::Array(a) => a.iter().any(has),
            _ => false,
        }
    }
    let mut out = Document::new();
    for (path, v) in filter {
        match (path.as_str(), v) {
            ("$or", v) if has(v) => {}
            ("$and", Bson::Array(branches)) => {
                let kept: Vec<Bson> = branches
                    .iter()
                    .filter_map(|b| b.as_document())
                    .map(|b| Bson::Document(without_exists(b)))
                    .filter(|b| b.as_document().is_some_and(|d| !d.is_empty()))
                    .collect();
                if !kept.is_empty() {
                    out.insert("$and", kept);
                }
            }
            (p, Bson::Document(ops)) if !p.starts_with('$') && ops.contains_key("$exists") => {
                let rest: Document = ops
                    .iter()
                    .filter(|(k, _)| k.as_str() != "$exists")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if !rest.is_empty() {
                    out.insert(path.clone(), rest);
                }
            }
            _ => {
                out.insert(path.clone(), v.clone());
            }
        }
    }
    out
}

/// The top-level fields (a path's first part) a filter names, through its
/// `$and`, `$or` and `$nor`; `None` when it names a construct whose fields
/// are not read off its keys (`$expr`, `$where`, `$text`, ...).
fn match_roots(filter: &Document, roots: &mut Vec<String>) -> Option<()> {
    for (path, v) in filter {
        match path.as_str() {
            "$and" | "$or" | "$nor" => {
                for b in v.as_array()? {
                    match_roots(b.as_document()?, roots)?;
                }
            }
            p if p.starts_with('$') => return None,
            p => roots.push(root(p).to_string()),
        }
    }
    Some(())
}

/// A `$match` behind an inclusion `$project`, as the optimizer lays them out
/// (`DocumentSourceMatch::splitMatchByModifiedFields`, r8.2.11): the
/// `$project` modifies every path it does not keep (`kAllExcept`), and
/// `splitMatchExpressionBy` moves ahead of it each conjunct of the `$match`
/// that depends on kept paths alone (`isIndependentOf` of the rest), leaving
/// the others behind. A logical `$or` / `$nor` or a `$expr` is one conjunct
/// whole; an `$and` is its branches. Returns the stages up to and including
/// the `$project` (the `$match` moved ahead of it first) and the `$match`
/// left behind it, for a sub-pipeline of just the two stages that the split
/// breaks in two; `None` for any other.
fn split_around_a_project(user: &[Bson]) -> Option<(Vec<Bson>, Vec<Bson>)> {
    let [project, found] = user else { return None };
    let spec = project.as_document()?.get("$project")?;
    if stage_name(project) != "$project" || !includes_only(spec) {
        return None;
    }
    let spec = spec.as_document()?;
    if spec.keys().any(|k| k.contains('.')) {
        return None;
    }
    let mut kept: Vec<String> = spec
        .iter()
        .filter(|(_, v)| !matches!(v, Bson::Int32(0) | Bson::Int64(0) | Bson::Boolean(false)))
        .map(|(k, _)| k.clone())
        .collect();
    kept.push("_id".to_string());
    let filter = found.as_document()?.get_document("$match").ok()?;
    fn split(
        filter: &Document,
        kept: &[String],
        ahead: &mut Document,
        behind: &mut Document,
    ) -> Option<()> {
        for (path, v) in filter {
            if path == "$and" {
                for branch in v.as_array()? {
                    split(branch.as_document()?, kept, ahead, behind)?;
                }
                continue;
            }
            let mut roots = Vec::new();
            match_roots(&doc! { path.clone(): v.clone() }, &mut roots)?;
            let inside = roots.iter().all(|r| kept.contains(r));
            let side = if inside { &mut *ahead } else { &mut *behind };
            if side.insert(path.clone(), v.clone()).is_some() {
                return None;
            }
        }
        Some(())
    }
    let (mut ahead, mut behind) = (Document::new(), Document::new());
    split(filter, &kept, &mut ahead, &mut behind)?;
    if ahead.is_empty() || behind.is_empty() {
        return None;
    }
    Some((
        vec![Bson::Document(doc! { "$match": ahead }), project.clone()],
        vec![Bson::Document(doc! { "$match": behind })],
    ))
}

/// A `$match` behind an inclusion `$project` that names fields the project
/// keeps and fields it drops: the optimizer splits it
/// (`DocumentSourceMatch::splitSourceBy`), which is not modelled.
fn split_behind_a_project(user: &[Bson]) -> bool {
    let mut kept: Option<Vec<String>> = None;
    for stage in user {
        match stage_name(stage) {
            "$project" => {
                let spec = stage
                    .as_document()
                    .and_then(|d| d.get_document("$project").ok());
                kept = spec.map(|spec| {
                    let mut fields: Vec<String> = spec
                        .iter()
                        .filter(|(_, v)| {
                            !matches!(v, Bson::Int32(0) | Bson::Int64(0) | Bson::Boolean(false))
                        })
                        .map(|(k, _)| root(k).to_string())
                        .collect();
                    fields.push("_id".to_string());
                    fields
                });
            }
            "$match" => {
                let Some(kept) = &kept else { continue };
                let mut roots = Vec::new();
                let known = stage
                    .as_document()
                    .and_then(|d| d.get_document("$match").ok())
                    .is_some_and(|m| match_roots(m, &mut roots).is_some());
                let inside = roots.iter().filter(|r| kept.contains(r)).count();
                if known && inside != 0 && inside != roots.len() {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// How many stages at the end of the pipeline of `stage`, a `$unionWith` of
/// the pipeline the optimizer left, are copies it was given of the stages
/// behind it: the pipeline as the command wrote it (`command`'s) is a prefix
/// of it. `None` where no union of the command's is.
fn union_copies(command: &Document, stage: &Bson) -> Option<usize> {
    let pipeline_of = |stage: &Bson| -> Option<(String, Vec<Bson>)> {
        match stage.as_document()?.get("$unionWith")? {
            Bson::String(s) => Some((s.clone(), Vec::new())),
            Bson::Document(d) => Some((
                d.get_str("coll").ok()?.to_string(),
                d.get_array("pipeline").cloned().unwrap_or_default(),
            )),
            _ => None,
        }
    };
    let (coll, optimized) = pipeline_of(stage)?;
    command
        .get_array("pipeline")
        .ok()?
        .iter()
        .filter_map(pipeline_of)
        .filter(|(c, written)| *c == coll && optimized.starts_with(written))
        .map(|(_, written)| optimized.len() - written.len())
        .min()
}

/// The stages [`time_series`] counts the interrupt checks of, behind the
/// unpacking.
const TIME_SERIES_COUNTED: &[&str] = &[
    "$replaceRoot",
    "$replaceWith",
    "$addFields",
    "$set",
    "$unset",
    "$project",
    "$skip",
    "$limit",
    "$match",
    "$unwind",
];

/// A `$unionWith` with no collection, whose pipeline begins with a
/// `$documents` of a literal array and holds, after it, only stages of the
/// classic engine whose calls are counted here: the stages mongod desugars
/// `$documents` into (`DocumentSourceDocuments::createFromBson`: a `$queue`
/// of one empty document, a `$project` of the array, an `$unwind` of it and
/// a `$replaceRoot` of its elements) and those after it, as the optimizer
/// leaves them, whose calls tick
/// the sub-pipeline's own checker (RM-1101; r8.2.11).
fn documents_union(stage: &Bson) -> Option<Vec<Bson>> {
    let spec = stage.as_document()?.get_document("$unionWith").ok()?;
    if spec.len() != 1 {
        return None;
    }
    let user = spec.get_array("pipeline").ok()?;
    let first = user.first()?.as_document()?;
    let Some(Bson::Array(_)) = first.get("$documents").filter(|_| first.len() == 1) else {
        return None;
    };
    let field = "_tempDocumentsField";
    let mut stages = vec![
        Bson::Document(doc! { "$project": { field: first.get("$documents")?.clone() } }),
        Bson::Document(doc! { "$unwind": format!("${field}") }),
        Bson::Document(doc! { "$replaceRoot": { "newRoot": format!("${field}") } }),
    ];
    stages.extend(user[1..].iter().cloned());
    // The optimizer moves a `$match` or a `$skip` behind them ahead of the
    // `$replaceRoot`, as it does in `explain`'s listing.
    let stages = crate::explain::hoist::hoist_runnable(&stages);
    // The stages ahead of a blocking one are those whose calls are counted
    // here, and the blocking one and the stages after it are ones
    // [`blocking_ticks`] counts.
    let (front, tail) = split_blocking(&stages);
    (front
        .iter()
        .all(|s| COUNTED_STAGES.contains(&stage_name(s)))
        && counts_blocking(tail))
    .then_some(stages)
}

/// A `$lookup` that runs a sub-pipeline for each document it is given, in the
/// classic engine: a `pipeline` over a plain collection that exists (no
/// `localField` / `foreignField`), correlated through its `let` from its
/// first stage, or not at all (RM-1101). Its `from` and whether its
/// sub-pipeline is built once, for every document.
struct PipelineLookup<'a> {
    /// The collection its query reads: the base of a view.
    from: String,
    once: bool,
    /// The `localField` and `foreignField` of a lookup written without a
    /// `pipeline`: the classic engine runs it as the sub-pipeline of one
    /// `$match` built from each document's value
    /// (`DocumentSourceLookUp::makeMatchStageFromInput`), a correlated one.
    /// Written beside a `pipeline`, the `$match` goes ahead of the pipeline's
    /// stages and no cache serves any of them.
    joins: Option<(&'a str, &'a str)>,
    /// The pipelines of the views `from` names, which mongod puts ahead of
    /// the lookup's own stages (`_resolvedPipeline`).
    view: Vec<Bson>,
    /// `from` is a time-series collection: its view is the unpacking of the
    /// buckets, read through a cursor stage and one stage of its own that
    /// unpacks and filters (RM-1101).
    time_series: bool,
    /// The sequential document cache sits behind this many of the
    /// optimized stages, the ones no `let` variable reaches: the first
    /// document runs them and the cache keeps what they pass on, the rest
    /// read it and run the stages behind it
    /// (`DocumentSourceSequentialDocumentCache::doOptimizeAt`, RM-1101), of
    /// that many stages in all.
    prefix: Option<(usize, usize)>,
    /// A `$limit` stands behind the first correlated stage, among stages
    /// that map, match or skip: the cache is frozen only when its source
    /// runs dry, which a `$limit` that has its count before then never makes
    /// it do, so whether it freezes depends on how many documents the stages
    /// ahead of it pass on (see `run_sub_pipeline`).
    suffix_limited: bool,
}

/// The collection a `$lookup`'s `from` reads and the stages of the views
/// between: `None` for a collection that is not there, a time-series one
/// or one under a collation.
fn resolve_from(storage: &dyn Storage, db: &str, from: &str) -> Option<(String, Vec<Bson>)> {
    let mut base = from.to_string();
    let mut view: Vec<Bson> = Vec::new();
    for _ in 0..20 {
        let options = storage.get_collection_options(db, &base).ok()?;
        if options.contains_key("collation") || options.contains_key("timeseries") {
            return None;
        }
        let Ok(on) = options.get_str("viewOn") else {
            break;
        };
        let mut whole: Vec<Bson> = options
            .get_array("viewPipeline")
            .map(|p| p.to_vec())
            .unwrap_or_default();
        whole.append(&mut view);
        view = whole;
        base = on.to_string();
    }
    // A view of a collection that is not there is run as any other: its
    // pipeline has no cursor stage to read (RM-1101).
    Some((base, view))
}

impl PipelineLookup<'_> {
    /// What the plan cache keeps the entry of its query under: the query's
    /// shape, its constants out, so two sub-pipelines that differ in one
    /// share an entry. `doc`: the document it joins to.
    fn plan_key(&self, spec: &Document, doc: &Document) -> String {
        let query_of = |joins: Option<Bson>| {
            let stages: Vec<Bson> = (self.view.iter().cloned())
                .chain(joins)
                .chain(spec.get_array("pipeline").into_iter().flatten().cloned())
                .collect();
            crate::explain::pipeline_canonical(
                &self.from,
                &crate::explain::hoist::hoist_runnable(&stages),
            )
        };
        let queried = query_of(None);
        let shape = crate::explain::plan_cache::forced_shape(&queried)
            .unwrap_or_else(|| queried.filter.to_string());
        // A join with nothing else to its filter has the shape a pipeline of
        // that one `$match` has, and shares its entry (measured 8.2.11,
        // 2027-01-01).
        let (joins, shape) = match self.joins {
            Some((local, foreign)) if queried.filter.is_empty() => {
                let joined = crate::aggregate::lookup_filter(doc, local, foreign);
                let bound = query_of(Some(Bson::Document(doc! { "$match": joined })));
                let shape = crate::explain::plan_cache::forced_shape(&bound);
                (None, shape.unwrap_or_else(|| queried.filter.to_string()))
            }
            joins => (joins, shape),
        };
        format!(
            "{}|{}|{}|{}|{}|{}|{}",
            // The join's own query: `$in` for an array, `$eq` for a value.
            // Not beside the rest of the filter, where a value equal to one
            // of its constants would fold into it and read as another shape.
            joins.map_or(String::new(), |(local, foreign)| {
                let joined = crate::aggregate::lookup_filter(doc, local, foreign);
                format!(
                    "joins:{foreign}:{:x}",
                    crate::explain::plan_cache::joined_shape(&joined, None, None).unwrap_or(0)
                )
            }),
            shape,
            queried.sort.map_or(String::new(), |s| s.to_string()),
            queried.projection.map_or(String::new(), |p| p.to_string()),
            queried.skip,
            queried.limit,
            spec.get_document("let").map_or(String::new(), |l| l
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(","))
        )
    }
}

/// What the plan cache keeps the query under that the `$lookup` in `stage`
/// makes for `doc`, and whether it has an active entry for it.
pub(crate) fn lookup_entry(
    storage: &dyn Storage,
    db: &str,
    stage: &Bson,
    doc: &Document,
) -> (String, bool) {
    use crate::explain::plan_cache::{forced_run, Forced};
    let spec = stage
        .as_document()
        .and_then(|d| d.get_document("$lookup").ok());
    let Some((sub, spec)) = pipeline_lookup(true, storage, db, stage).zip(spec) else {
        return Default::default();
    };
    let key = sub.plan_key(spec, doc);
    let entry = forced_run(storage, db, &sub.from, &key);
    (key, matches!(entry, Forced::Cached(_)))
}

/// How many queries each `$lookup` of a pipeline, by its `from` and `as`, has
/// run.
pub(crate) type JoinsRun = HashMap<(String, String), usize>;

fn join_of(spec: &Document) -> (String, String) {
    let text = |key: &str| spec.get_str(key).unwrap_or_default().to_string();
    (text("from"), text("as"))
}

/// What the queries of a pipeline's `$lookup`s count: the indexes they read,
/// and what they find in the plan cache. Stages that made too much to hold
/// run again over the same documents, whose queries mongod runs once.
#[derive(Default)]
pub(crate) struct JoinNotes {
    /// Those run, the ones counted before among them.
    ran: JoinsRun,
    /// Those that are to run again, and whose indexes are counted.
    read: JoinsRun,
    /// Those that are to run again, and whose finds are counted.
    found: JoinsRun,
    /// Something else counts the finds: [`AggStream::run_sub_pipeline`].
    modelled: bool,
}

/// What a query about to run is to count.
#[derive(Clone, Copy, Default)]
pub(crate) struct Counts {
    pub reads: bool,
    pub finds: bool,
}

impl JoinNotes {
    fn next(&mut self, spec: &Document) -> Counts {
        let join = join_of(spec);
        let new = |counted: &mut JoinsRun| match counted.get_mut(&join) {
            Some(left) if *left > 0 => {
                *left -= 1;
                false
            }
            _ => true,
        };
        let reads = new(&mut self.read);
        let finds = new(&mut self.found) && !self.modelled;
        *self.ran.entry(join).or_default() += 1;
        Counts { reads, finds }
    }
}

thread_local! {
    /// The running pipeline's.
    static NOTES: std::cell::RefCell<Option<JoinNotes>> = const { std::cell::RefCell::new(None) };
}

/// Hands the notes back when dropped.
pub(crate) struct NotesJoins<'a>(&'a mut JoinNotes, Option<JoinNotes>);

impl Drop for NotesJoins<'_> {
    fn drop(&mut self) {
        *self.0 = NOTES.with(|n| n.replace(self.1.take())).unwrap_or_default();
    }
}

/// While the guard lives, each `$lookup` counts its queries as they run.
pub(crate) fn note_joins(notes: &mut JoinNotes) -> NotesJoins<'_> {
    let taken = std::mem::take(notes);
    let outer = NOTES.with(|n| n.replace(Some(taken)));
    NotesJoins(notes, outer)
}

pub(crate) fn joins_are_noted() -> bool {
    NOTES.with(|n| n.borrow().is_some())
}

/// The `$lookup` of `spec` is about to run its next query.
pub(crate) fn next_join(spec: &Document) -> Counts {
    NOTES
        .with(|n| n.borrow_mut().as_mut().map(|n| n.next(spec)))
        .unwrap_or_default()
}

/// The queries run so far, for [`joins_run_again`].
pub(crate) fn joins_run() -> JoinsRun {
    NOTES.with(|n| {
        n.borrow()
            .as_ref()
            .map(|n| n.ran.clone())
            .unwrap_or_default()
    })
}

/// The queries run since `before` are run again.
pub(crate) fn joins_run_again(before: &JoinsRun) {
    NOTES.with(|n| {
        if let Some(notes) = n.borrow_mut().as_mut() {
            for (join, ran) in &notes.ran {
                let since = ran - before.get(join).copied().unwrap_or(0);
                for counted in [&mut notes.read, &mut notes.found] {
                    *counted.entry(join.clone()).or_default() += since;
                }
            }
        }
    });
}

/// What [`note_join`] found for one query.
#[derive(Default)]
pub(crate) struct Noted(
    Option<(
        String,
        String,
        Option<crate::explain::plan_cache::ForcedEntry>,
    )>,
);

impl Noted {
    /// The query failed with `e`. One whose sort was refused on trial
    /// leaves no entry (measured 8.2.11, 2026-12-29).
    pub(crate) fn refused(
        self,
        storage: &dyn Storage,
        db: &str,
        trial: bool,
        e: CommandError,
    ) -> CommandError {
        if let (true, 292, Some((from, key, entry))) = (trial, e.code, self.0) {
            crate::explain::plan_cache::forced_restore(storage, (db, &from), &key, entry);
        }
        e
    }
}

/// The query the `$lookup` of `spec` makes for `doc`, its sub-pipeline being
/// `stages` with the values of `doc` in them: counts what it finds in the
/// plan cache, and leaves there what its trial leaves.
pub(crate) fn note_join(
    storage: &dyn Storage,
    db: &str,
    spec: &Document,
    doc: &Document,
    stages: &[Bson],
    vars: &Vars,
    collation: Option<&secantus_core::collation::Collation>,
) -> Noted {
    use crate::explain::{order, plan_cache};
    let stage = Bson::Document(doc! { "$lookup": spec.clone() });
    let Some(sub) = pipeline_lookup(true, storage, db, &stage) else {
        return Noted::default();
    };
    if sub.time_series {
        return Noted::default();
    }
    let mut pipeline = sub.view.clone();
    pipeline.extend(stages.iter().cloned());
    let pipeline = optimized_stages(&pipeline);
    let (front, _) = split_blocking(&pipeline);
    let key = sub.plan_key(spec, doc);
    let forced = plan_cache::forced_run(storage, db, &sub.from, &key);
    let ask = Ask {
        db,
        coll: &sub.from,
        ns: &crate::aggregate::command_namespace(db),
        pipeline: front,
        hint: None,
        vars,
        batch_size: 0,
        command: &Document::new(),
        collation,
        direct: false,
        kept: 0,
        reads: None,
        in_union: false,
    };
    let entry = plan_cache::forced_entry(storage, (db, &sub.from), &key);
    order::take_joined();
    // What refuses the read is the join's own to report.
    let built = order::uncounted_but_cached(|| build(storage, &ask, true));
    let query = crate::explain::pipeline_canonical(&sub.from, &pipeline);
    plan_cache::note_forced(storage, db, &sub.from, &query, forced);
    if let Ok(Some((mut inner, _))) = built {
        if let Some((plan, need, true)) = inner.plan.take() {
            order::settle_forced(
                storage, db, &sub.from, &key, vars, collation, &plan, need, forced,
            );
        }
    }
    Noted(Some((sub.from, key, entry)))
}

fn pipeline_lookup<'a>(
    simple: bool,
    storage: &dyn Storage,
    db: &str,
    stage: &'a Bson,
) -> Option<PipelineLookup<'a>> {
    let spec = stage.as_document()?.get_document("$lookup").ok()?;
    let from = spec.get_str("from").ok()?;
    let user: &[Bson] = spec.get_array("pipeline").map_or(&[], |p| p.as_slice());
    let mut joins = None;
    if let Ok(local) = spec.get_str("localField") {
        // Only behind an `_id` point query, whose express executor leaves
        // the lookup to the classic engine; elsewhere the slot-based engine
        // runs it and the find layer's model counts it.
        if !simple {
            return None;
        }
        // A lookup on `localField` / `foreignField`, which the slot-based
        // engine did not take (the stage is still among the classic ones):
        // its sub-pipeline is correlated through every document (measured
        // 8.2.11, 2026-12-11), and so is one beside a `pipeline`
        // (2026-12-12).
        let foreign = spec.get_str("foreignField").ok()?;
        if spec.get_array("pipeline").is_ok() {
            if spec.len() > 6 || spec.keys().any(|k| !LOOKUP_KEYS.contains(&k.as_str())) {
                return None;
            }
        } else if spec.len() != 4 || spec.get_str("as").is_err() {
            return None;
        }
        joins = Some((local, foreign));
    } else if spec.get_array("pipeline").is_err() || spec.contains_key("foreignField") {
        return None;
    }
    if let Some(sub) = time_series_lookup(storage, db, from, spec, joins) {
        return Some(sub);
    }
    let (base, view) = resolve_from(storage, db, from)?;
    // The stages its own pipeline runs: the view's, the `$match` of the join
    // and the lookup's, which are ones whose calls are counted, or a `$sort`
    // the query layer takes with the `$match` before it (RM-1101).
    let mut pipeline: Vec<Bson> = view.clone();
    // One that is a search is read whole.
    if crate::text_pipeline::searches(if view.is_empty() { user } else { &view }) {
        return None;
    }
    if joins.is_some() {
        pipeline.push(Bson::Document(bson::doc! { "$match": {} }));
    }
    pipeline.extend(user.iter().cloned());
    // A blocking stage of the classic engine and the stages after it,
    // whose own calls are ticks too (RM-1101).
    let (front, tail) = split_blocking(&pipeline);
    let runs = |s: &Bson| {
        COUNTED_STAGES.contains(&stage_name(s))
            || stage_name(s) == "$sort"
            || (stage_name(s) == "$lookup" && pipeline_lookup(true, storage, db, s).is_some())
            || (stage_name(s) == "$unionWith" && plain_union(storage, db, s).is_some())
    };
    // A stage after a `$unionWith` is one mongod moves ahead of it, with a
    // copy at the end of the union's own pipeline (`duplicateAcrossUnion`,
    // as `hoist` does): the union that stays is the last stage, or ahead of
    // stages that do not move.
    let moved = crate::explain::hoist::hoist_runnable(&pipeline);
    if moved
        .iter()
        .take(moved.len().saturating_sub(1))
        .any(|s| stage_name(s) == "$unionWith")
    {
        return None;
    }
    if !front.iter().all(runs) || !counts_blocking(tail) {
        return None;
    }
    let let_spec = spec.get_document("let").ok();
    let uses = |s: &Bson| crate::aggregate::uses_variable(s, let_spec);
    let once = joins.is_none() && !pipeline.iter().any(uses);
    // A cache over a prefix of the stages that does not reach the first
    // correlated one is not modelled. The optimizer has moved each `$match`
    // ahead of a `$sort` and joined the `$match`es in a row into one, so
    // the first stage is that one (measured 8.2.11, 2026-12-11: `[{$match:
    // {y: 1}}, {$match: {$expr: ...$$v}}]` counts as the one `$match`, no
    // cache serving its first).
    let optimized = optimized_stages(&pipeline);
    // A `$replaceRoot` / `$replaceWith` of `$$ROOT` that is not the first
    // stage is one the optimizer drops after the cache was placed behind it,
    // which `optimized_stages` restores only at the front.
    if user.first().is_some_and(is_identity_replace)
        && !pipeline.first().is_some_and(is_identity_replace)
    {
        return None;
    }
    let matches_in_a_row = optimized
        .iter()
        .take_while(|s| stage_name(s) == "$match")
        .count();
    let first_correlated = if matches_in_a_row > 0 {
        optimized[..matches_in_a_row].iter().any(uses)
    } else {
        optimized.first().is_some_and(uses)
    };
    // The cache stands behind the stages that come before the first one a
    // `let` variable reaches; modelled for stages that pass documents one
    // for one or drop some, with nothing blocking.
    let mut prefix = None;
    let mut suffix_limited = false;
    if joins.is_none() && !once && !first_correlated {
        let at = optimized.iter().position(uses)?;
        // A `$sort` behind only `$match`es is the query layer's, read by
        // the cursor stage (`split_blocking`); one behind a classic stage
        // and a `$group` block, and are run behind the cache when they come
        // after the first correlated stage.
        let (ahead, blocks) = split_blocking(&optimized);
        let plain = |s: &Bson| {
            (COUNTED_STAGES.contains(&stage_name(s)) && stage_name(s) != "$redact")
                || stage_name(s) == "$sort"
        };
        // A `$sort` ahead of the first correlated stage, with stages that
        // pass one document for each between them, is run by the first
        // document and its output kept: the same documents, in its order.
        let blocks_ahead = at.saturating_sub(ahead.len());
        let sorted_ahead = blocks_ahead == 0
            || (stage_name(&blocks[0]) == "$sort"
                && blocks[1..blocks_ahead].iter().all(maps_one_to_one));
        if !ahead.iter().all(plain)
            || !counts_blocking(blocks)
            || !sorted_ahead
            || (ahead.len() == at && !blocks.is_empty())
        {
            return None;
        }
        // A `$limit` behind the first correlated stage: the sequential
        // document cache is frozen at the end of its source
        // (`DocumentSourceSequentialDocumentCache::doGetNext` sees EOF), and
        // a `$limit` that has its count answers EOF without asking its source
        // again, so the cache never freezes and every document runs the whole
        // sub-pipeline again (measured 8.2.11, 2026-12-13: 101 over 30 local
        // documents where a serving cache counts 13). Whether it has its
        // count before the end of the source depends on how many documents
        // the stages ahead of the cache pass on, which `run_sub_pipeline`
        // finds by pulling them as the chain behind the cache does.
        if optimized[at..].iter().any(|s| stage_name(s) == "$limit") {
            let chain = |s: &Bson| {
                maps_one_to_one(s) || matches!(stage_name(s), "$match" | "$skip" | "$limit")
            };
            if !view.is_empty()
                || blocks_ahead != 0
                || !optimized[at..].iter().all(chain)
                || !optimized[at..]
                    .iter()
                    .filter(|s| matches!(stage_name(s), "$skip" | "$limit"))
                    .all(|s| stage_count(s).is_some())
            {
                return None;
            }
            suffix_limited = true;
        }
        prefix = Some((at, optimized.len()));
    }
    Some(PipelineLookup {
        from: base,
        once,
        joins,
        view,
        time_series: false,
        prefix,
        suffix_limited,
    })
}

/// A `$lookup` on `localField` / `foreignField` over a time-series
/// collection, which mongod runs as over a view: the sub-pipeline is
/// `$_internalUnpackBucket` (the join's `$match` is its event filter) over
/// the buckets, whose query carries the bucket-level predicates the filter
/// gives. `None` for what is not modelled: a `pipeline` beside the join, a
/// collation, a join on the meta or the time field (the default index
/// answers those: its plan is another's), and a collection with an index of
/// its own.
fn time_series_lookup<'a>(
    storage: &dyn Storage,
    db: &str,
    from: &str,
    spec: &Document,
    joins: Option<(&'a str, &'a str)>,
) -> Option<PipelineLookup<'a>> {
    let options = storage.get_collection_options(db, from).ok()?;
    if !options.contains_key("timeseries") {
        return None;
    }
    let (_, foreign) = joins?;
    if options.contains_key("collation") || spec.contains_key("pipeline") {
        return None;
    }
    let fields = crate::timeseries::Fields::of(&options)?;
    let on = |path: &str, field: &str| root(path) == root(field);
    if on(foreign, &fields.time) || fields.meta.as_deref().is_some_and(|m| on(foreign, m)) {
        return None;
    }
    let default = fields.default_index().map(|(name, _)| name);
    let own = storage.list_indexes(db, from).ok()?.iter().any(|i| {
        i.get_str("name")
            .is_ok_and(|n| n != "_id_" && Some(n) != default.as_deref())
    });
    if own {
        return None;
    }
    Some(PipelineLookup {
        from: from.to_string(),
        once: false,
        joins,
        view: Vec::new(),
        time_series: true,
        prefix: None,
        suffix_limited: false,
    })
}

/// The fields a `$lookup` on `localField` may carry beside its `pipeline`.
const LOOKUP_KEYS: &[&str] = &[
    "from",
    "localField",
    "foreignField",
    "as",
    "let",
    "pipeline",
];

/// The stages of a `$lookup`'s sub-pipeline behind its sequential document
/// cache, pulled as mongod's pull chain pulls them: each `getNext` of a stage
/// ticks the checker once and asks its source for what it needs, a `$skip`
/// for its count of documents on its first call and a `$limit` that has its
/// count for none. Whether the cache is asked for the end of the stages
/// ahead of it, which freezes it, follows from how many documents they pass
/// on (`DocumentSourceSequentialDocumentCache::doGetNext`, RM-1101).
struct CacheChain {
    links: Vec<Link>,
    /// The `getNext` calls made on the cache and the stages behind it.
    ticks: u64,
    /// The cache was asked for a document and its source had none: it froze.
    end_seen: bool,
}

enum Link {
    /// A stage that passes one document for each it takes.
    Map,
    Match,
    Skip {
        n: u64,
        done: u64,
    },
    Limit {
        n: u64,
        passed: u64,
    },
}

type PullDoc<'a> = dyn FnMut(&mut Vec<Vec<u8>>) -> Result<Option<Document>, CommandError> + 'a;
type Apply<'a> = dyn FnMut(&Bson, Document) -> Result<Option<Document>, CommandError> + 'a;

impl CacheChain {
    /// The chain of `stages` behind the cache; `None` for a stage it does
    /// not model.
    fn of(stages: &[Bson]) -> Option<Self> {
        let links = stages
            .iter()
            .map(|s| match stage_name(s) {
                "$match" => Some(Link::Match),
                "$skip" => stage_count(s).map(|n| Link::Skip {
                    n: n as u64,
                    done: 0,
                }),
                "$limit" => stage_count(s).map(|n| Link::Limit {
                    n: n as u64,
                    passed: 0,
                }),
                _ if maps_one_to_one(s) => Some(Link::Map),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        Some(CacheChain {
            links,
            ticks: 0,
            end_seen: false,
        })
    }

    /// Ask the last stage for documents until it answers the end.
    fn run(
        &mut self,
        stages: &[Bson],
        read: &mut Vec<Vec<u8>>,
        pull: &mut PullDoc<'_>,
        apply: &mut Apply<'_>,
    ) -> Result<(), CommandError> {
        let top = self.links.len();
        while self.next(top, stages, read, pull, apply)?.is_some() {}
        Ok(())
    }

    /// One `getNext` of the stage at `at`: 0 is the cache, `at` the stage
    /// `at - 1` of `stages` behind it.
    fn next(
        &mut self,
        at: usize,
        stages: &[Bson],
        read: &mut Vec<Vec<u8>>,
        pull: &mut PullDoc<'_>,
        apply: &mut Apply<'_>,
    ) -> Result<Option<Document>, CommandError> {
        self.ticks += 1;
        if at == 0 {
            let got = pull(read)?;
            if got.is_none() {
                self.end_seen = true;
            }
            return Ok(got);
        }
        let i = at - 1;
        match self.links[i] {
            Link::Map => match self.next(i, stages, read, pull, apply)? {
                Some(d) => apply(&stages[i], d),
                None => Ok(None),
            },
            Link::Match => loop {
                match self.next(i, stages, read, pull, apply)? {
                    Some(d) => {
                        if let Some(m) = apply(&stages[i], d)? {
                            return Ok(Some(m));
                        }
                    }
                    None => return Ok(None),
                }
            },
            Link::Skip { n, done } => {
                let mut done = done;
                while done < n {
                    let got = self.next(i, stages, read, pull, apply)?;
                    if got.is_none() {
                        self.links[i] = Link::Skip { n, done };
                        return Ok(None);
                    }
                    done += 1;
                }
                self.links[i] = Link::Skip { n, done };
                self.next(i, stages, read, pull, apply)
            }
            Link::Limit { n, passed } => {
                if passed >= n {
                    return Ok(None);
                }
                let got = self.next(i, stages, read, pull, apply)?;
                if got.is_some() {
                    self.links[i] = Link::Limit {
                        n,
                        passed: passed + 1,
                    };
                }
                Ok(got)
            }
        }
    }
}

/// A `$replaceRoot` / `$replaceWith` of the whole document.
fn is_identity_replace(stage: &Bson) -> bool {
    stage.as_document().is_some_and(|d| {
        d.get("$replaceWith").is_some_and(is_root_path)
            || d.get_document("$replaceRoot")
                .is_ok_and(|r| r.get("newRoot").is_some_and(is_root_path))
    })
}

/// The stages of a sub-pipeline as mongod's optimizer leaves them where the
/// sequential document cache is placed: a `$replaceRoot` / `$replaceWith` of
/// `$$ROOT` that opens the pipeline is dropped only after the cache was
/// placed behind it, so the cache's prefix still holds the stage (measured
/// 8.2.11, 2026-12-14: `[{$replaceWith: "$$ROOT"}, {$addFields: {z:
/// "$$v"}}]` over 30 local documents counts 28, as any one stage ahead of
/// the cache does).
fn optimized_stages(pipeline: &[Bson]) -> Vec<Bson> {
    let mut out = crate::explain::hoist::hoist_runnable(pipeline);
    if let Some(first) = pipeline.first().filter(|s| is_identity_replace(s)) {
        if out.len() < pipeline.len() && out.first() != Some(first) {
            out.insert(0, first.clone());
        }
    }
    out
}

/// Whether `v` is the whole document, `$$ROOT` or `$$CURRENT`.
fn is_root_path(v: &Bson) -> bool {
    matches!(v, Bson::String(s) if s == "$$ROOT" || s == "$$CURRENT")
}

/// The stages of a sub-pipeline that map one document to one.
fn maps_one_to_one(stage: &Bson) -> bool {
    matches!(
        stage_name(stage),
        "$project" | "$unset" | "$addFields" | "$set" | "$replaceRoot" | "$replaceWith"
    )
}

/// `stages`, which open with stages that map each document to one and leave
/// its `time` alone, then sort by it: the same with the sort first. mongod
/// keeps its bounded sort behind such stages, and documents of equal times
/// come out in that sort's order (measured 8.2.12, 2026-12-30). `None` where
/// they do not open so, and where the sort keeps only its first few: a stage
/// that can fail must still see every document.
fn maps_behind_time_sort(stages: &[Bson], time: &str) -> Option<Vec<Bson>> {
    let names_time = |path: &str| root(path) == time;
    let maps = stages
        .iter()
        .take_while(|s| {
            let Some((name, spec)) = s.as_document().and_then(|d| d.iter().next()) else {
                return false;
            };
            match (name.as_str(), spec) {
                ("$set" | "$addFields", Bson::Document(set)) => !set.keys().any(|k| names_time(k)),
                ("$unset", Bson::String(path)) => !names_time(path),
                ("$unset", Bson::Array(paths)) => {
                    !paths.iter().any(|p| p.as_str().is_none_or(names_time))
                }
                ("$project", Bson::Document(p)) if secantus_core::sbe::is_exclusion(p) => {
                    !p.keys().any(|k| names_time(k))
                }
                ("$project", Bson::Document(p)) => {
                    matches!(
                        p.get(time),
                        Some(Bson::Int32(1) | Bson::Int64(1) | Bson::Boolean(true))
                    ) || p.get(time) == Some(&Bson::Double(1.0))
                }
                _ => false,
            }
        })
        .count();
    let (maps, rest) = stages.split_at(maps);
    let (sort, rest) = rest.split_first()?;
    time_sort_direction(sort, time)?;
    if maps.is_empty() || rest.first().is_some_and(|s| stage_name(s) == "$limit") {
        return None;
    }
    Some(
        std::iter::once(sort)
            .chain(maps)
            .chain(rest)
            .cloned()
            .collect(),
    )
}

/// A sub-pipeline split where the classic engine blocks: the stages before
/// the first `$group`, `$count` or `$sort` that follows a stage of the
/// classic engine (the query layer takes a `$sort` that follows only
/// `$match`es), and the stages from it, which pull every document their
/// source has on their first `getNext` and then pass on theirs (RM-1101).
fn split_blocking(pipeline: &[Bson]) -> (&[Bson], &[Bson]) {
    let at = pipeline.iter().enumerate().position(|(i, s)| {
        matches!(stage_name(s), "$group" | "$count")
            || (stage_name(s) == "$sort" && pipeline[..i].iter().any(|b| stage_name(b) != "$match"))
    });
    match at {
        Some(at) => pipeline.split_at(at),
        None => (pipeline, &[]),
    }
}

/// Whether the stages from a blocking one are ones whose calls
/// [`blocking_ticks`] counts: one document for each, a `$match` or an
/// `$unwind`, a `$limit` or a `$skip`, and further blocking stages.
fn counts_blocking(tail: &[Bson]) -> bool {
    tail.iter().all(|s| {
        maps_one_to_one(s)
            || matches!(
                stage_name(s),
                "$group" | "$count" | "$sort" | "$limit" | "$skip" | "$match" | "$unwind"
            )
    })
}

/// A stage from a blocking one, as the pull model sees it: the documents it
/// was given, the ones it passed on, and for a stage that passes on a
/// number that differs by document (`$match`, `$unwind`) how many each one
/// it was given made.
struct Traced<'a> {
    stage: &'a Bson,
    out: usize,
    weight: usize,
    per_doc: Option<Vec<usize>>,
}

/// The number a `$limit` or `$skip` stage counts.
fn stage_count(stage: &Bson) -> Option<usize> {
    stage
        .as_document()
        .and_then(|d| d.iter().next())
        .and_then(|(_, n)| match n {
            Bson::Int32(n) => usize::try_from(*n).ok(),
            Bson::Int64(n) => usize::try_from(*n).ok(),
            Bson::Double(n) => Some(*n as usize),
            _ => None,
        })
}

/// The calls a stage that passes on a number of documents for each it is
/// given makes to its source before it has passed on `asked` of them: the
/// documents it takes in until the one that makes the last of those, or
/// all of them and the end when it is asked past its last.
fn source_calls(per_doc: &[usize], asked: usize) -> usize {
    let out: usize = per_doc.iter().sum();
    if asked > out {
        return per_doc.len() + 1;
    }
    let mut passed = 0;
    for (taken, n) in per_doc.iter().enumerate() {
        passed += n;
        if passed >= asked {
            return taken + 1;
        }
    }
    per_doc.len() + 1
}

/// One stage of the tail, in a pull of the cursor.
enum Pulled {
    /// A blocking stage that has read its source: it hands on its
    /// documents, a call of the checker for each, `weight` for a `$count`
    /// (a `$group` and the `$project` after it).
    Blocking {
        weight: u64,
        out: usize,
        given: usize,
    },
    /// A stage that passes on `per_doc[i]` documents for the `i`th it takes
    /// in.
    Streaming {
        per_doc: Vec<usize>,
        taken: usize,
        buffered: usize,
    },
    Skip {
        count: usize,
        skipped: bool,
    },
    Limit {
        count: usize,
        given: usize,
    },
}

/// A `getNext` of the stage at `at`: a call of the checker (`DocumentSource::
/// getNext` checks for interrupt), and a call to the stage ahead of it for
/// each document it takes in. Whether it passed one on.
fn pull_stage(stages: &mut [Pulled], at: usize, ticks: &mut u64) -> bool {
    match &mut stages[at] {
        Pulled::Blocking { weight, out, given } => {
            *ticks += *weight;
            if *given < *out {
                *given += 1;
                true
            } else {
                false
            }
        }
        Pulled::Streaming { buffered, .. } if *buffered > 0 => {
            *ticks += 1;
            *buffered -= 1;
            true
        }
        Pulled::Streaming { .. } => {
            *ticks += 1;
            loop {
                if !pull_stage(stages, at - 1, ticks) {
                    return false;
                }
                let Pulled::Streaming {
                    per_doc,
                    taken,
                    buffered,
                } = &mut stages[at]
                else {
                    return false;
                };
                let n = per_doc.get(*taken).copied().unwrap_or(1);
                *taken += 1;
                if n > 0 {
                    *buffered = n - 1;
                    return true;
                }
            }
        }
        Pulled::Skip { count, skipped } => {
            *ticks += 1;
            if !*skipped {
                *skipped = true;
                for _ in 0..*count {
                    if !pull_stage(stages, at - 1, ticks) {
                        return false;
                    }
                }
            }
            pull_stage(stages, at - 1, ticks)
        }
        Pulled::Limit { count, given } => {
            *ticks += 1;
            if *given >= *count {
                return false;
            }
            if pull_stage(stages, at - 1, ticks) {
                if let Pulled::Limit { given, .. } = &mut stages[at] {
                    *given += 1;
                }
                true
            } else {
                false
            }
        }
    }
}

/// The checker's ticks in each pull of the cursor (the one for each result
/// and the one that finds the end) of the stages from the last blocking one,
/// by `getNext` as the stages make them.
fn pull_ticks(traced: &[Traced], last: usize) -> Vec<u64> {
    let mut stages: Vec<Pulled> = traced[last..]
        .iter()
        .enumerate()
        .map(|(i, t)| match stage_name(t.stage) {
            _ if i == 0 => Pulled::Blocking {
                weight: t.weight as u64,
                out: t.out,
                given: 0,
            },
            "$skip" => Pulled::Skip {
                count: stage_count(t.stage).unwrap_or(0),
                skipped: false,
            },
            "$limit" => Pulled::Limit {
                count: stage_count(t.stage).unwrap_or(usize::MAX),
                given: 0,
            },
            _ => Pulled::Streaming {
                per_doc: t.per_doc.clone().unwrap_or_default(),
                taken: 0,
                buffered: 0,
            },
        })
        .collect();
    let top = stages.len() - 1;
    let mut pulls = Vec::new();
    loop {
        let mut ticks = 0;
        let more = pull_stage(&mut stages, top, &mut ticks);
        pulls.push(ticks);
        if !more {
            return pulls;
        }
    }
}

/// The `getNext` calls of the stages from a blocking one, each a tick of the
/// sub-pipeline's checker, and the documents they pass on, and the calls
/// the stages from the last blocking one make in each pull of the cursor.
/// The last stage is asked until its end; a stage before a blocking one is
/// drained (every document and the end); one before a one-to-one stage is
/// asked as often as it is; one before a `$limit` as often as the limit
/// asks, and the limit asks its source no more once it has its count; one
/// before a `$match` or an `$unwind` as often as it takes documents in to
/// pass on the ones asked for. A `$sort` takes in a `$limit` after it, which
/// is then no stage of its own.
#[allow(clippy::too_many_arguments)]
fn blocking_ticks(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    vars: &Vars,
    command: &Document,
    collation: Option<&secantus_core::collation::Collation>,
    docs: Vec<Document>,
    tail: &[Bson],
) -> Result<(u64, u64, Vec<u64>), CommandError> {
    // The optimizer moves a `$limit` or a `$skip` ahead of the stages that
    // pass on one document for each.
    let mut moved = tail.to_vec();
    let mut i = 1;
    let count = |s: &Bson| stage_count(s).map(|n| n as i64);
    while i < moved.len() {
        // A `$skip` and the `$limit` after it become a `$limit` of both
        // counts, and the `$skip`.
        if stage_name(&moved[i]) == "$limit" && stage_name(&moved[i - 1]) == "$skip" {
            if let (Some(skip), Some(limit)) = (count(&moved[i - 1]), count(&moved[i])) {
                moved[i - 1] = Bson::Document(doc! { "$limit": skip.saturating_add(limit) });
                moved[i] = Bson::Document(doc! { "$skip": skip });
                i = (i - 1).max(1);
                continue;
            }
        }
        if matches!(stage_name(&moved[i]), "$limit" | "$skip") && maps_one_to_one(&moved[i - 1]) {
            moved.swap(i - 1, i);
            i = (i - 1).max(1);
        } else {
            i += 1;
        }
    }
    let tail = moved.as_slice();
    // Each stage, with the documents it passes on.
    let mut traced: Vec<Traced> = Vec::new();
    let mut docs = docs;
    let mut at = 0;
    let run = |docs: Vec<Document>, stages: &[Bson]| {
        crate::aggregate::run_segmented(
            docs,
            stages,
            db,
            Some(coll),
            vars,
            storage,
            collation,
            command,
            None,
        )
    };
    while at < tail.len() {
        let stage = &tail[at];
        let mut weight = 1;
        let mut per_doc = None;
        if matches!(stage_name(stage), "$match" | "$unwind") {
            // Each document on its own, for the number it makes.
            let mut made = Vec::new();
            let mut counts = Vec::with_capacity(docs.len());
            for d in docs {
                let one = run(vec![d], std::slice::from_ref(stage))?;
                counts.push(one.len());
                made.extend(one);
            }
            docs = made;
            per_doc = Some(counts);
        } else {
            let mut stages = vec![stage.clone()];
            if stage_name(stage) == "$sort" {
                // A `$limit` right behind it is the sort's own.
                if let Some(limit) = tail.get(at + 1).filter(|l| stage_name(l) == "$limit") {
                    stages.push(limit.clone());
                    at += 1;
                }
            }
            if stage_name(stage) == "$count" {
                weight = 2;
            }
            docs = run(docs, &stages)?;
        }
        traced.push(Traced {
            stage,
            out: docs.len(),
            weight,
            per_doc,
        });
        at += 1;
    }
    let mut total = 0u64;
    let mut asked = 0usize;
    let mut results = 0u64;
    for (j, this) in traced.iter().enumerate().rev() {
        let out = this.out;
        if j + 1 == traced.len() {
            results = out as u64;
            asked = out + 1;
        } else {
            let next = &traced[j + 1];
            asked = match stage_name(next.stage) {
                "$group" | "$count" | "$sort" => out + 1,
                "$limit" => {
                    let limit = stage_count(next.stage).unwrap_or(usize::MAX);
                    next.out.min(limit) + usize::from(out < limit)
                }
                "$skip" => {
                    let skip = stage_count(next.stage).unwrap_or(0);
                    if asked > next.out {
                        out + 1
                    } else {
                        skip.saturating_add(asked)
                    }
                }
                "$match" | "$unwind" => {
                    source_calls(next.per_doc.as_deref().unwrap_or_default(), asked)
                }
                _ => asked,
            };
        }
        total += (asked * this.weight) as u64;
    }
    let last = traced
        .iter()
        .rposition(|t| matches!(stage_name(t.stage), "$group" | "$count" | "$sort"))
        .unwrap_or(0);
    Ok((total, results, pull_ticks(&traced, last)))
}

/// Whether the `$lookup` at `at` takes the `$unwind` after it in: one of its
/// `as` path (the stage the `$unwind` names is the only thing that decides).
fn absorbs_unwind(stages: &[Bson], at: usize) -> bool {
    let Some(spec) = stages
        .get(at)
        .and_then(Bson::as_document)
        .and_then(|d| d.get_document("$lookup").ok())
    else {
        return false;
    };
    let Ok(as_field) = spec.get_str("as") else {
        return false;
    };
    let path = stages
        .get(at + 1)
        .and_then(Bson::as_document)
        .and_then(|d| d.get("$unwind"))
        .and_then(|u| match u {
            Bson::String(p) => Some(p.as_str()),
            Bson::Document(d) => d.get_str("path").ok(),
            _ => None,
        });
    path == Some(format!("${as_field}").as_str())
}

/// What an `aggregate` over a collection asks to read.
pub(crate) struct Ask<'a> {
    pub db: &'a str,
    pub coll: &'a str,
    pub ns: &'a str,
    pub pipeline: &'a [Bson],
    pub hint: Option<&'a Bson>,
    pub vars: &'a Vars,
    pub batch_size: i64,
    pub command: &'a Document,
    /// The command's collation (a view's own, through a view).
    pub collation: Option<&'a secantus_core::collation::Collation>,
    /// The cursor names the collection it reads, not a view over it.
    pub direct: bool,
    /// How many stages at the end of `pipeline` the optimizer did not
    /// touch: the copies a `$unionWith` was given of the stages behind it
    /// (`duplicateAcrossUnion`), added after its sub-pipeline was optimized.
    pub kept: usize,
    /// The read is a `$unionWith`'s sub-pipeline over a time-series
    /// collection. The view's definition reaches it through the exception
    /// `preparePipelineForExecution` throws, whose pipeline has no
    /// `assumeNoMixedSchemaData`, so the buckets' predicate keeps the
    /// mixed-schema guard (`$expr` of the types of `control.min` and
    /// `control.max`) and mongod runs the pipeline classic: never in SBE
    /// (r8.2.11, `$unionWith`'s debug lines; the same pipeline over a
    /// collection that may hold mixed data counts the same at the top level).
    pub in_union: bool,
    /// The fields the stages behind these read, where the read is planned for
    /// them too.
    pub(crate) reads: Option<&'a Document>,
}

/// An opened cursor: the reply, and the first batch that goes in it.
pub(crate) struct Opened {
    pub reply: Document,
    pub batch: Vec<Vec<u8>>,
    /// What reading the first batch examined, for the command's line.
    pub stats: crate::ExecStats,
}

/// Open `ask`'s cursor, when its pipeline streams. `None`: read it whole.
pub(crate) fn open(ctx: &CommandContext, ask: &Ask) -> Result<Option<Opened>, CommandError> {
    let storage = ctx
        .storage
        .clone()
        .ok_or_else(|| CommandError::new(1, "InternalError", "no storage configured"))?;
    let storage = storage.as_ref();
    let Some((mut cursor, indexes)) = build(storage, ask, false)? else {
        return Ok(None);
    };
    // The plan the read ran: the trial's winner where there was one, which
    // the catalog alone cannot say (RM-598); otherwise the catalog's plan.
    if cursor.summary.is_none() {
        cursor.summary = crate::explain::summary::plan_summary(ask.command, ctx);
    }
    let summary = cursor.summary.clone();
    cursor.budgets = crate::aggregate::budgets_of(ctx);
    // Under `notablescan` the read itself was checked when the command
    // planned it; the stages that read other collections are checked as
    // each batch runs them, as the aggregate's own run checks them.
    cursor.notablescan = crate::notablescan::enabled(ctx).then(|| ask.ns.to_string());
    // `batchSize: 0` asks for the cursor and reads nothing: its checks are
    // its planner's, as a `find` of no batch makes them (RM-360, measured
    // 8.2.11 2026-11-18).
    let batch = if ask.batch_size == 0 {
        if cursor.counted || cursor.joined.is_some() {
            secantus_core::deadline::pipeline_counted();
        }
        // An `_id` point query's express executor is built by its first
        // `getNext`: the planning check this open made is the `getMore`'s.
        if summary
            .as_deref()
            .is_some_and(|s| s.starts_with("EXPRESS_IXSCAN"))
        {
            secantus_core::deadline::count_checks(-1);
            cursor.express_check_owed = true;
        }
        StreamedBatch {
            docs: Vec::new(),
            exhausted: false,
            keys_examined: 0,
            docs_examined: 0,
        }
    } else {
        cursor.next_batch(
            storage,
            ask.batch_size.max(0) as usize,
            MAX_GETMORE_BATCH_BYTES,
        )?
    };
    let cursor_id = if batch.exhausted {
        0
    } else {
        // A cursor whose read is not over ends when an index its plan reads
        // is dropped (mongod 8.2.11: 175 on the `getMore`).
        let reading = cursor.reading_collection();
        let cursors = ctx.cursors()?;
        let id = cursors
            .register_stream(ask.ns, Box::new(cursor))
            .map_err(|e| {
                CommandError::new(1, "InternalError", format!("cursor registry: {e:?}"))
            })?;
        if !ask.direct {
            cursors.set_reads(id, &format!("{}.{}", ask.db, ask.coll));
        }
        if reading && !indexes.is_empty() {
            cursors.set_plan_indexes(id, indexes);
        }
        id
    };
    let reply = doc! {
        "cursor": {
            "id": Bson::Int64(cursor_id),
            "ns": ask.ns,
        },
        "ok": 1.0,
    };
    Ok(Some(Opened {
        reply,
        batch: batch.docs,
        stats: crate::ExecStats {
            keys_examined: batch.keys_examined,
            docs_examined: batch.docs_examined,
            cursor_id,
            exhausted: batch.exhausted,
            plan_summary: summary,
            ..Default::default()
        },
    }))
}

/// What the stages of `ask` examine, run as a cursor runs them, and what the
/// unions among them that a stage behind would close did. `None` where they
/// do not stream.
pub(crate) fn examined_by(
    storage: &dyn Storage,
    ask: &Ask,
) -> Option<((i64, i64), crate::union_reads::Ahead)> {
    let quiet = crate::topstats::uncounted();
    let own = secantus_core::deadline::own_checks_only();
    let (made, _) = crate::foreign_reads::apart(|| {
        secantus_core::memlimit::captured(|| {
            secantus_core::deadline::without_counting(|| {
                crate::lock_manager::untaken(|| {
                    crate::explain::order::uncounted(|| {
                        let (mut cursor, _) = build(storage, ask, false).ok()??;
                        // A batch that is full ends the buffer it reads from
                        // early: no more of them than holding it all asks.
                        const HELD: usize = 4 * crate::explain::stream::LARGE;
                        let mut examined = (0, 0);
                        loop {
                            let read = cursor.next_batch(storage, 0, HELD).ok()?;
                            examined.0 += read.keys_examined;
                            examined.1 += read.docs_examined;
                            if read.exhausted {
                                break;
                            }
                        }
                        Some((
                            examined,
                            crate::union_reads::Ahead {
                                open: cursor.unions_read,
                                last: cursor.union_ended,
                            },
                        ))
                    })
                })
            })
        })
        .0
    });
    drop(own);
    drop(quiet);
    made
}

/// `ask`'s cursor, unread, and the indexes its plan reads, when its
/// pipeline streams. `buffered`: read through a cursor stage whatever the
/// planner takes (a `$unionWith`'s collection).
fn build(
    storage: &dyn Storage,
    ask: &Ask,
    buffered: bool,
) -> Result<Option<(AggStream, Vec<String>)>, CommandError> {
    // A `$match` on the unwound field of a `$lookup` that absorbed its
    // `$unwind` is a stage of the `$lookup`'s own (RM-1101).
    let Some(absorbed) = absorb_lookup_matches(storage, ask) else {
        return build_read(storage, ask, buffered);
    };
    let ask = Ask {
        pipeline: &absorbed,
        db: ask.db,
        coll: ask.coll,
        ns: ask.ns,
        hint: ask.hint,
        vars: ask.vars,
        batch_size: ask.batch_size,
        command: ask.command,
        collation: ask.collation,
        direct: ask.direct,
        kept: 0,
        reads: None,
        in_union: false,
    };
    build_read(storage, &ask, buffered)
}

/// The pipeline with each `$match` on the field a `$lookup` unwinds that
/// follows the `$unwind` the `$lookup` absorbed taken into the `$lookup`,
/// as `DocumentSourceLookUp::doOptimizeAt` does (r8.2.11): the predicates
/// with the `as` prefix taken off (`_additionalFilter`) are a `$match` at
/// the end of the sub-pipeline, joined with the one `localField` and
/// `foreignField` make, so the stage no longer runs in the slot-based
/// engine (`$LUM` is `notCompatible`) and the `$match` is no stage of the
/// pipeline. `None` when there is none.
fn absorb_lookup_matches(storage: &dyn Storage, ask: &Ask) -> Option<Vec<Bson>> {
    if ask.collation.is_some() || !ask.pipeline.iter().any(|s| stage_name(s) == "$match") {
        return None;
    }
    // `$match`es in a row are one stage by the time the `$lookup` is asked
    // to absorb one (`DocumentSourceMatch::doOptimizeAt` joins them).
    let mut joined: Vec<Bson> = Vec::with_capacity(ask.pipeline.len());
    for stage in ask.pipeline {
        let this = match_of(stage);
        let before = joined.last().and_then(match_of);
        match (before, this) {
            (Some(before), Some(this)) => {
                let mut all = match before.get_array("$and") {
                    Ok(parts) if before.len() == 1 => parts.clone(),
                    _ => vec![Bson::Document(before.clone())],
                };
                all.push(Bson::Document(this.clone()));
                joined.pop();
                joined.push(Bson::Document(doc! { "$match": { "$and": all } }));
            }
            _ => joined.push(stage.clone()),
        }
    }
    let stages = crate::explain::hoist::hoist_runnable(&joined);
    let mut out: Vec<Bson> = Vec::with_capacity(stages.len());
    let mut changed = false;
    let mut at = 0;
    while at < stages.len() {
        out.push(stages[at].clone());
        at += 1;
        let Some(lookup) = out.last().and_then(lookup_to_absorb_into) else {
            continue;
        };
        let (from, as_field) = lookup;
        // An `$unwind` of the `as` that keeps no empty arrays and no
        // indexes, then the `$match`es on it.
        let Some(unwind) = stages.get(at) else {
            continue;
        };
        let plain_unwind = match unwind.as_document().filter(|d| d.len() == 1) {
            Some(d) => match d.get("$unwind") {
                Some(Bson::String(p)) => p.strip_prefix('$') == Some(as_field.as_str()),
                Some(Bson::Document(u)) => {
                    u.get_str("path")
                        .is_ok_and(|p| p.strip_prefix('$') == Some(as_field.as_str()))
                        && !u.contains_key("includeArrayIndex")
                        && !matches!(u.get("preserveNullAndEmptyArrays"), Some(b) if crate::util::truthy(b))
                        && u.keys()
                            .all(|k| ["path", "preserveNullAndEmptyArrays"].contains(&k.as_str()))
                }
                _ => false,
            },
            None => false,
        };
        if !plain_unwind {
            continue;
        }
        let from_options = storage.get_collection_options(ask.db, &from).ok()?;
        if from_options.contains_key("collation") {
            continue;
        }
        let mut filters: Vec<Bson> = Vec::new();
        let mut taken = 1;
        while let Some(m) = stages.get(at + taken).and_then(|s| {
            s.as_document()
                .filter(|d| d.len() == 1)
                .and_then(|d| d.get_document("$match").ok())
        }) {
            let Some(descended) = descend_filter(m, &as_field) else {
                break;
            };
            filters.push(Bson::Document(descended));
            taken += 1;
        }
        if filters.is_empty() {
            continue;
        }
        let filter = if filters.len() == 1 {
            filters.remove(0)
        } else {
            Bson::Document(doc! { "$and": filters })
        };
        let Some(Bson::Document(stage)) = out.last_mut() else {
            continue;
        };
        let Ok(spec) = stage.get_document_mut("$lookup") else {
            continue;
        };
        let mut pipeline = spec.get_array("pipeline").cloned().unwrap_or_default();
        pipeline.push(Bson::Document(doc! { "$match": filter }));
        spec.insert("pipeline", Bson::Array(pipeline));
        // The `$unwind` stays: the `$lookup` absorbs it as before.
        out.push(stages[at].clone());
        at += taken;
        changed = true;
    }
    changed.then_some(out)
}

/// The filter of a stage that is a `$match` and nothing else.
fn match_of(stage: &Bson) -> Option<&Document> {
    stage
        .as_document()
        .filter(|d| d.len() == 1)?
        .get_document("$match")
        .ok()
}

/// The `from` and `as` of a `$lookup` stage a `$match` can be taken into.
fn lookup_to_absorb_into(stage: &Bson) -> Option<(String, String)> {
    let spec = stage
        .as_document()
        .filter(|d| d.len() == 1)?
        .get_document("$lookup")
        .ok()?;
    Some((
        spec.get_str("from").ok()?.to_string(),
        spec.get_str("as").ok()?.to_string(),
    ))
}

/// A filter with the `prefix.` of each path taken off, when every
/// predicate is on a path under it and none is one the rewrite is not
/// defined for (`DocumentSourceMatch::descendMatchOnPath`); `None` else.
fn descend_filter(filter: &Document, prefix: &str) -> Option<Document> {
    let mut out = Document::new();
    for (key, value) in filter {
        match key.as_str() {
            "$and" | "$or" | "$nor" => {
                let parts = value
                    .as_array()?
                    .iter()
                    .map(|p| descend_filter(p.as_document()?, prefix).map(Bson::Document))
                    .collect::<Option<Vec<_>>>()?;
                out.insert(key.clone(), Bson::Array(parts));
            }
            k if k.starts_with('$') => return None,
            k => {
                let rest = k.strip_prefix(prefix)?.strip_prefix('.')?;
                if rest.is_empty() || mentions_key(value, "$elemMatch") {
                    return None;
                }
                out.insert(rest.to_string(), value.clone());
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

fn mentions_key(value: &Bson, key: &str) -> bool {
    match value {
        Bson::Document(d) => d.iter().any(|(k, v)| k == key || mentions_key(v, key)),
        Bson::Array(a) => a.iter().any(|v| mentions_key(v, key)),
        _ => false,
    }
}

/// A pipeline of `$lookup`s (and what the plan takes with them) that mongod's
/// slot-based engine runs whole, with a `$group` on top of them as its last
/// stage: the plan reads every row, and the `$group` has no interrupt checks
/// of its own, so the checks are the joins' (RM-1101; measured 8.2.11,
/// 2026-12-12: the count of the `$lookup` alone).
fn group_over_lookups(
    storage: &dyn Storage,
    ask: &Ask,
) -> Result<Option<(AggStream, Vec<String>)>, CommandError> {
    let Some((last, head)) = ask.pipeline.split_last() else {
        return Ok(None);
    };
    if stage_name(last) != "$group"
        || !head.iter().any(|s| stage_name(s) == "$lookup")
        || head.iter().any(|s| stage_name(s) == "$group")
    {
        return Ok(None);
    }
    let hoisted = crate::explain::hoist::hoist_runnable(ask.pipeline);
    let pushed =
        crate::explain::sbe_pushdown(storage, ask.db, ask.coll, &hoisted, ask.hint, ask.collation);
    if pushed != Some(hoisted.len()) || hoisted.last().map(stage_name) != Some("$group") {
        return Ok(None);
    }
    let reads = crate::explain::pipeline_canonical(ask.coll, ask.pipeline).projection;
    let inner = Ask {
        pipeline: head,
        db: ask.db,
        coll: ask.coll,
        ns: ask.ns,
        hint: ask.hint,
        vars: ask.vars,
        batch_size: ask.batch_size,
        command: ask.command,
        collation: ask.collation,
        direct: ask.direct,
        kept: 0,
        reads: reads.as_ref(),
        in_union: false,
    };
    let Some((mut cursor, indexes)) = build_read(storage, &inner, false)? else {
        return Ok(None);
    };
    if !cursor.sbe || !cursor.unions.is_empty() || cursor.joined.as_ref().is_none_or(|j| j.streamed)
    {
        return Ok(None);
    }
    if let Some(joined) = cursor.joined.as_mut() {
        joined.grouped = true;
    }
    cursor.group_on_top(last.clone());
    Ok(Some((cursor, indexes)))
}

/// A pipeline whose stages up to a blocking `$sort`, `$group` or `$count`
/// pull sub-pipelines (a `$lookup`) and whose blocking stage and those after
/// it are ones [`blocking_ticks`] counts: the cursor of the stages ahead of
/// it, which the blocking stage drains, with the rest run over what it read.
fn blocking_behind_lookups(
    storage: &dyn Storage,
    ask: &Ask,
) -> Result<Option<(AggStream, Vec<String>)>, CommandError> {
    let (front, tail) = split_blocking(ask.pipeline);
    if tail.is_empty()
        || !counts_blocking(tail)
        || !front.iter().any(|s| stage_name(s) == "$lookup")
        || !front.iter().all(streams)
    {
        return Ok(None);
    }
    // mongod moves a `$sort` ahead of an `$unwind` it reads nothing of, which
    // shows in the order of what compares equal; only an `$unwind` a
    // `$lookup` absorbed stays ahead of it, so the stages are run here only
    // when no other one does.
    if (0..front.len())
        .any(|i| stage_name(&front[i]) == "$unwind" && !(i > 0 && absorbs_unwind(front, i - 1)))
    {
        return Ok(None);
    }
    let reads = crate::explain::pipeline_canonical(ask.coll, ask.pipeline).projection;
    let head = Ask {
        pipeline: front,
        db: ask.db,
        coll: ask.coll,
        ns: ask.ns,
        hint: ask.hint,
        vars: ask.vars,
        batch_size: ask.batch_size,
        command: ask.command,
        collation: ask.collation,
        direct: ask.direct,
        kept: 0,
        reads: reads.as_ref(),
        in_union: false,
    };
    let Some((mut cursor, indexes)) = build_read(storage, &head, false)? else {
        return Ok(None);
    };
    // A `$lookup` the slot-based engine runs, with classic stages after it
    // that pull its rows through the cursor stage, is read as the blocking
    // stage pulls it: all of them.
    let slot_based_rows = cursor.sbe && cursor.joined.as_ref().is_some_and(|j| j.streamed);
    if !cursor.counted
        || (cursor.joined.is_some() && !slot_based_rows)
        || (cursor.sbe && !slot_based_rows)
        || !cursor.unions.is_empty()
    {
        return Ok(None);
    }
    cursor.block_on(tail);
    Ok(Some((cursor, indexes)))
}

fn build_read(
    storage: &dyn Storage,
    ask: &Ask,
    buffered: bool,
) -> Result<Option<(AggStream, Vec<String>)>, CommandError> {
    if !buffered {
        if let Some(read) = crate::explain::order::counted_if_kept(storage, || {
            blocking_behind_lookups(storage, ask)
        })? {
            return Ok(Some(read));
        }
    }
    if !buffered {
        if let Some(read) =
            crate::explain::order::counted_if_kept(storage, || group_over_lookups(storage, ask))?
        {
            return Ok(Some(read));
        }
    }
    if crate::ts_buckets::bucketed(storage, ask.db, ask.coll).is_some() {
        return Ok(None);
    }
    if storage
        .get_collection_options(ask.db, ask.coll)
        .is_ok_and(|o| o.contains_key("timeseries"))
    {
        return if buffered {
            Ok(None)
        } else {
            time_series(storage, ask)
        };
    }
    let read_error = |e| crate::util::read_error_on_namespace(e, "aggregate", ask.ns);
    if let Some(spec) = ask
        .pipeline
        .first()
        .and_then(Bson::as_document)
        .and_then(|d| d.get("$geoNear"))
    {
        if buffered || !ask.direct {
            return Ok(None);
        }
        return geo_near(storage, ask, spec);
    }
    // Under a collation, a DISTINCT_SCAN of an index with that collation
    // (entry format 6 keeps every index in mongod's order: RM-309).
    if !buffered {
        let grouped = crate::explain::distinct_group_read(
            storage,
            ask.db,
            ask.coll,
            ask.pipeline,
            ask.hint,
            ask.collation,
        )
        .map_err(read_error)?;
        if let Some(read) = grouped {
            return distinct_group(storage, ask, read);
        }
    }
    // A collection that is not there is read as an empty one, by an
    // executor with no cursor stage load to lock for (RM-1101; measured
    // 8.2.11, 2026-12-12: one check fewer than an empty collection).
    if buffered
        && !storage.collection_exists(ask.db, ask.coll).unwrap_or(false)
        && ask
            .pipeline
            .iter()
            .all(|s| COUNTED_STAGES.contains(&stage_name(s)))
    {
        let mut cursor = AggStream::new(
            Feed::Read(Vec::new()),
            Some(FIRST_BUFFER),
            ask.pipeline.to_vec(),
            ask,
        );
        cursor.modelled = true;
        cursor.counted = true;
        cursor.nothing_there = true;
        return Ok(Some((cursor, Vec::new())));
    }
    // A `$sort` the plan does not read in order blocks: `stream_plan` says.
    let planned = |s: &Bson| streams(s) || s.as_document().is_some_and(|d| d.contains_key("$sort"));
    if !ask.pipeline.iter().all(planned) {
        return Ok(None);
    }
    let query = crate::explain::pipeline_canonical(ask.coll, ask.pipeline);
    if !query.rest.iter().all(streams) {
        return Ok(None);
    }
    let hoisted = crate::explain::hoist::hoist_runnable(ask.pipeline);
    // The read and the stages SBE takes run in its engine, as when the
    // pipeline is read whole; a pipeline SBE takes part of is read whole.
    // A sub-pipeline's query is run with the plan cache forced on, in the
    // classic engine: a `$lookup` among its stages is a classic one too
    // (measured 8.2.11, 2026-12-12).
    let pushed = if buffered {
        None
    } else {
        crate::explain::sbe_pushdown(storage, ask.db, ask.coll, &hoisted, ask.hint, ask.collation)
    };
    let sbe = pushed.is_some();
    // A `$lookup` mongod runs in its slot-based engine with classic stages
    // after it: the plan fills the cursor stage's buffers, which the stages
    // pull from (RM-1101).
    // The stages before it are the find layer's: the rows it reads.
    let lookup_at = hoisted.iter().position(|s| stage_name(s) == "$lookup");
    // The plain `$lookup`s in a row from there, which the plan runs together.
    let plan_lookups = lookup_at.map_or(0, |at| {
        hoisted[at..]
            .iter()
            .take_while(|s| plain_lookup(std::slice::from_ref(s)).is_some())
            .count()
            .min(pushed.map_or(usize::MAX, |p| p.saturating_sub(at)))
    });
    let mixed = sbe
        && !buffered
        && lookup_at.is_some_and(|at| {
            plan_lookups > 0
                && pushed == Some(at + plan_lookups)
                && hoisted.len() > at + plan_lookups
                && hoisted[at + plan_lookups..].iter().all(|s| {
                    COUNTED_STAGES.contains(&stage_name(s))
                        || pipeline_lookup(true, storage, ask.db, s).is_some()
                })
        });
    if sbe && pushed != Some(hoisted.len()) && !mixed {
        return Ok(None);
    }
    let per_batch = !buffered && (query.rest.is_empty() || (sbe && !mixed));
    let limit = query.limit;
    let projection = query.projection.as_ref().or(ask.reads);
    // A plan two or more indexes contest is chosen by mongod's trial, run
    // through its plan cache when the command runs (RM-363, as a `find`'s
    // since RM-349): the pipeline's own read in the classic engine. The
    // query is the one mongod's plan cache keys the pipeline's front by.
    let tries = !sbe;
    let order = crate::explain::order::Ask {
        db: ask.db,
        coll: ask.coll,
        filter: &query.filter,
        sort: query.sort.as_ref(),
        hint: ask.hint,
        collation: ask.collation,
        vars: ask.vars,
        limit: if limit > 0 {
            query.skip.saturating_add(limit)
        } else {
            0
        },
        asked: crate::near::Asked {
            skip: query.skip,
            limit,
            sort: query.sort.as_ref(),
            projection,
            cached: tries,
            with_stages: sbe,
            ..Default::default()
        },
    };
    // A sort the plan does in memory reads every document for the first
    // batch, as mongod's `SORT` stage does, and the stages after it pull
    // from the sorted rows through the cursor stage as they pull from any
    // plan's (RM-1101). Its sorter is held to the command's budget, spills
    // and counts as mongod's does (RM-326, RM-399).
    let flags = crate::explain::order::StreamFlags {
        sorts_documents: query.sort.is_some() && (buffered || !query.rest.is_empty()),
        ..Default::default()
    };
    let planned = if tries {
        crate::explain::order::stream_tried(
            storage, &order, query.skip, limit, projection, false, flags,
        )
    } else {
        crate::explain::order::stream_plan(
            storage, &order, query.skip, limit, projection, false, flags,
        )
        .map(|plan| plan.map(|plan| (plan, None)))
    };
    let Some((plan, trial)) = planned.map_err(read_error)? else {
        return Ok(None);
    };
    // The projection the planner took is a stage of the pipeline: run as
    // written, not as `explain` prints it. mongod's plan runs it, so it is
    // not one of the stages after its `$cursor` stage.
    let in_plan = usize::from(query.projection_stage.is_some());
    // The plan's stages and the engine markers around them are not stages
    // after the cursor stage.
    let in_plan = if mixed { in_plan + 3 } else { in_plan };
    // The stages after mongod's `$cursor` stage, as its `explain` lists
    // them, are the ones this cursor runs.
    let modelled = !buffered
        && !metas_or_sort_keys(&query.rest)
        && query.rest.iter().enumerate().all(|(i, s)| {
            COUNTED_STAGES.contains(&stage_name(s))
                || (stage_name(s) == "$unionWith"
                    && (plain_union(storage, ask.db, s).is_some()
                        || staged_union(storage, ask.db, s, ask.collation).is_some()
                        || documents_union(s).is_some()
                        || (time_series_union(storage, ask.db, ask.command, s).is_some()
                            && !ask.command.contains_key("autocommit"))))
                || pipeline_lookup(
                    crate::explain::is_id_point(&query.filter) || !sbe || mixed,
                    storage,
                    ask.db,
                    s,
                )
                .is_some()
                || (mixed && i < plan_lookups)
        });
    let mut stages: Vec<Bson> = query.projection_stage.into_iter().collect();
    stages.extend(query.rest);
    // `{$meta: "recordId"}` / `{$meta: "indexKey"}` where mongod answers
    // them: read from fields each document is given as the read passes it
    // on, as the whole read gives them (`agg_meta`).
    let metas = if stages.iter().any(mentions_meta) {
        crate::agg_meta::rewrite(ask.pipeline, &mut stages)
    } else {
        Default::default()
    };
    // `{$meta: "sortKey"}` and a `$_internalSetWindowFields`'s ranks: from
    // the `$sort` the plan reads in order, worked out for each document as a
    // `$sort` stage leaves it; a `$sort` among the stages after it sets none
    // (`agg_meta`, RM-523).
    if stages.iter().any(crate::agg_meta::reads_sort_key)
        || crate::agg_meta::ranks_with_no_sort_key(&stages)
    {
        match &query.sort {
            Some(sort) => {
                let mut with = vec![Bson::Document(doc! { "$sort": sort.clone() })];
                with.append(&mut stages);
                crate::agg_meta::rewrite_sort_metadata(&mut with, || Some(sort.clone()));
                // The plan sorted: what follows the `$sort` stays.
                with.remove(0);
                stages = with;
            }
            None => crate::agg_meta::rewrite_sort_metadata(&mut stages, || None),
        }
    }
    let opts = crate::explain::stream::Options {
        keys: metas.index_key,
        collation: ask.collation,
        sort_budget: Some((
            secantus_core::memlimit::budgets(),
            ask.command.get_bool("allowDiskUse").unwrap_or(true),
        )),
        sort_rows_for: sbe.then_some(stages.as_slice()),
        ..Default::default()
    };
    let Some(mut source) =
        Stream::of_plan_with(&plan, ask.db, ask.coll, &query.filter, ask.vars, &opts)
            .map_err(read_error)?
    else {
        return Ok(None);
    };
    // What the trial's winner returned in it is buffered when the command
    // runs, and the read goes on from there; the first buffer counts what
    // the trial examined.
    let tried = trial.is_some() || crate::explain::order::subplanned(&plan);
    if let Some(trial) = trial {
        let _active = secantus_core::collation::activate(ask.collation);
        source
            .buffer_trial(
                storage,
                trial.results,
                trial.ended,
                trial.cached.then_some(&plan),
            )
            .map_err(read_error)?;
    }
    // A `$unionWith`'s read counts its plan's indexes too, once (RM-966).
    let front = crate::explain::order::Uses::Front {
        sbe,
        grouped: crate::explain::tries_distinct_group(storage, ask.db, ask.coll, ask.pipeline),
    };
    let ran = crate::explain::order::count_index_use(storage, &order, front);
    let indexes = ran.unwrap_or_else(|| crate::explain::order::plan_indexes(storage, &order));
    if sbe && !stages.is_empty() {
        let end = if mixed { in_plan - 2 } else { stages.len() };
        stages = secantus_core::sbe::mark(stages, 0, end);
    }
    // A cursor stage over a plan with a limit fills its buffer to the
    // limit, its bytes aside, with no first buffer of 32 (measured 8.2.11,
    // 2026-11-18: `[{$addFields}, {$limit: 50}]` takes the global IS once
    // for its read, as the whole read's model in `agg_executor` does).
    let first = if limit > 0 {
        usize::MAX / 2
    } else {
        FIRST_BUFFER
    };
    // A `$lookup` the slot-based engine runs whole reads its rows from the
    // find layer as that engine's stages do: the pings are those of its
    // scan, sort and limit, which a cursor's tracker counts on through its
    // `getMore`s (RM-355).
    let joined_at = if sbe && !buffered {
        lookup_at.filter(|at| mixed || hoisted.len() == at + plan_lookups)
    } else {
        None
    }
    .filter(|_| plan_lookups > 0);
    if joined_at.is_some() {
        source.finds_as_sbe();
    }
    let mut cursor = AggStream::new(
        Feed::Plan(Box::new(source)),
        (!per_batch).then_some(first),
        stages,
        ask,
    );
    cursor.sbe = sbe;
    cursor.express_lead = crate::explain::is_id_point(&query.filter) || !sbe || mixed;
    cursor.metas = (metas.record_id, metas.index_key);
    // A read the query layer runs whole checks as a `find` does; one
    // through the cursor stage counts the stages after it too, when they
    // are stages whose calls are counted here and run in the classic engine.
    cursor.modelled = modelled && (per_batch || !sbe || mixed);
    cursor.cursor_stage = crate::stats_admin::has_stats(storage, ask.db, ask.coll);
    cursor.counted = cursor.modelled;
    cursor.in_plan = in_plan;
    if buffered && !tried {
        // `getTrialPeriodNumToReturn`: 101 results, or the query's limit.
        let need = if limit > 0 { limit.min(101) } else { 101 };
        // `shouldCacheQuery`: a query that matches everything and sorts
        // nothing is not cached, so its plan is made anew each time.
        let cacheable = !(query.filter.is_empty() && query.sort.is_none_or(|s| s.is_empty()))
            && !query.filter.contains_key("$alwaysFalse");
        cursor.plan = Some((plan.clone(), need, cacheable));
    }
    // A `$lookup` mongod runs whole in its slot-based engine counts the
    // calls of its plan's stages (RM-1101).
    if sbe && !buffered {
        cursor.joined = joined_at
            .map(|at| {
                hoisted[at..at + plan_lookups]
                    .iter()
                    .filter_map(|s| plain_lookup(std::slice::from_ref(s)))
                    .collect::<Vec<_>>()
            })
            .map(|spec| Joined {
                // A find layer in front: the rows it hands over are the
                // plan's local rows.
                local: lookup_at.filter(|at| *at > 0).map(|_| Vec::new()),
                local_bytes: 0,
                spec,
                allow_disk_use: !matches!(
                    ask.command.get("allowDiskUse"),
                    Some(Bson::Boolean(false))
                ),
                returned: 0,
                pulled: 0,
                streamed: mixed,
                grouped: false,
                calls: Vec::new(),
                pinged: 0,
            });
    }
    // In a transaction the foreign collection is locked beside the local
    // one (a lock-free read takes neither): one more grant and check
    // (measured 8.2.11, 2026-12-11: the plain count plus the statement's
    // own, plus one).
    if cursor.joined.is_some() && ask.command.contains_key("autocommit") {
        for spec in cursor.joined.iter().flat_map(|j| &j.spec) {
            if let Ok(from) = spec.get_str("from") {
                crate::lock_manager::note_secondary_collection_lock(ask.db, from)?;
            }
        }
    }
    // A plan chosen by trial is named as it ran (RM-598: mongod 8.2.11's
    // line and plan cache entry both name the trial's winner), a rooted
    // `$or`'s by its branches' winners, whose trials buffer nothing (RM-939).
    if tried {
        cursor.summary = crate::explain::summary::summary_of_plan(&plan, storage, ask.db, ask.coll);
    }
    Ok(Some((cursor, indexes)))
}

/// The stages after which mongod 8.2.11 still reads a time-series
/// collection through its cursor stage, 32 buckets first (measured
/// 2026-11-09). They need the whole measurement; once the pipeline needs
/// only some fields (an inclusion `$project`), mongod reads it otherwise,
/// one bucket at a time, and the pipeline is read whole here.
const TIME_SERIES_STAGES: &[&str] = &[
    "$replaceRoot",
    "$replaceWith",
    "$match",
    "$addFields",
    "$set",
    "$unset",
    "$unwind",
    "$redact",
    "$skip",
    "$limit",
    "$sort",
];

/// mongod 8.2.11 rewrites a time-series `$group` on the meta field that
/// only counts (see [`groups_on_meta`]) to a `$sum` of each bucket's
/// `control.count`, an int32: `{$sum: 1.0}` and `{$sum: Long(1)}` answer an
/// int (or a long past int32), never a double (measured 2026-11-18, RM-719).
/// Summing `Int32(1)` per measurement gives the same total and type.
pub(crate) fn count_bucket_controls(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    pipeline: &mut [Bson],
) {
    let Some(meta) = storage
        .get_collection_options(db, coll)
        .ok()
        .and_then(|o| crate::timeseries::Fields::of(&o))
        .and_then(|f| f.meta)
    else {
        return;
    };
    let lead = pipeline
        .iter()
        .take_while(|s| {
            matches!(s.as_document().and_then(|d| d.get("$match")), Some(Bson::Document(m)) if m.is_empty())
        })
        .count();
    let Some(stage) = pipeline.get_mut(lead) else {
        return;
    };
    if !groups_on_meta(stage, Some(&meta)) {
        return;
    }
    let Some(Bson::Document(spec)) = stage.as_document_mut().and_then(|d| d.get_mut("$group"))
    else {
        return;
    };
    for (key, acc) in spec.iter_mut() {
        if key == "_id" {
            continue;
        }
        if let Some(arg) = acc.as_document_mut().and_then(|a| a.get_mut("$sum")) {
            *arg = Bson::Int32(1);
        }
    }
}

/// A `$group` mongod 8.2.11 runs over the buckets, in the classic engine
/// behind a `$cursor` stage: keyed on the meta field (or a path in it), with
/// only `{$count: {}}` and `{$sum: 1}` accumulators (measured 2026-11-18;
/// `{$sum: 2}`, `{$sum: "$v"}`, `{$min: "$t"}` and `_id: {a: "$m"}` go to
/// the slot-based engine, and a `$group` with none is a distinct scan).
/// A constant key (`null`, `1`, `"a"`: what `count_documents` and `$count`
/// send) runs the same way, over every bucket.
fn groups_on_meta(stage: &Bson, meta: Option<&str>) -> bool {
    let Some(meta) = meta else {
        return false;
    };
    let Some(Bson::Document(spec)) = stage.as_document().and_then(|d| d.get("$group")) else {
        return false;
    };
    let keyed = match spec.get("_id") {
        Some(Bson::String(path)) => {
            path.strip_prefix('$')
                .and_then(|p| p.strip_prefix(meta))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                || !path.starts_with('$')
        }
        Some(Bson::Null | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Boolean(_)) => {
            true
        }
        _ => false,
    };
    let one = |v: &Bson| match v {
        Bson::Int32(n) => *n == 1,
        Bson::Int64(n) => *n == 1,
        Bson::Double(n) => *n == 1.0,
        _ => false,
    };
    let counts = |v: &Bson| {
        let Bson::Document(acc) = v else {
            return false;
        };
        acc.len() == 1
            && match acc.iter().next() {
                Some((op, arg)) if op == "$count" => {
                    matches!(arg, Bson::Document(d) if d.is_empty())
                }
                Some((op, arg)) if op == "$sum" => one(arg),
                _ => false,
            }
    };
    let accs: Vec<_> = spec.iter().filter(|(k, _)| *k != "_id").collect();
    keyed && !accs.is_empty() && accs.iter().all(|(_, v)| counts(v))
}

/// A `$group` of no accumulators whose key reads the meta field: mongod
/// 8.2.11 answers one on the field itself from a DISTINCT_SCAN of the
/// default index (measured 2026-11-30: five keys and no document over five
/// series), which the buckets' cursor does not run.
fn distinct_on_meta(stage: &Bson, meta: Option<&str>) -> bool {
    fn reads(v: &Bson, meta: &str) -> bool {
        match v {
            Bson::String(s) => s
                .strip_prefix('$')
                .is_some_and(|p| s.starts_with("$$") || root(p) == meta),
            Bson::Document(d) => d.values().any(|v| reads(v, meta)),
            Bson::Array(a) => a.iter().any(|v| reads(v, meta)),
            _ => false,
        }
    }
    let Some(Bson::Document(spec)) = stage.as_document().and_then(|d| d.get("$group")) else {
        return false;
    };
    spec.len() == 1
        && meta
            .zip(spec.get("_id"))
            .is_some_and(|(meta, id)| reads(id, meta))
}

/// A `$count` stage, which mongod 8.2.11 runs over a time-series
/// collection's buckets as a `$group` on a constant and a `$project`
/// (measured 2026-11-18: five of five buckets examined, RM-363).
fn counts_stage(stage: &Bson) -> bool {
    stage_name(stage) == "$count"
        && matches!(
            stage.as_document().and_then(|d| d.get("$count")),
            Some(Bson::String(_))
        )
}

/// A `$project` that only leaves fields out.
fn excludes_only(spec: &Bson) -> bool {
    fn zero(v: &Bson) -> bool {
        match v {
            Bson::Boolean(b) => !b,
            Bson::Int32(n) => *n == 0,
            Bson::Int64(n) => *n == 0,
            Bson::Double(n) => *n == 0.0,
            Bson::Document(d) => !d.is_empty() && d.values().all(zero),
            _ => false,
        }
    }
    matches!(spec, Bson::Document(d) if !d.is_empty() && d.values().all(zero))
}

/// A `$project` that only keeps fields by name (`{v: 1}`, `_id` left out or
/// not): the fields mongod's `$_internalUnpackBucket` must unpack are then
/// known, and its slot-based engine takes the pipeline.
fn includes_only(spec: &Bson) -> bool {
    fn kept(v: &Bson) -> bool {
        match v {
            Bson::Boolean(b) => *b,
            Bson::Int32(n) => *n != 0,
            Bson::Int64(n) => *n != 0,
            Bson::Double(n) => *n != 0.0,
            _ => false,
        }
    }
    let Bson::Document(d) = spec else {
        return false;
    };
    d.iter().any(|(k, v)| k != "_id" && kept(v))
        && d.iter().all(|(k, v)| {
            kept(v)
                || (k == "_id"
                    && matches!(
                        v,
                        Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_)
                    ))
        })
}

/// The buckets `pipeline` (over a time-series collection with meta field
/// `meta`) reads at most: the `$limit` mongod 8.2.11 pushes below the
/// unpacking, one that follows only `$match`es on the meta field and stages
/// that drop fields (measured 2026-11-30 over 300 buckets: 7 for `{$limit:
/// 7}`, after such a `$match`, `$project` or `$unset` too; 32, a whole
/// buffer, after a `$match` on another field, a `$set` or a `$skip`). Of
/// several in a row, the smallest.
fn bucket_limit(pipeline: &[Bson], meta: Option<&str>) -> Option<usize> {
    let mut limit: Option<usize> = None;
    for stage in pipeline {
        let spec = stage.as_document().and_then(|d| d.values().next())?;
        match stage_name(stage) {
            "$limit" => {
                let n = usize::try_from(crate::util::as_i64(spec)?).ok()?;
                limit = Some(limit.map_or(n, |l| l.min(n)));
            }
            // An inclusion `$project` behind the `$limit` is the unpacking's
            // own, and keeps the `$limit` above a stage that drops fields:
            // `[$unset v, $limit 7, $project {v: 1}]` reads a buffer of 32
            // buckets, `[$limit 7, $unset v, $project {v: 1}]` seven
            // (measured 8.2.11, 2026-12-16).
            "$project"
                if limit.is_some()
                    && includes_only(spec)
                    && pipeline
                        .iter()
                        .take_while(|s| stage_name(s) != "$limit")
                        .any(|s| stage_name(s) == "$unset") =>
            {
                return None
            }
            _ if limit.is_some() => break,
            "$match" if matches_meta_only(stage, meta) => {}
            "$unset" => {}
            "$project" if includes_only(spec) || excludes_only(spec) => {}
            _ => return None,
        }
    }
    limit
}

/// `stages` with each `$skip` ahead of a `$limit` behind it: mongod's
/// `DocumentSourceSkip::doOptimizeAt` swaps the pair, the `$limit` taking the
/// skipped documents in (`[$skip 2, $limit 7]` is `[$limit 9, $skip 2]`).
fn skips_behind_limits(mut stages: Vec<Bson>) -> Vec<Bson> {
    let mut i = stages.len();
    // From the back, so that a `$skip` is carried past every `$limit`
    // behind it, as the optimizer's repeated passes do.
    while i > 1 {
        i -= 1;
        if stage_name(&stages[i - 1]) == "$skip" && stage_name(&stages[i]) == "$limit" {
            let (Some(skip), Some(limit)) = (stage_count(&stages[i - 1]), stage_count(&stages[i]))
            else {
                continue;
            };
            let Ok(taken) = i64::try_from(skip.saturating_add(limit)) else {
                continue;
            };
            let skipped = stages[i - 1].clone();
            stages[i - 1] = Bson::Document(doc! { "$limit": taken });
            stages[i] = skipped;
            // The `$skip` may go on past another `$limit`.
            i = (i + 2).min(stages.len());
        }
    }
    // Where stages that give one document for each they take stand between
    // a `$skip` and a `$limit` and a `$group` or `$count` follows, the
    // slot-based engine reads the `$limit` of the sum ahead of the `$skip`
    // (`[$skip 2, $set, $limit 7, $group]` reads as `[$limit 9, $skip 2,
    // $set, $group]`, 16 of 300 buckets; measured 8.2.11, 2026-12-16).
    let one_for_one = |s: &Bson| {
        matches!(
            stage_name(s),
            "$set" | "$addFields" | "$unset" | "$project" | "$replaceWith" | "$replaceRoot"
        )
    };
    let mut i = 0;
    while i < stages.len() {
        if stage_name(&stages[i]) == "$limit" {
            let mut j = i;
            while j > 0 && one_for_one(&stages[j - 1]) {
                j -= 1;
            }
            if j > 0
                && j < i
                && stage_name(&stages[j - 1]) == "$skip"
                && stages[i + 1..]
                    .iter()
                    .any(|s| matches!(stage_name(s), "$group" | "$count"))
            {
                if let (Some(skip), Some(limit)) =
                    (stage_count(&stages[j - 1]), stage_count(&stages[i]))
                {
                    if let Ok(taken) = i64::try_from(skip.saturating_add(limit)) {
                        let skipped = stages[j - 1].clone();
                        stages.remove(i);
                        stages[j - 1] = Bson::Document(doc! { "$limit": taken });
                        stages.insert(j, skipped);
                    }
                }
            }
        }
        i += 1;
    }
    stages
}

/// A `$match` whose every path is the meta field or in it (or of none).
pub(crate) fn matches_meta_only(stage: &Bson, meta: Option<&str>) -> bool {
    let Some(Bson::Document(m)) = stage.as_document().and_then(|d| d.get("$match")) else {
        return false;
    };
    let mut paths = Vec::new();
    !m.contains_key("$expr")
        && filter_paths(m, &mut paths)
        && paths.iter().all(|p| Some(root(p)) == meta)
}

/// Where the `$group` or `$count` of `pipeline` is, when stages before it
/// (`$match`es aside) or another such stage after it stand beside it and
/// the buckets are read for them as for the `$group` alone. `None`: no such
/// stage, or a shape mongod 8.2.11 reads another way (measured 2026-11-30):
/// - a `$sort` on the meta field alone reads the default index, one with a
///   `$limit` after it on the time field stops early (96 of 300 buckets),
///   and one an index of the collection's own may give (`own`);
/// - a `$match` after another stage may move before it, or before the
///   `$group`, and then bound the read;
/// - a `$limit` after a `$match` on measurements is in the slot-based
///   engine with it, which stops at the bucket that fills it (11 of 300);
/// - a `$group` with no accumulator may be a DISTINCT_SCAN.
fn group_beside(
    pipeline: &[Bson],
    meta: Option<&str>,
    time: &str,
    own: bool,
    fits: impl Fn(&Bson) -> bool,
) -> Option<usize> {
    let spec = |s: &Bson| s.as_document().and_then(|d| d.values().next()).cloned();
    let blocks = |s: &Bson| stage_name(s) == "$group" || counts_stage(s);
    // With no `$group` a `$sort` behind a `$limit` is the blocking stage: it
    // sorts what the `$limit` let pass, and the read stops where the
    // `$limit` is filled (32 of 300 buckets for a `$match` on measurements,
    // a `$limit` and a `$sort`, measured 8.2.11, 2026-12-14).
    let sorts = pipeline.iter().all(|s| !blocks(s));
    let at = if sorts {
        let limit = pipeline.iter().position(|s| stage_name(s) == "$limit")?;
        limit
            + 1
            + pipeline[limit + 1..]
                .iter()
                .position(|s| stage_name(s) == "$sort")?
    } else {
        pipeline.iter().position(blocks)?
    };
    let matches = pipeline
        .iter()
        .take_while(|s| stage_name(s) == "$match")
        .count();
    let (head, rest) = (&pipeline[matches..at], &pipeline[at + 1..]);
    let sure =
        |s: &Bson| matches!(spec(s), Some(Bson::Document(m)) if filter_paths(&m, &mut Vec::new()));
    // A `$match` behind the last `$limit` of the stages that read stays
    // where it is: it cannot move ahead of the `$limit`, so it filters what
    // the `$limit` let pass and bounds nothing (measured 8.2.11,
    // 2026-12-14: 16 of 300 buckets for `[$match {v}, $limit 7, $set {v: 1},
    // $match {v: 1}, $group]`, as for the `$set` alone). Only where the
    // leading `$match`es reach measurements, whose read is by rows.
    let measured_front = !pipeline[..matches]
        .iter()
        .all(|s| matches_meta_only(s, meta));
    let last_limit_at = head.iter().rposition(|s| stage_name(s) == "$limit");
    let loose_match = |i: usize, s: &Bson| {
        stage_name(s) == "$match"
            && measured_front
            && i < head.len()
            && last_limit_at.is_some_and(|l| i > l)
            && sure(s)
    };
    if !pipeline[..matches].iter().all(sure)
        || pipeline[matches..]
            .iter()
            .enumerate()
            .any(|(i, s)| stage_name(s) == "$match" && !loose_match(i, s))
        || !head.iter().all(|s| fits(s) || stage_name(s) == "$project")
        || !rest
            .iter()
            .all(|s| fits(s) || blocks(s) || stage_name(s) == "$project")
    {
        return None;
    }
    // A `$group` with no accumulator on a path inside the meta field is no
    // DISTINCT_SCAN: mongod 8.2.11 scans every bucket (measured 2026-11-30,
    // 300 of 300 for `{_id: "$m.x"}`).
    let in_meta = |g: &Document| {
        meta.is_some_and(|m| {
            g.get_str("_id").is_ok_and(|id| {
                id.strip_prefix('$')
                    .and_then(|p| p.strip_prefix(m))
                    .is_some_and(|r| r.starts_with('.'))
            })
        })
    };
    // A `$limit` after a `$match` on measurements is the slot-based engine's
    // too, which [`time_series_read`] reads by the rows the `$match` passes.
    let measured = !pipeline[..matches]
        .iter()
        .all(|s| matches_meta_only(s, meta));
    let limited_here = head.iter().any(|s| stage_name(s) == "$limit");
    let bare = stage_name(&pipeline[at]) == "$group"
        && matches!(spec(&pipeline[at]), Some(Bson::Document(g)) if g.len() == 1 && !in_meta(&g));
    // (No DISTINCT_SCAN reads past a `$limit`: it is a plan of the
    // `$group` alone, 16 of 300 buckets here, measured 2026-12-14.)
    if bare && !(limited_here && measured) {
        return None;
    }
    let mut limited = false;
    let past_limit = if limited_here && measured {
        head.iter().rposition(|s| stage_name(s) == "$limit")
    } else {
        None
    };
    for (i, stage) in head.iter().enumerate().rev() {
        match (stage_name(stage), spec(stage)) {
            ("$limit", _) => limited = true,
            // (A `$sort` behind the `$limit` of the rows read sorts what
            // it let pass, on any key.)
            ("$sort", Some(Bson::Document(by)))
                if own
                    || (past_limit.is_none_or(|l| i < l)
                        && (by.keys().all(|k| Some(root(k)) == meta)
                            || (limited && by.keys().any(|k| root(k) == time)))) =>
            {
                return None;
            }
            _ => {}
        }
    }
    // ... when only `$limit`s stand between them, and after the last one a
    // `$set` or a `$sort` (the cursor stage's rows go on through them).
    let last_limit = head.iter().rposition(|s| stage_name(s) == "$limit");
    let rows_ok = last_limit.is_some_and(|_| {
        stage_name(&head[0]) == "$limit"
            && head[1..].iter().all(|s| {
                // (A `$sort` on the time field ahead of a `$group` leaves
                // the slot-based engine, and the buckets are read as
                // for the `$sort` alone, 32 of 300, measured
                // 2026-12-14: `time_series_read` reads that way.)
                // (A `$limit` after a `$set` is no new bound on the rows
                // read, nor is an `$unset` or an `$unwind`: 16 of 300 for
                // `[$sort {m}, $match {v}, $limit 7, $unset, $group]` and
                // for `[..., $limit 7, $set, $limit 3, $group]`, measured
                // 8.2.11, 2026-12-16.)
                matches!(
                    stage_name(s),
                    "$set"
                        | "$addFields"
                        | "$unset"
                        | "$unwind"
                        | "$limit"
                        | "$skip"
                        | "$sort"
                        | "$match"
                )
            })
    });
    // A blocking `$sort` ahead of the `$limit` sorts every measurement the
    // plan hands it: the buckets are read whole, as for the `$sort` alone
    // (300 of 300, measured 2026-12-14), whatever the `$match` ahead.
    let sorted_first =
        last_limit.is_some_and(|l| head[..l].iter().any(|s| stage_name(s) == "$sort"));
    // (A `$sort` of its own is no one's blocking stage unless it is this.)
    let sort_ok = !sorts || (limited && measured);
    (sort_ok && (!(limited && measured) || rows_ok || sorted_first)).then_some(at)
}

/// The `$match`es a read through the sort on the meta field runs as the
/// slot-based engine's `[$_internalUnpackBucket, $match.., $project]` under
/// a cursor stage whose buffers hold rows (32, then twice as many), with a
/// `$limit` and the stages that follow it run classic over them (`[$sort
/// {m}, $match {v}, $limit 7, $project {v}]` reads 16 of 300 buckets, a
/// buffer of 32 rows of the 2 each passes, 48 for a `$limit` of 70, 112 for
/// a first batch of 101; measured 8.2.11, 2026-12-16). `laid` is what stands
/// behind the sort, as the optimizer lays it out. `None` for any other shape,
/// which is not read by rows: a `$set` ahead of the first `$limit` or
/// `$project` leaves the slot-based engine (32 buckets, classic), as does an
/// exclusion `$project`.
fn rows_through_project(laid: &[Bson], meta: Option<&str>) -> Option<Vec<Document>> {
    let matches = laid
        .iter()
        .take_while(|s| stage_name(s) == "$match")
        .count();
    let tail = &laid[matches..];
    let mut filters = Vec::new();
    for stage in &laid[..matches] {
        let m = stage.as_document()?.get_document("$match").ok()?;
        if m.contains_key("$expr") || !filter_paths(m, &mut Vec::new()) {
            return None;
        }
        filters.push(m.clone());
    }
    if matches == 0 || laid[..matches].iter().all(|s| matches_meta_only(s, meta)) {
        return None;
    }
    if !tail
        .first()
        .is_some_and(|s| matches!(stage_name(s), "$limit" | "$project"))
        || !tail.iter().any(|s| stage_name(s) == "$limit")
    {
        return None;
    }
    let mut projects = 0;
    for stage in tail {
        match stage_name(stage) {
            "$limit" | "$skip" | "$set" | "$addFields" | "$unset" => {}
            "$project" => {
                let spec = stage.as_document()?.get("$project")?;
                if !includes_only(spec) || spec.as_document()?.keys().any(|k| k.contains('.')) {
                    return None;
                }
                projects += 1;
            }
            _ => return None,
        }
        // (What reads or writes the meta field has parts pushed below the
        // unpacking: not modelled.)
        if names_field(stage, meta) {
            return None;
        }
    }
    (projects == 1).then_some(filters)
}

/// Whether `ask`'s time-series collection has an index besides `_id_` and
/// its default one.
fn has_own_index(
    storage: &dyn Storage,
    ask: &Ask,
    fields: &crate::timeseries::Fields,
) -> Result<bool, crate::storage::StorageError> {
    let default = fields.default_index().map(|(name, _)| name);
    Ok(storage.list_indexes(ask.db, ask.coll)?.iter().any(|spec| {
        spec.get_str("name")
            .is_ok_and(|n| n != "_id_" && Some(n) != default.as_deref())
    }))
}

/// The cursor of a `$group` with no accumulator on the meta field of a
/// time-series collection (or a document of it alone), after `$match`es on
/// that field: mongod 8.2.11 groups the buckets on `meta` from a
/// DISTINCT_SCAN of the default index over them (measured 2026-11-30: five
/// keys and no document over five series, 224 keys in the first batch over
/// 300). Planned and run as that `$group` over the buckets' collection.
fn time_series_distinct(
    storage: &dyn Storage,
    ask: &Ask,
    fields: &crate::timeseries::Fields,
    fits: impl Fn(&Bson) -> bool,
) -> Result<Option<(AggStream, Vec<String>)>, CommandError> {
    let Some(meta) = fields.meta.as_deref() else {
        return Ok(None);
    };
    if ask.hint.is_some() || ask.collation.is_some() {
        return Ok(None);
    }
    let matches = ask
        .pipeline
        .iter()
        .take_while(|s| matches_meta_only(s, Some(meta)))
        .count();
    // A `$sort` on the meta field alone, in either direction, and an
    // inclusion `$project` that keeps it, stand between the `$match`es and
    // the `$group` without changing its read (measured 8.2.11, 2026-12-13:
    // 224 keys and no document in the first batch over 300 buckets for
    // `[{$sort: {m: 1}}, {$group: {_id: "$m"}}]`, `{m: -1}` and
    // `[{$project: {m: 1}}, ...]` alike). The sort is the scan's order; a
    // `$project` that drops the meta field leaves a group of nothing, which
    // mongod reads from every bucket and this server does not take.
    let mut at = matches;
    let mut sort: Option<Document> = None;
    let mut seen_project = false;
    while let Some(stage) = ask.pipeline.get(at) {
        match (stage_name(stage), stage.as_document()) {
            ("$sort", Some(d)) if sort.is_none() && !seen_project => {
                let Some(Bson::Document(by)) = d.get("$sort") else {
                    return Ok(None);
                };
                let keyed = !by.is_empty()
                    && by.iter().all(|(k, v)| {
                        k == meta && matches!(v, Bson::Int32(1 | -1) | Bson::Int64(1 | -1))
                    });
                if !keyed {
                    return Ok(None);
                }
                sort = Some(by.clone());
            }
            ("$project", Some(d)) if !seen_project => {
                let kept = d.get("$project").is_some_and(includes_only)
                    && d.get_document("$project").is_ok_and(|p| {
                        matches!(
                            p.get(meta),
                            Some(Bson::Boolean(true) | Bson::Int32(1) | Bson::Int64(1))
                        )
                    });
                if !kept {
                    return Ok(None);
                }
                seen_project = true;
            }
            _ => break,
        }
        at += 1;
    }
    let Some(Bson::Document(spec)) = ask
        .pipeline
        .get(at)
        .and_then(Bson::as_document)
        .and_then(|d| d.get("$group"))
    else {
        return Ok(None);
    };
    let path = format!("${meta}");
    let on_meta = |v: &Bson| v.as_str() == Some(path.as_str());
    let id = match spec.get("_id") {
        _ if spec.len() != 1 => return Ok(None),
        Some(v) if on_meta(v) => Bson::String("$meta".into()),
        Some(Bson::Document(d)) if d.len() == 1 && d.values().all(on_meta) => Bson::Document(
            d.keys()
                .map(|k| (k.clone(), Bson::String("$meta".into())))
                .collect(),
        ),
        _ => return Ok(None),
    };
    // A `$match` after the `$group` may move before it.
    let rest = &ask.pipeline[at + 1..];
    if !rest.iter().all(|s| {
        stage_name(s) != "$match"
            && (fits(s) || counts_stage(s) || matches!(stage_name(s), "$group" | "$project"))
    }) || rest.iter().any(mentions_meta)
    {
        return Ok(None);
    }
    let buckets = crate::ts_store::buckets_ns(ask.coll);
    let read_error = |e| crate::util::read_error_on_namespace(e, "aggregate", ask.ns);
    // Beside indexes of the collection's own mongod's choice of the index
    // is not compared.
    if has_own_index(storage, ask, fields).map_err(read_error)? {
        return Ok(None);
    }
    let filter = crate::explain::pipeline_canonical(ask.coll, &ask.pipeline[..matches]).filter;
    let Some(scan) = crate::ts_buckets::BucketScan::of(storage, ask.db, ask.coll, ask.ns, &filter)?
    else {
        return Ok(None);
    };
    let mut pipeline = vec![Bson::Document(
        doc! { "$match": scan.bucket_filter().clone() },
    )];
    if let Some(by) = sort {
        pipeline.push(Bson::Document(doc! { "$sort": {
            "meta": by.get(meta).cloned().unwrap_or(Bson::Int32(1))
        } }));
    }
    pipeline.push(Bson::Document(doc! { "$group": { "_id": id } }));
    pipeline.extend(rest.iter().cloned());
    let Some(read) =
        crate::explain::distinct_group_read(storage, ask.db, &buckets, &pipeline, None, None)
            .map_err(read_error)?
    else {
        return Ok(None);
    };
    let summary = crate::explain::summary::summary_of_plan(&read.plan, storage, ask.db, &buckets);
    let over = Ask {
        coll: &buckets,
        pipeline: &pipeline,
        ..*ask
    };
    let mut opened = distinct_group(storage, &over, read)?;
    if let Some((cursor, _)) = &mut opened {
        cursor.summary = summary;
    }
    Ok(opened)
}

/// The cursor of a pipeline over a time-series collection: its buckets read
/// through the cursor stage, each unpacked as the cursor reaches it
/// (`ts_buckets::BucketScan`, RM-348). Read whole instead: under a hint to
/// another index, a collation over a string bound, when the filter names
/// the meta field or a field of an index of the collection's own (mongod
/// could read that index over the buckets), and for any other stage.
fn time_series(
    storage: &dyn Storage,
    ask: &Ask,
) -> Result<Option<(AggStream, Vec<String>)>, CommandError> {
    let built = time_series_read(storage, ask)?;
    // A transaction's statement locks the view's buckets as well as the
    // view: a collection lock of its own, a grant and a check the first time
    // the transaction reads it (measured 8.2.11, 2026-12-13).
    if built.is_some() && ask.command.contains_key("autocommit") {
        crate::lock_manager::note_secondary_collection_lock(
            ask.db,
            &crate::ts_store::buckets_ns(ask.coll),
        )?;
    }
    Ok(built)
}

fn time_series_read(
    storage: &dyn Storage,
    ask: &Ask,
) -> Result<Option<(AggStream, Vec<String>)>, CommandError> {
    time_series_read_in(storage, ask, false, false)
}

/// [`time_series_read`]; `by_meta` when `ask.pipeline` is what stood behind a
/// leading `$sort` on the meta field, ascending, which the read through the
/// default index over the buckets gives (their order), or descending
/// (`backward`: the same index read from its end).
fn time_series_read_in(
    storage: &dyn Storage,
    ask: &Ask,
    by_meta: bool,
    backward: bool,
) -> Result<Option<(AggStream, Vec<String>)>, CommandError> {
    // mongod's optimizer drops a `$replaceRoot` of the document itself
    // (`isNoop`) before it lays the stages out.
    let own: Vec<Bson> = ask
        .pipeline
        .iter()
        .filter(|s| !crate::explain::hoist::replaces_with_itself(s))
        .cloned()
        .collect();
    let ask = &Ask {
        pipeline: &own,
        ..*ask
    };
    let fits = |s: &Bson| {
        let name = stage_name(s);
        TIME_SERIES_STAGES.contains(&name)
            || (name == "$project"
                && s.as_document()
                    .and_then(|d| d.get("$project"))
                    .is_some_and(excludes_only))
    };
    let project = |s: &Bson| {
        stage_name(s) == "$project"
            && s.as_document()
                .and_then(|d| d.get("$project"))
                .is_some_and(includes_only)
    };
    // `$match` and an inclusion `$project` are the slot-based engine's: it
    // unpacks bucket by bucket as the cursor asks, with no cursor-stage
    // buffer (measured 8.2.11, 2026-11-15: the rest of the first bucket
    // after a delete, 71, RM-456). An inclusion `$project` alone is read
    // through the cursor stage's buffer like the stages above (2,303).
    // A `$project` that computes a field is the find layer's too, and
    // compiled by the slot-based engine (`PROJECTION_DEFAULT`).
    let computes = |s: &Bson| {
        stage_name(s) == "$project"
            && s.as_document()
                .and_then(|d| d.get("$project"))
                .is_some_and(|p| !includes_only(p) && !excludes_only(p))
    };
    let per_bucket = !ask.in_union
        && ask.pipeline.iter().any(|s| project(s) || computes(s))
        && ask.pipeline.iter().any(|s| stage_name(s) == "$match")
        && ask
            .pipeline
            .iter()
            .all(|s| project(s) || computes(s) || stage_name(s) == "$match");
    let only_projects = !ask.pipeline.is_empty() && ask.pipeline.iter().all(project);
    let fields = storage
        .get_collection_options(ask.db, ask.coll)
        .ok()
        .and_then(|o| crate::timeseries::Fields::of(&o));
    if let Some(fields) = &fields {
        let distinct = time_series_distinct(storage, ask, fields, fits)?;
        if distinct.is_some() {
            return Ok(distinct);
        }
    }
    // A leading sort on the meta field sorts the buckets, below the
    // unpacking (RM-1043): the read does it (`ts_store::find`).
    if let Some(layout) = crate::ts_store::layout_of(storage, ask.db, ask.coll) {
        let meta = layout.meta.as_deref();
        let leading = ask
            .pipeline
            .iter()
            .find(|s| !matches_meta_only(s, meta))
            .and_then(Bson::as_document)
            .and_then(|d| d.get("$sort"))
            .and_then(Bson::as_document);
        if leading.is_some_and(|s| crate::ts_store::meta_sort(&layout, s).is_some()) {
            // A `$sort` on the meta field that opens the pipeline, ahead of
            // a `$match` on measurements: mongod pushes the sort into the
            // cursor over the buckets, which the default index gives in
            // order whole, and the `$match` and the stages behind it run
            // over the rows it unpacks (measured 8.2.11, 2026-12-14: 16 of
            // 300 buckets for `[$sort {m: 1}, $match {v}, $limit 7,
            // $group]`, 48 for a `$limit` of 70). Read through that index
            // for the stages behind the sort.
            let sort_first = ask.pipeline.first().and_then(|s| {
                let by = s.as_document()?.get_document("$sort").ok()?;
                if by_meta || by.len() != 1 {
                    return None;
                }
                match by.get(meta?)? {
                    Bson::Int32(1) | Bson::Int64(1) => Some(false),
                    Bson::Int32(-1) | Bson::Int64(-1) => Some(true),
                    _ => None,
                }
            });
            // (The stages as mongod's optimizer lays them out: a `$match` goes
            // ahead of an inclusion `$project` that keeps what it reads.)
            let laid = crate::explain::hoist::hoist_runnable(&ask.pipeline[1..]);
            let behind = &laid[..];
            let measured = behind
                .iter()
                .take_while(|s| stage_name(s) == "$match")
                .all(|s| {
                    let mut paths = Vec::new();
                    s.as_document()
                        .and_then(|d| d.get_document("$match").ok())
                        .is_some_and(|m| !m.contains_key("$expr") && filter_paths(m, &mut paths))
                })
                && behind.first().is_some_and(|s| stage_name(s) == "$match");
            // Nothing but stages that set fields behind the pushed sort (or
            // nothing at all) reads the cursor stage's buffers of 32, 64, ...
            // buckets as the batches ask (96 of 300 for a first batch of
            // 101, 204 more for the rest; measured 8.2.11, 2026-12-16).
            let measured = measured
                || behind
                    .iter()
                    .enumerate()
                    .all(|(i, s)| {
                        matches!(
                            stage_name(s),
                            "$set"
                                | "$addFields"
                                | "$unset"
                                | "$skip"
                                | "$project"
                                | "$limit"
                                | "$unwind"
                        )
                            // A `$group` or `$count` behind a `$limit` takes
                            // no more than the `$limit` passes.
                            || (matches!(stage_name(s), "$group" | "$count")
                                && behind[..i].iter().any(|b| stage_name(b) == "$limit"))
                    })
                // A `$sort` right behind the pushed one blocks the read whole too.
                || behind.first().is_some_and(|s| {
                    s.as_document()
                        .and_then(|d| d.get_document("$sort").ok())
                        .is_some_and(|by| crate::ts_store::meta_sort(&layout, by).is_none())
                });
            if let Some(backward) =
                sort_first.filter(|_| measured && ask.hint.is_none() && ask.collation.is_none())
            {
                return time_series_read_in(
                    storage,
                    &Ask {
                        pipeline: behind,
                        ..*ask
                    },
                    true,
                    backward,
                );
            }
            return Ok(None);
        }
    }
    let time = fields.as_ref().map(|f| f.time.clone()).unwrap_or_default();
    let meta = fields.as_ref().and_then(|f| f.meta.clone());
    // (No bounded sort behind the sort pushed into the cursor over the buckets.)
    let bounded = if by_meta {
        None
    } else {
        bounded_sort_read(storage, ask, &time, &[])?
    };
    if let Some(bounded) = bounded {
        return Ok(Some((bounded, Vec::new())));
    }
    // A `$match` on measurements that mongod's optimizer moved ahead of the
    // `$sort` on the time field: the sort stays the bounded sort over the
    // buckets the match's own predicate on their `control` lets through, and
    // the match is the unpacking stage's `eventFilter`, ahead of the sorter
    // (96 of 300 buckets for `[$sort {t: 1}, $match {v}, $limit 7, $group]`,
    // measured 8.2.11, 2026-12-14).
    {
        let hoisted = crate::explain::hoist::hoist_runnable(ask.pipeline);
        let lead = hoisted
            .iter()
            .take_while(|s| stage_name(s) == "$match")
            .count();
        let named = |s: &Bson| {
            let mut paths = Vec::new();
            s.as_document()
                .and_then(|d| d.get_document("$match").ok())
                .is_some_and(|m| {
                    !m.contains_key("$expr")
                        && filter_paths(m, &mut paths)
                        && paths
                            .iter()
                            .all(|p| Some(root(p)) != meta.as_deref() && root(p) != time)
                })
        };
        // (Behind the sort on the meta field the cursor over the buckets is
        // the default index's, whose order the sort on time is no bounded
        // sort of: `[$sort {m}, $match {v}, $sort {t}]` reads 300 keys and
        // 300 buckets of 300, measured 8.2.11, 2026-12-16.)
        let sorted = maps_behind_time_sort(&hoisted[lead..], &time);
        if !by_meta
            && (lead > 0 || sorted.is_some())
            && lead < hoisted.len()
            && hoisted[..lead].iter().all(named)
        {
            if let Some(bounded) = bounded_sort_read(
                storage,
                &Ask {
                    pipeline: sorted.as_deref().unwrap_or(&hoisted[lead..]),
                    ..*ask
                },
                &time,
                &hoisted[..lead],
            )? {
                return Ok(Some((bounded, Vec::new())));
            }
        }
    }
    // A `$sort` on the time field alone with a `$limit` right behind it,
    // after a `$match` the optimizer moved ahead of it, is the bounded sort
    // too, which reads the buckets up to its bound (96 of 300 for `[$sort
    // {t: 1}, $match {v}, $limit 7]`, measured 8.2.11, 2026-12-14): not
    // modelled behind a `$match`, so the read is not counted here, rather
    // than counted as a read of every bucket.
    if crate::explain::hoist::hoist_runnable(ask.pipeline)
        .windows(2)
        .any(|w| {
            stage_name(&w[0]) == "$sort"
                && sorts_only_on(&w[0], &time)
                && stage_name(&w[1]) == "$limit"
        })
    {
        return Ok(None);
    }
    // `count_documents` sends an empty `$match` before its `$group`.
    let lead = ask
        .pipeline
        .iter()
        .take_while(|s| {
            matches!(s.as_document().and_then(|d| d.get("$match")), Some(Bson::Document(m)) if m.is_empty())
        })
        .count();
    let meta_group = ask
        .pipeline
        .get(lead)
        .is_some_and(|s| groups_on_meta(s, meta.as_deref()) || counts_stage(s))
        && ask.pipeline[lead + 1..].iter().all(fits);
    // A `$group` over the measurements, which mongod 8.2.11 runs in its
    // slot-based engine over the buckets it read: those it scanned with no
    // `$match` (measured 2026-11-30: five of five examined) or for one on
    // measurement fields (2026-11-27, the same), and those its default index over the buckets gave it for
    // one on the meta field (RM-363). A filter that names fields some other
    // way is read whole.
    let unsure = |m: &Document| {
        let mut paths = Vec::new();
        !filter_paths(m, &mut paths)
    };
    let matches = ask
        .pipeline
        .iter()
        .take_while(|s| stage_name(s) == "$match")
        .count();
    let scanned_whole = ask.pipeline[..matches].iter().all(|s| {
        matches!(s.as_document().and_then(|d| d.get("$match")), Some(Bson::Document(m)) if m.is_empty())
    });
    let distinct_meta = scanned_whole
        && ask
            .pipeline
            .get(matches)
            .is_some_and(|s| distinct_on_meta(s, meta.as_deref()));
    let measurement_group = !distinct_meta
        && ask.pipeline[..matches].iter().all(|s| {
            matches!(s.as_document().and_then(|d| d.get("$match")), Some(Bson::Document(m)) if !unsure(m))
        })
        && ask
            .pipeline
            .get(matches)
            .is_some_and(|s| stage_name(s) == "$group")
        && ask.pipeline[matches + 1..].iter().all(fits);
    let alone = meta_group || measurement_group;
    // mongod's optimizer moves a `$match` on a renamed field ahead of
    // the `$set` that renames it before it lays the buckets' read out.
    let laid_out = skips_behind_limits(crate::explain::hoist::hoist_runnable(ask.pipeline));
    let beside = if alone {
        None
    } else {
        let read_error = |e| crate::util::read_error_on_namespace(e, "aggregate", ask.ns);
        let own = match &fields {
            Some(f) => has_own_index(storage, ask, f).map_err(read_error)?,
            None => true,
        };
        group_beside(&laid_out, meta.as_deref(), &time, own, fits)
    };
    // Behind the sort on the meta field only the rows read by buffers of
    // measurements are modelled (`group_beside`).
    // With no blocking stage behind the `$match`es at all the cursor stage
    // reads the buckets in classic buffers of 32, 64, 128, ... buckets and
    // the unpacking stage filters their rows, so the stages behind it pull
    // as many as they need (`[$sort {m}, $match {v}, $limit 7]` reads 32 of
    // 300 buckets, the whole result 300; measured 8.2.11, 2026-12-16).
    // An inclusion `$project` with no `$match` beside it is absorbed into the
    // unpacking stage (`DocumentSourceInternalUnpackBucket::doOptimizeAt`,
    // r8.2.11) and reads the same buffers (96 keys for a first batch of 101,
    // 204 for the rest; measured 8.2.11, 2026-12-16). Beside a `$match` it is
    // the slot-based engine's, which reads a bucket at a time: not modelled.
    let no_match = !ask.pipeline.iter().any(|s| stage_name(s) == "$match");
    // The engine mongod runs it in: classic behind a stage SBE does not push
    // (`$set`, `$unset`...), whatever a `$match` and a `$project` beside it
    // would make of it.
    let classic_engine = by_meta
        && fields.as_ref().is_some_and(|f| {
            let mut whole = vec![Bson::Document(doc! { "$sort": {
                f.meta.clone().unwrap_or_default(): if backward { -1 } else { 1 }
            } })];
            whole.extend(crate::explain::hoist::hoist_runnable(ask.pipeline));
            !crate::explain::time_series_in_sbe(storage, ask.db, ask.coll, &whole, false)
        });
    let classic_rows = by_meta
        && beside.is_none()
        && !per_bucket
        && ask
            .pipeline
            .iter()
            .all(|s| {
                fits(s)
                    || matches!(stage_name(s), "$group" | "$count")
                    || ((no_match || classic_engine) && stage_name(s) == "$project")
            })
        // (A `$group` or `$count` behind a `$limit` pulls no more than the
        // limit passes: the read of the classic buffers it ends, 32 of 300
        // buckets for a `$limit` of 7, measured 8.2.11, 2026-12-16.)
        && !ask.pipeline.iter().any(|s| stage_name(s) == "$sort")
        && ask
            .pipeline
            .iter()
            .position(|s| matches!(stage_name(s), "$group" | "$count"))
            .is_none_or(|g| {
                ask.pipeline[..g].iter().any(|s| stage_name(s) == "$limit")
                    && !ask.pipeline[g + 1..]
                        .iter()
                        .any(|s| matches!(stage_name(s), "$group" | "$count"))
            })
        && (no_match || classic_engine || !only_projects)
        && (no_match || classic_engine || !ask.pipeline.iter().any(|s| project(s) || computes(s)));
    // A `$sort` behind the `$match`es, with only stages that read no fewer
    // buckets ahead of it, blocks: it pulls every measurement of the cursor
    // stage's read on its first call, and the read through the default index
    // is whole whatever stands behind it (300 keys and 300 buckets of 300
    // for `[$sort {m}, $match {v}, $sort {v}]`, `{t}`, `{m, v}`, either
    // direction, a `$limit` behind it or a `$match` that passes nothing;
    // measured 8.2.11, 2026-12-16).
    let blocked_by_sort = by_meta
        && beside.is_none()
        && !per_bucket
        && !only_projects
        && ask.pipeline.iter().all(fits)
        && !ask
            .pipeline
            .iter()
            .any(|s| matches!(stage_name(s), "$group" | "$count" | "$project"))
        && ask
            .pipeline
            .iter()
            .position(|s| stage_name(s) == "$sort")
            .is_some_and(|at| {
                ask.pipeline[..at]
                    .iter()
                    .all(|s| matches!(stage_name(s), "$match" | "$set" | "$addFields"))
            });
    // A `$match` on measurements and an inclusion `$project` behind the sort
    // are the slot-based engine's, which unpacks a bucket at a time as the
    // cursor asks (51 keys for a first batch of 101 rows of 2 a bucket, 249
    // for the rest; measured 8.2.11, 2026-12-16).
    let slot_rows = by_meta && per_bucket && !ask.in_union;
    // A `$match` on measurements, a `$limit` and an inclusion `$project`
    // behind the sort: the slot-based engine's rows, in buffers.
    let project_rows = if by_meta && beside.is_none() && !ask.in_union && !per_bucket {
        rows_through_project(&laid_out, meta.as_deref())
    } else {
        None
    };
    if by_meta
        && beside.is_none()
        && project_rows.is_none()
        && !classic_rows
        && !blocked_by_sort
        && !measurement_group
        && !slot_rows
    {
        return Ok(None);
    }
    let meta_group = alone || beside.is_some();
    // An inclusion `$project` among stages that stay classic: read through
    // the cursor stage, as one alone is (counted below, or not at all).
    let projected = !per_bucket
        && !ask.pipeline.iter().all(fits)
        && ask.pipeline.iter().any(|s| stage_name(s) == "$project")
        && ask
            .pipeline
            .iter()
            .all(|s| fits(s) || stage_name(s) == "$project");
    // (A `$group` or `$count` behind the `$limit` of classic rows: the stages
    // ahead of it are the classic engine's, as `classic_engine` found.)
    // (Not behind a `$skip` beside a `$match`: the optimizer swaps it into a
    // `$limit` of the sum, and mongod runs the stages up to the `$group` in the
    // slot-based engine, 16 of 300 buckets, not modelled.)
    let classic_group = classic_rows
        && ask
            .pipeline
            .iter()
            .any(|s| matches!(stage_name(s), "$group" | "$count"))
        && !ask.pipeline.iter().any(|s| stage_name(s) == "$skip");
    if !(per_bucket
        || only_projects
        || projected
        || meta_group
        || classic_group
        || ask.pipeline.iter().all(fits))
        || ask.pipeline.iter().any(mentions_meta)
    {
        return Ok(None);
    }
    // mongod rewrites a `$group` on the meta field that only counts to a
    // group over the buckets themselves, in the classic engine.
    // A copy at the end stays a stage of its own, unless only `$match`es
    // stand ahead of it: those the unpacking stage takes in the read.
    let mut user_len = ask.pipeline.len() - ask.kept.min(ask.pipeline.len());
    if ask.pipeline[..user_len]
        .iter()
        .all(|s| stage_name(s) == "$match")
    {
        user_len += ask.pipeline[user_len..]
            .iter()
            .take_while(|s| stage_name(s) == "$match")
            .count();
    }
    let mut hoisted = crate::explain::hoist::hoist_runnable(&ask.pipeline[..user_len]);
    let user_hoisted = hoisted.len();
    hoisted.extend(ask.pipeline[user_len..].iter().cloned());
    let sbe =
        crate::explain::sbe_pushdown(storage, ask.db, ask.coll, &hoisted, None, None).is_some();
    if !meta_group && !classic_group && sbe && project_rows.is_none() {
        return Ok(None);
    }
    let read_error = |e| crate::util::read_error_on_namespace(e, "aggregate", ask.ns);
    let default_index = storage
        .get_collection_options(ask.db, ask.coll)
        .ok()
        .and_then(|o| crate::timeseries::Fields::of(&o))
        .and_then(|f| f.default_index());
    let listed = storage.list_indexes(ask.db, ask.coll).map_err(read_error)?;
    let names: Vec<&str> = listed
        .iter()
        .filter_map(|spec| spec.get_str("name").ok())
        .collect();
    // The collection's own indexes (all but `_id_` and the default one),
    // by whether the buckets keep a copy of each the planner reads
    // (`ts_store::sync_bucket_indexes`, RM-701).
    let on_buckets: Vec<String> = storage
        .list_indexes(ask.db, &crate::ts_store::buckets_ns(ask.coll))
        .map_err(read_error)?
        .iter()
        .filter_map(|spec| spec.get_str("name").ok().map(String::from))
        .collect();
    let own: Vec<&Document> = listed
        .iter()
        .filter(|spec| {
            spec.get_str("name").is_ok_and(|name| {
                name != "_id_" && Some(name) != default_index.as_ref().map(|(n, _)| n.as_str())
            })
        })
        .collect();
    let copied = |spec: &Document| {
        crate::ts_store::built_on_buckets(spec)
            && spec
                .get_str("name")
                .is_ok_and(|n| on_buckets.iter().any(|b| b == n))
    };
    // The roots of the fields of the indexes the planner cannot read over
    // the buckets (a partial, collated or expiring one, a geo one).
    let unread_roots: Vec<String> = own
        .iter()
        .filter(|spec| !copied(spec))
        .flat_map(|spec| {
            spec.get_document("key")
                .map(|k| k.keys().map(|f| root(f).to_string()).collect::<Vec<_>>())
                .unwrap_or_default()
        })
        .collect();
    let planned_own = own.iter().any(|spec| copied(spec));
    // A dropped default index leaves nothing over the buckets.
    let default_index = default_index.filter(|(d, _)| names.contains(&d.as_str()));
    // An index of its own: a filter it cannot serve reads the buckets in
    // order through the cursor stage (measured 8.2.11: 2,303 after the
    // delete with `{v: 1}` beside an unindexed filter, and beside
    // `{v: {$gte: 0}}`, which is a collection scan to its planner, RM-701).
    // A filter that names the field of an index this server does not read
    // over the buckets, or a filter whose fields are not plain paths, is
    // read whole.
    if !own.is_empty() {
        let filter = crate::explain::pipeline_canonical(ask.coll, &ask.pipeline[..user_len]).filter;
        let mut paths = Vec::new();
        if !filter_paths(&filter, &mut paths)
            || paths
                .iter()
                .any(|p| unread_roots.iter().any(|r| r == root(p)))
        {
            return Ok(None);
        }
    }
    // A hint to an index over the buckets, by name or by key, is mongod's
    // scan of it (measured 8.2.11: 1,279 after the delete for the default
    // one, as the meta filter of RM-457). Any other hint reads at the
    // command. `{$natural: 1}` reads the buckets in order, as no hint does
    // (2,303), and `{$natural: -1}` last to first (RM-918).
    let natural = crate::argtypes::natural_direction(ask.hint);
    // The index a hint names, among those the buckets keep.
    let hinted_index = |hint: &Bson| -> Option<String> {
        if let Some((name, key)) = &default_index {
            if hints_index(hint, name, key) {
                return Some(name.clone());
            }
        }
        own.iter().filter(|spec| copied(spec)).find_map(|spec| {
            let name = spec.get_str("name").ok()?;
            let key = spec.get_document("key").ok()?;
            hints_index(hint, name, key).then(|| name.to_string())
        })
    };
    let hinted = match ask.hint {
        None => None,
        Some(_) if natural.is_some() => None,
        Some(hint) => match hinted_index(hint) {
            Some(name) => Some(name),
            None => return Ok(None),
        },
    };
    let default_index = default_index.map(|(name, _)| name);
    let filter = crate::explain::pipeline_canonical(ask.coll, &ask.pipeline[..user_len]).filter;
    // Under a collation the buckets are read in order through the cursor
    // stage, as with none (measured 8.2.11: 2,303 after the delete, RM-701),
    // each batch matched under it. `control.min` / `control.max` compare
    // without the collation, so mongod derives no bucket predicate from a
    // string comparison then: it bounds nothing (measured 8.2.11,
    // 2026-11-28: 1,023 after the delete for `s >= "s500"`, 255 beside
    // `{v: 1}`, 1,151 beside a meta filter).
    let bounding = match ask.collation {
        Some(_) => without_strings(&filter, meta.as_deref()),
        None => filter.clone(),
    };
    // A sub-pipeline of a union has lost `assumeNoMixedSchemaData`, so an
    // `$exists` has no predicate on the buckets and prunes none
    // (`createPredicatesOnBucketLevelField`, r8.2.11: 3000 measurements in 61
    // buckets, `x: {$lt: 9}, s: {$exists: true}` beside no field `s` counts
    // 25, as a read of every bucket does).
    let bounding = if ask.in_union {
        without_exists(&bounding)
    } else {
        bounding
    };
    let Some(mut scan) =
        crate::ts_buckets::BucketScan::of(storage, ask.db, ask.coll, ask.ns, &bounding)?
    else {
        return Ok(None);
    };
    scan.run_in_sbe(
        !ask.in_union
            && crate::explain::time_series_in_sbe(storage, ask.db, ask.coll, &hoisted, sbe),
    );
    // A filter on the meta field is mongod's scan of the default index
    // over the buckets (RM-457).
    // (a hint, a `$natural` one among them, settles the access: RM-363)
    // Under a collation only a meta filter that compares with no string
    // keeps its bounds (measured 8.2.11, 2026-11-28: `m < 40` beside a
    // string filter, 1,151 after the delete, RM-701).
    let through = |name: &str,
                   bounds: Option<crate::ts_buckets::UnionScan>,
                   scan: crate::ts_buckets::BucketScan| {
        scan.through_index(storage, name, bounds)
            .map_err(read_error)
    };
    // A filter on the meta field is the default index's scan, or, where
    // the time field bounds the bucket `_id` too, mongod's trial between
    // it and the clustered scan (RM-810): its planner's, as with indexes of
    // its own.
    let planned_default =
        ask.hint.is_none() && default_index.is_some() && scan.filters_meta() && !planned_own;
    // A hint to an index is the planner's scan of it, within the bounds the
    // filter gives (measured 8.2.11, 2026-11-30: one of five buckets for
    // `m: 1` under `m_1_t_1`), and a `$natural` one reads every bucket and
    // no key, whatever index the filter could use (RM-363).
    let natural_hint = natural.is_some();
    scan.read_backward(natural == Some(-1) || (by_meta && backward));
    let scan = if natural_hint {
        scan
    } else if by_meta {
        // The sort's order is the default index's: a scan of it whole, or
        // within the bounds a filter on the meta field gives it (50 keys for
        // `m < 50`; measured 8.2.11, 2026-12-16).
        match default_index.as_deref() {
            Some(name) if !planned_own && hinted.is_none() => {
                let bounds = if scan.filters_meta() {
                    let planned = crate::explain::bucket_access(
                        storage,
                        ask.db,
                        &crate::ts_store::buckets_ns(ask.coll),
                        scan.bucket_filter(),
                        &[name.to_string()],
                        None,
                        ask.collation,
                    )?;
                    match planned.access {
                        crate::explain::BucketAccess::Index(n, bounds)
                            if n == name && !planned.contested =>
                        {
                            bounds
                        }
                        // An `$or` with a branch no index bounds is a filter
                        // on the whole index, read in the sort's order
                        // (measured 8.2.11, 2026-12-16: 32 keys of 300 for
                        // `[$sort {m}, $match {$or: [{v}, {m}]}, $limit 7]`).
                        crate::explain::BucketAccess::Scan
                            if scan.bucket_filter().contains_key("$or") =>
                        {
                            None
                        }
                        _ => return Ok(None),
                    }
                } else {
                    None
                };
                match through(name, bounds, scan)? {
                    Some(scan) => scan,
                    None => return Ok(None),
                }
            }
            _ => return Ok(None),
        }
    } else if planned_own || planned_default || hinted.is_some() {
        // With indexes of its own the buckets' access is mongod's planner's:
        // the index it takes, or a scan of the buckets (RM-701).
        let mut readable: Vec<String> = own
            .iter()
            .filter(|spec| copied(spec))
            .filter_map(|spec| spec.get_str("name").ok().map(String::from))
            .collect();
        readable.extend(default_index.clone());
        let planned = crate::explain::bucket_access(
            storage,
            ask.db,
            &crate::ts_store::buckets_ns(ask.coll),
            scan.bucket_filter(),
            &readable,
            hinted.as_deref(),
            ask.collation,
        )?;
        let mut scan = scan;
        scan.buffer_trial(planned.buffered);
        if planned.contested {
            scan.contested();
        }
        match planned.access {
            crate::explain::BucketAccess::Scan => scan,
            crate::explain::BucketAccess::Index(name, bounds) => {
                match through(&name, bounds, scan)? {
                    Some(scan) => scan,
                    None => return Ok(None),
                }
            }
            crate::explain::BucketAccess::Union(children) => {
                match scan.through_union(storage, &children).map_err(read_error)? {
                    Some(scan) => scan,
                    None => return Ok(None),
                }
            }
            crate::explain::BucketAccess::Unsure => return Ok(None),
        }
    } else {
        // No index answers the filter (the default one dropped, or no meta
        // field in it): mongod reads the buckets in order (measured 8.2.11:
        // 2,303 after the delete).
        scan
    };
    let mut scan = scan;
    scan.limit_buckets(bucket_limit(ask.pipeline, meta.as_deref()));
    let plain_scan = scan.plain() || scan.one_index_scan();
    let scan_leaves = scan.index_scans();
    let plain_sbe_scan = scan.plain_in_sbe();
    let one_index_sbe = scan.one_index_in_sbe();
    // A `$limit` before the `$group` ends the read once it has passed its
    // count: the stages up to the last one are a cursor of their own, which
    // the rest reads whole (measured 8.2.11, 2026-11-30: 32 of 300 buckets
    // for a `$skip` and a `$limit`). A `$sort` among them blocks there.
    // (The stages as mongod's optimizer lays them out, where it merges two
    // `$limit`s into the smaller and two `$match`es into one.)
    let order = &laid_out;
    // The rows the `$match`es pass fill the cursor stage's buffers, which
    // the stages behind (a `$limit` among them) pull as the batch asks.
    if let Some(filters) = project_rows.clone() {
        if !one_index_sbe || ask.collation.is_some() || ask.hint.is_some() {
            return Ok(None);
        }
        scan.count_rows(filters);
    }
    let split = beside.and_then(|at| {
        let last = order[..at]
            .iter()
            .rposition(|s| stage_name(s) == "$limit")?;
        (!order[..last].iter().any(|s| stage_name(s) == "$sort")).then_some(last + 1)
    });
    // A `$group` or `$count` behind the classic rows' `$limit`: the stages up
    // to the `$limit` are a cursor of their own, read in the classic buffers
    // until it is filled, and the blocking stage takes what it passed.
    let split = split.or_else(|| {
        if !classic_group {
            return None;
        }
        let g = order
            .iter()
            .position(|s| matches!(stage_name(s), "$group" | "$count"))?;
        let l = order[..g].iter().rposition(|s| stage_name(s) == "$limit")?;
        Some(l + 1)
    });
    // After a `$match` on measurements the `$limit` is not pushed below the
    // unpacking: the slot-based plan of the buckets and the `$match` fills
    // the cursor stage's buffers of rows (`BucketScan::count_rows`). With a
    // `$sort` behind the `$limit` the plan is the classic engine's, which
    // reads the buckets a buffer of 32 at a time.
    // (A blocking `$sort` ahead of the last `$limit` reads every bucket and
    // is no cursor of rows: the generic read below counts it.)
    let rows_shape = beside.is_some_and(|at| {
        order[..at]
            .iter()
            .rposition(|s| stage_name(s) == "$limit")
            .is_some_and(|last| {
                order[..last]
                    .iter()
                    .any(|s| stage_name(s) == "$match" && !matches_meta_only(s, meta.as_deref()))
                    && !order[..last].iter().any(|s| stage_name(s) == "$sort")
            })
    });
    if rows_shape {
        // A `$sort` on the time field behind the last `$limit` leaves the
        // slot-based engine as the `$sort` that ends the read does: the
        // buckets are read through the cursor stage's buffers of 32 (32 of
        // 300, measured 2026-12-14, with a `$group` behind it too).
        let sorted = beside.is_some_and(|at| {
            stage_name(&order[at]) == "$sort"
                || order[..at]
                    .iter()
                    .rposition(|s| stage_name(s) == "$limit")
                    .is_some_and(|last| {
                        order[last + 1..at]
                            .iter()
                            .any(|s| stage_name(s) == "$sort" && sorts_only_on(s, &time))
                    })
        });
        // (With a `$group` behind it the pipeline was a candidate for the
        // slot-based engine, which the `$sort` on time leaves.)
        if sorted {
            scan.run_in_sbe(false);
        }
        let reads = if sorted {
            scan.plain() || scan.one_index_scan()
        } else {
            plain_sbe_scan || one_index_sbe
        };
        if split.is_none() || !reads || ask.collation.is_some() || ask.hint.is_some() {
            return Ok(None);
        }
        if !sorted {
            let filters = order[..split.unwrap_or(0)]
                .iter()
                .filter_map(|s| match s.as_document().and_then(|d| d.get("$match")) {
                    Some(Bson::Document(m)) => Some(m.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            scan.count_rows(filters);
        }
    }
    if let Some(split) = split {
        let (head, rest) = order.split_at(split);
        let head = AggStream::new(
            Feed::Buckets(Box::new(scan)),
            Some(FIRST_BUFFER),
            head.to_vec(),
            ask,
        );
        let mut cursor = AggStream::new(
            Feed::Union(Box::new(head)),
            Some(FIRST_BUFFER),
            rest.to_vec(),
            ask,
        );
        cursor.whole = true;
        return Ok(Some((cursor, Vec::new())));
    }
    // A classic read of the buckets in order, through stages whose calls are
    // counted, counts its interrupt checks as mongod's `$cursor` and
    // `$_internalUnpackBucket` do (RM-1101): the stages as mongod's
    // optimizer leaves them (a `$match` moved ahead of the stages that do
    // not write what it reads).
    // A `$sort`, `$group` or `$count` behind the unpacking blocks: it pulls
    // every measurement on its first `getNext` (`block_on`).
    let blocks_at = hoisted
        .iter()
        .position(|s| matches!(stage_name(s), "$sort" | "$group" | "$count"))
        .unwrap_or(hoisted.len());
    let (front, tail) = hoisted.split_at(blocks_at);
    // (A blocking stage behind an index scan of the buckets is not modelled:
    // a meta filter lets `rewriteGroupStage` count the buckets themselves.)
    let counted = plain_scan
        && !(scan_leaves > 0 && !tail.is_empty())
        && !per_bucket
        && front
            .iter()
            .all(|s| TIME_SERIES_COUNTED.contains(&stage_name(s)))
        && tail.iter().all(|s| {
            matches!(
                stage_name(s),
                "$sort"
                    | "$group"
                    | "$count"
                    | "$limit"
                    | "$skip"
                    | "$addFields"
                    | "$set"
                    | "$match"
                    | "$unwind"
                    | "$project"
                    | "$unset"
            )
                // A `$sort` on the time field alone is the bounded sort over
                // buckets (`$_internalBoundedSort`): not modelled.
                && (stage_name(s) != "$sort" || !sorts_only_on(s, &time))
        })
        && counts_blocking(tail)
        // A stage that reads or writes the meta field has parts pushed
        // below the unpacking (`extractProjectForPushDown`,
        // `pushDownComputedMetaProjection`): not modelled.
        && !hoisted
            .iter()
            .filter(|s| stage_name(s) != "$match")
            .any(|s| names_field(s, meta.as_deref()));
    if projected && !only_projects && !counted && project_rows.is_none() {
        return Ok(None);
    }
    // A `$group` (or a `$count`, which is one and a `$project`) the
    // slot-based engine runs over the unpacked buckets, with classic stages
    // after it: the cursor stage reads its groups and the stages tick for
    // each (`$cursor` over a `GROUP` of `UNPACK_TS_BUCKET`).
    let group_at = ask
        .pipeline
        .iter()
        .position(|s| matches!(stage_name(s), "$group" | "$count"));
    if let Some(g) = group_at.filter(|&g| {
        (plain_sbe_scan || (by_meta && one_index_sbe))
            && !per_bucket
            && !only_projects
            && ask.collation.is_none()
            && ask.pipeline[..g].iter().all(|s| stage_name(s) == "$match")
            && (stage_name(&ask.pipeline[g]) == "$count" || g + 1 < ask.pipeline.len())
            && (stage_name(&ask.pipeline[g]) == "$count"
                || blocks_groupwise(&ask.pipeline[g], &time).is_some())
            && ask.pipeline[g + 1..].iter().all(|s| {
                TIME_SERIES_COUNTED.contains(&stage_name(s))
                    || matches!(
                        stage_name(s),
                        "$sort" | "$group" | "$count" | "$limit" | "$skip" | "$match" | "$unwind"
                    )
            })
    }) {
        let (group, mut rest): (Bson, Vec<Bson>) = match ask.pipeline[g]
            .as_document()
            .and_then(|d| d.get_str("$count").ok())
        {
            Some(name) => (
                Bson::Document(doc! { "$group": { "_id": Bson::Null, name: { "$sum": 1 } } }),
                vec![Bson::Document(doc! { "$project": { "_id": 0, name: 1 } })],
            ),
            None => (ask.pipeline[g].clone(), Vec::new()),
        };
        rest.extend(ask.pipeline[g + 1..].iter().cloned());
        let mut head_stages: Vec<Bson> = ask.pipeline[..g].to_vec();
        head_stages.push(group.clone());
        crate::explain::planned_collection_scan();
        let mut head = AggStream::new(
            Feed::Buckets(Box::new(scan)),
            Some(FIRST_BUFFER),
            head_stages,
            ask,
        );
        head.modelled = true;
        head.counted = true;
        head.sbe = true;
        head.unpacks = true;
        head.cursor_stage = false;
        head.whole = true;
        head.group_rows = blocks_groupwise(&group, &time) == Some(false);
        head.agg_rows = blocks_groupwise(&group, &time) == Some(true);
        head.nested = true;
        let blocks_at = rest
            .iter()
            .position(|s| matches!(stage_name(s), "$sort" | "$group" | "$count"))
            .unwrap_or(rest.len());
        let (front_r, tail_r) = rest.split_at(blocks_at);
        let mut outer = AggStream::new(
            Feed::Union(Box::new(head)),
            Some(FIRST_BUFFER),
            front_r.to_vec(),
            ask,
        );
        outer.modelled = true;
        outer.counted = true;
        outer.cursor_stage = true;
        outer.sbe_head = true;
        if !tail_r.is_empty() {
            outer.block_on(tail_r);
        }
        return Ok(Some((outer, Vec::new())));
    }
    let mut cursor = AggStream::new(
        Feed::Buckets(Box::new(scan)),
        Some(if per_bucket { 1 } else { FIRST_BUFFER }),
        if counted {
            front.to_vec()
        } else {
            ask.pipeline.to_vec()
        },
        ask,
    );
    cursor.per_bucket = per_bucket;
    // A `$group` the slot-based engine runs over the buckets (with the
    // `$match`es ahead of it) has no cursor stage and no stage whose calls
    // the checker counts: its checks are the locks' and the planner's.
    let slot_based = plain_sbe_scan
        && !per_bucket
        && !only_projects
        && ask.collation.is_none()
        && hoisted
            .last()
            .is_some_and(|s| stage_name(s) == "$group" && blocks_groupwise(s, &time).is_some())
        && hoisted[..hoisted.len() - 1]
            .iter()
            .all(|s| stage_name(s) == "$match");
    // The same engine runs a `$match` and a `$project` over the buckets:
    // no cursor stage, and the rows come through `block_to_row`.
    let rows_in_sbe = per_bucket && plain_sbe_scan && ask.collation.is_none();
    if rows_in_sbe {
        cursor.block_rows = true;
    }
    // A `$group` the block-processing builder does not take reads its input
    // a row at a time, behind the `block_to_row` that ticks for each.
    let mode = hoisted.last().and_then(|s| blocks_groupwise(s, &time));
    cursor.group_rows = slot_based && mode == Some(false);
    cursor.agg_rows = slot_based && mode == Some(true);
    if slot_based || rows_in_sbe {
        crate::explain::planned_collection_scan();
        cursor.modelled = true;
        cursor.counted = true;
        cursor.sbe = true;
        cursor.unpacks = true;
        cursor.cursor_stage = false;
    }
    if counted {
        crate::explain::planned_scans(scan_leaves);
        cursor.modelled = true;
        cursor.counted = true;
        cursor.unpacks = true;
        cursor.bucket_level = front.is_empty() && tail.first().is_some_and(counts_buckets);
        // The unpacking stage takes the `$match`es that follow it in as its
        // event filter, and then the exclusion projection after them
        // (`DocumentSourceInternalUnpackBucket::doOptimizeAt`): they are no
        // stages of their own. A `$match` behind the projection stays one
        // (`hasAlreadyAbsorbedProjectSpec`).
        let matches = hoisted[..user_hoisted]
            .iter()
            .take_while(|s| stage_name(s) == "$match")
            .count();
        // (`_eventFilter` bars the projection, `hasAlreadyAbsorbedProjectSpec`
        // the `$match`: one or the other.)
        let projects = hoisted[matches..]
            .iter()
            .take_while(|s| {
                matches == 0
                    && (stage_name(s) == "$unset"
                        || s.as_document()
                            .and_then(|d| d.get("$project"))
                            .is_some_and(excludes_only))
            })
            .count();
        // The first stage an inclusion `$project` is the unpacking stage's
        // own (`internalizeProject`): no stage of its own either.
        let internalized = matches == 0
            && projects == 0
            && hoisted.first().is_some_and(|s| {
                project(s)
                    && s.as_document()
                        .and_then(|d| d.get_document("$project").ok())
                        .is_some_and(|spec| spec.keys().all(|k| !k.contains('.')))
            });
        cursor.in_plan = matches + projects + usize::from(internalized);
        if !tail.is_empty() {
            cursor.block_on(tail);
        }
    }
    // A `$sort` or a `$group` blocks: it runs once over every bucket the
    // cursor stage unpacked, which mongod counts examined (five of five,
    // RM-363).
    cursor.whole = ask
        .pipeline
        .iter()
        .any(|s| matches!(stage_name(s), "$sort" | "$group" | "$count"));
    Ok(Some((cursor, Vec::new())))
}

/// The sort of a `$sort` on the time field alone, `1` or `-1`.
fn time_sort_direction(stage: &Bson, time: &str) -> Option<i32> {
    let sort = stage.as_document()?.get_document("$sort").ok()?;
    if sort.len() != 1 {
        return None;
    }
    match sort.get(time)? {
        Bson::Int32(1) => Some(1),
        Bson::Int32(-1) => Some(-1),
        Bson::Int64(1) => Some(1),
        Bson::Int64(-1) => Some(-1),
        Bson::Double(d) if *d == 1.0 => Some(1),
        Bson::Double(d) if *d == -1.0 => Some(-1),
        _ => None,
    }
}

/// A `$sort` on the time field alone over a time-series collection, which
/// mongod's `PipelineD::performBoundedSortOptimization` replaces with
/// `$_internalBoundedSort`: the planner is asked for a traversal of the
/// clustered collection in the sort's direction (`createTimeSeriesTraversal
/// Preference`), and a collection scan that agrees with the sort lets the
/// stage take the buckets' own `control.min.<time>` as the bound on every
/// document still to come (`supportsSort`). A descending sort reads the
/// buckets backward, whose bound is the bucket's minimum plus the span a
/// bucket covers, with a `$match` on the span ahead of the unpacking stage.
/// The slot-based engine does not take a pipeline that sorts on time.
/// `None` for any other pipeline.
fn bounded_sort_read(
    storage: &dyn Storage,
    ask: &Ask,
    time: &str,
    lead: &[Bson],
) -> Result<Option<AggStream>, CommandError> {
    let Some(stage) = ask.pipeline.first() else {
        return Ok(None);
    };
    let Some(direction) = time_sort_direction(stage, time) else {
        return Ok(None);
    };
    // The stages after the sort: its `$limit`, which it takes in, then
    // stages that pass on a document for each.
    let mut rest = &ask.pipeline[1..];
    let limit = match rest.first().filter(|s| stage_name(s) == "$limit") {
        Some(l) => {
            rest = &rest[1..];
            match stage_count(l) {
                Some(n) if n > 0 => Some(n),
                _ => return Ok(None),
            }
        }
        None => None,
    };
    // A `$group` or `$count` takes in all the sort returns, so what comes
    // after it does not bear on the sort.
    let blocking = rest
        .iter()
        .position(|s| stage_name(s) == "$group" || counts_stage(s));
    let (rest, after) = rest.split_at(blocking.unwrap_or(rest.len()));
    if !rest
        .iter()
        .all(|s| maps_one_to_one(s) || (limit.is_none() && stage_name(s) == "$skip"))
        || !counts_blocking(after)
    {
        return Ok(None);
    }
    // A `$natural` hint that agrees with the sort is the traversal the
    // planner was asked for; any other hint decides the plan.
    let natural = crate::argtypes::natural_direction(ask.hint);
    if ask.hint.is_some() && natural != Some(direction) {
        return Ok(None);
    }
    if ask.collation.is_some() {
        return Ok(None);
    }
    let read_error = |e| crate::util::read_error_on_namespace(e, "aggregate", ask.ns);
    // An index of the collection's own over the time field can serve the
    // sort instead (not modelled); the others have no predicate to serve.
    let default_name = storage
        .get_collection_options(ask.db, ask.coll)
        .ok()
        .and_then(|o| crate::timeseries::Fields::of(&o))
        .and_then(|f| f.default_index())
        .map(|(name, _)| name);
    let listed = storage.list_indexes(ask.db, ask.coll).map_err(read_error)?;
    if listed.iter().any(|spec| {
        spec.get_str("name")
            .is_ok_and(|n| n != "_id_" && Some(n) != default_name.as_deref())
            && spec.get_document("key").is_ok_and(|k| {
                k.keys()
                    .any(|f| root(f) == time || f.starts_with("control."))
            })
    }) {
        return Ok(None);
    }
    // The `$match`es ahead of the sort: the buckets' predicate, and the rows'.
    let filter = crate::explain::pipeline_canonical(ask.coll, lead).filter;
    let rows: Vec<Document> = lead
        .iter()
        .filter_map(|s| s.as_document()?.get_document("$match").ok().cloned())
        .collect();
    let Some(mut scan) =
        crate::ts_buckets::BucketScan::of(storage, ask.db, ask.coll, ask.ns, &filter)?
    else {
        return Ok(None);
    };
    scan.read_backward(direction < 0);
    let span_ms = scan.span_ms();
    // The `$match`es ahead of it read theirs once the bucket is unpacked.
    let mut filtered = Vec::new();
    let kept = secantus_core::bounded_sort::kept_fields(&ask.pipeline[1..], time)
        .filter(|_| rows.iter().all(|m| filter_paths(m, &mut filtered)))
        .map(|mut kept| {
            kept.extend(filtered.iter().map(|p| root(p).to_string()));
            kept
        });
    scan.keep(kept.clone());
    // A `$group` or `$count` after the limited sort pulls every document
    // the sort emits on its first `getNext`: the sort and what maps its
    // documents one to one are a cursor of their own, which the rest reads
    // whole, as for a `$limit` ahead of a `$group` (RM-363).
    let stages: Vec<Bson> = std::iter::once(stage.clone())
        .chain(rest.iter().cloned())
        .collect();
    let mut cursor = AggStream::new(
        Feed::Buckets(Box::new(scan)),
        Some(FIRST_BUFFER),
        stages,
        ask,
    );
    secantus_core::memlimit::note_sort_stage();
    cursor.modelled = true;
    cursor.counted = true;
    cursor.unpacks = true;
    // The sort's documents are the stages after it's to run.
    cursor.start = 1;
    cursor.bounded = Some(BoundedSort {
        limit,
        sorted: 0,
        time: time.to_string(),
        ascending: direction > 0,
        span_ms,
        held: secantus_core::bounded_sort::BoundedSorter::new(direction < 0, limit),
        kept,
        min: None,
        done: false,
    });
    cursor.bounded_rows = rows;
    if after.is_empty() {
        return Ok(Some(cursor));
    }
    let mut outer = AggStream::new(
        Feed::Union(Box::new(cursor)),
        Some(FIRST_BUFFER),
        after.to_vec(),
        ask,
    );
    outer.whole = true;
    Ok(Some(outer))
}

/// mongod's `BoundedSorter` (`sorter_template_defs.h`) behind
/// `$_internalBoundedSort`: each document added gives a bound on those still
/// to arrive, and the smallest document held is returned once it is below the
/// tightest bound seen, or when the input is over.
struct BoundedSort {
    /// A `$limit` right behind the sort, which the sorter takes in.
    limit: Option<usize>,
    /// The documents it has returned.
    sorted: usize,
    time: String,
    ascending: bool,
    /// The span a bucket covers, in milliseconds.
    span_ms: i64,
    /// The fields the pipeline keeps of a document, which are what the sort
    /// counts of it; `None`: all of them.
    kept: Option<std::collections::BTreeSet<String>>,
    held: secantus_core::bounded_sort::BoundedSorter,
    /// The tightest bound, in the sort's order.
    min: Option<i64>,
    done: bool,
}

impl BoundedSort {
    /// A time, as the sort compares it.
    fn ordered(&self, t: i64) -> i64 {
        if self.ascending {
            t
        } else {
            t.saturating_neg()
        }
    }

    /// `BoundedSorter::add`: the bound is the bucket's minimum time, plus
    /// the span when the buckets were read backward.
    /// `fields` is how many the bucket has beside its meta field, of those
    /// the pipeline keeps.
    fn add(
        &mut self,
        mut doc: Document,
        mut blob: Vec<u8>,
        (bucket_min, fields): (i64, usize),
    ) -> Result<(), CommandError> {
        let key = match doc.get(&self.time) {
            Some(Bson::DateTime(t)) => t.timestamp_millis(),
            _ => 0,
        };
        let bound = if self.ascending {
            bucket_min
        } else {
            bucket_min.saturating_add(self.span_ms)
        };
        let bound = self.ordered(bound);
        if self.min.is_none_or(|m| m < bound) {
            self.min = Some(bound);
        }
        if let Some(kept) = &self.kept {
            let whole = doc.len();
            doc = doc.into_iter().filter(|(k, _)| kept.contains(k)).collect();
            if doc.len() < whole {
                blob = crate::bsondoc::to_vec(&doc)
                    .map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))?;
            }
        }
        let size = secantus_core::bounded_sort::unpacked_size(&doc, fields);
        self.held
            .add(self.ordered(key), blob, size, bucket_min)
            .map_err(crate::aggregate::budget_error)
    }

    /// `BoundedSorter::getState`: a document is ready, or the sorter waits
    /// for input, or it is done.
    fn state(&self) -> SorterState {
        if self.limit.is_some_and(|l| l == self.sorted) {
            return SorterState::Done;
        }
        if self.done {
            return if self.held.least().is_none() {
                SorterState::Done
            } else {
                SorterState::Ready
            };
        }
        let Some(least) = self.held.least() else {
            return SorterState::Wait;
        };
        if self.min.is_some_and(|m| least < m) {
            SorterState::Ready
        } else {
            SorterState::Wait
        }
    }
}

enum SorterState {
    Wait,
    Ready,
    Done,
}

/// Whether `stage`, a `$group` the slot-based engine runs over unpacked
/// buckets, is built for block processing
/// (`SlotBasedStageBuilder::buildGroupImplBlock`, r8.2.11): every accumulator
/// has block builders (`$sum`, `$min`, `$max`, `$avg`, `$count`) and the key
/// and the accumulators' inputs vectorize. Else it is built a row at a time
/// behind a `block_to_row` of its input. `None` where whether an expression
/// vectorizes is not known here.
fn blocks_groupwise(stage: &Bson, time: &str) -> Option<bool> {
    let group = stage.as_document()?.get_document("$group").ok()?;
    let mut block = true;
    let mut seen: Vec<Option<bool>> = vec![group.get("_id").and_then(vectorizes)];
    for (_, acc) in group.iter().filter(|(k, _)| *k != "_id") {
        let (op, arg) = acc
            .as_document()
            .filter(|a| a.len() == 1)
            .and_then(|a| a.iter().next())?;
        match op.as_str() {
            "$sum" | "$min" | "$max" | "$avg" => seen.push(vectorizes(arg)),
            "$count" => {}
            // Block builders too (`buildAccumBlockExprsTopBottomN`): the
            // output and the sort key each have to vectorize.
            "$top" | "$bottom" | "$topN" | "$bottomN" => {
                seen.push(Some(top_bottom_vectorizes(arg, time)?));
            }
            _ => block = false,
        }
    }
    if seen.contains(&Some(false)) {
        block = false;
    }
    if block && seen.iter().any(Option::is_none) {
        return None;
    }
    Some(block)
}

/// Whether the inputs of a `$top`, `$bottom`, `$topN` or `$bottomN` vectorize
/// (`buildAccumBlockExprsTopBottomN`, r8.2.11): its `output` (each element of
/// an array literal on its own) and its sort key. A sort of one undotted part
/// is `getSortKeyAsc` / `getSortKeyDesc` of the field's slot
/// (`generateSortTraverse` at the last level), which the vectorizer turns into
/// `valueBlockGetSortKey{Asc,Desc}`; a dotted part is a `traverseP` over the
/// top-level field, which it does not take.
///
/// A sort of several parts adds the parallel-arrays check
/// (`buildSortKeys`, `gen_helpers.cpp`) to the first key as
/// `if(check, key, fail(...))`. Each part's test is
/// `not(fillEmpty(isArray(slot), false))`, and the optimizer, told that the
/// time field's slot holds dates (`makeTsBucketToCellBlock`), folds the test
/// of that one to `true`. For two parts the check is `or(t0, t1)`: with the
/// time field first `ExpressionConstEval` folds `true || rhs` to `true` and
/// nothing is left to vectorize, but with it second the node is
/// `or(block, true)`, which it does not fold (only `lhs || false`) and
/// `Vectorizer::vectorizeLogicalOp` refuses ("reject vectorization of scalar
/// vs vector"): the whole `$group` is built a row at a time. For three parts
/// or more the check is `lte(add(cmp3w(isArray(p), false)...), 1)`, an
/// arithmetic node, which takes a block beside a scalar. A path under a
/// common prefix or the whole document is `generateCheapSortKey`: not worked
/// out here (`None`).
fn top_bottom_vectorizes(arg: &Bson, time: &str) -> Option<bool> {
    let spec = arg.as_document()?;
    let sort = spec.get_document("sortBy").ok()?;
    let output = spec.get("output")?;
    if sort.is_empty() || sort.len() > 3 {
        return None;
    }
    let mut dotted = false;
    for (field, dir) in sort {
        if !matches!(dir, Bson::Int32(1 | -1) | Bson::Int64(1 | -1)) || field.is_empty() {
            return None;
        }
        dotted |= field.contains('.');
    }
    // The check's second operand is the time field's: a scalar.
    let scalar_or = sort.len() == 2 && sort.keys().nth(1).is_some_and(|k| k == time);
    // An object literal is built by `makeBsonObj` over its fields, a function
    // the vectorizer has no block form of: the builder falls back to rows.
    let value = if matches!(output, Bson::Document(d) if d.keys().all(|k| !k.starts_with('$'))) {
        false
    } else {
        vectorizes(output)?
    };
    Some(value && !dotted && !scalar_or)
}

/// Whether the slot-based engine vectorizes expression `e` over blocks: an
/// undotted field path or a constant does, a dotted path does not (block
/// processing has no dotted references to block data), and arithmetic over
/// those does. `None` for anything else.
fn vectorizes(e: &Bson) -> Option<bool> {
    match e {
        Bson::String(s) if s.starts_with("$$") => None,
        Bson::String(s) if s.starts_with('$') => Some(!s[1..].contains('.')),
        Bson::String(_)
        | Bson::Null
        | Bson::Boolean(_)
        | Bson::Int32(_)
        | Bson::Int64(_)
        | Bson::Double(_) => Some(true),
        Bson::Array(items) => items
            .iter()
            .try_fold(true, |all, v| Some(all && vectorizes(v)?)),
        Bson::Document(d) if d.keys().all(|k| !k.starts_with('$')) => d
            .values()
            .try_fold(true, |all, v| Some(all && vectorizes(v)?)),
        Bson::Document(d) if d.len() == 1 => {
            let (op, args) = d.iter().next()?;
            matches!(
                op.as_str(),
                "$add"
                    | "$subtract"
                    | "$multiply"
                    | "$divide"
                    | "$mod"
                    | "$abs"
                    | "$ceil"
                    | "$floor"
            )
            .then(|| vectorizes(args))?
        }
        _ => None,
    }
}

/// Whether a `$sort` has no key but `name`.
fn sorts_only_on(stage: &Bson, name: &str) -> bool {
    stage
        .as_document()
        .and_then(|d| d.get_document("$sort").ok())
        .is_some_and(|d| d.len() == 1 && d.keys().all(|k| root(k) == name))
}

/// A `$count`, or a `$group` of a constant `_id` that only counts
/// (`{$sum: 1}`), as `rewriteGroupStage` rewrites over the buckets' own
/// `control.count`, in place of the unpacking stage that stood ahead of it.
fn counts_buckets(stage: &Bson) -> bool {
    let Some(d) = stage.as_document() else {
        return false;
    };
    if d.contains_key("$count") {
        return true;
    }
    let Ok(group) = d.get_document("$group") else {
        return false;
    };
    let constant = match group.get("_id") {
        Some(Bson::Null | Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_)) => {
            true
        }
        Some(Bson::String(s)) => !s.starts_with('$'),
        _ => false,
    };
    constant
        && group.iter().filter(|(k, _)| *k != "_id").all(|(_, acc)| {
            acc.as_document()
                .filter(|a| a.len() == 1)
                .and_then(|a| a.get("$sum"))
                .is_some_and(|v| {
                    matches!(v, Bson::Int32(1) | Bson::Int64(1))
                        || matches!(v, Bson::Double(f) if *f == 1.0)
                })
        })
}

/// A key of `stage`, or a path in a string of it (`"$m"`, `"m.a"`), is the
/// field `name` or inside it; `true` when the stage reads or writes it.
fn names_field(stage: &Bson, name: Option<&str>) -> bool {
    let Some(name) = name else { return false };
    let is = |p: &str| root(p.strip_prefix('$').unwrap_or(p)) == name;
    match stage {
        Bson::String(p) => is(p),
        Bson::Array(a) => a.iter().any(|v| names_field(v, Some(name))),
        Bson::Document(d) => d
            .iter()
            .any(|(k, v)| (!k.starts_with('$') && is(k)) || names_field(v, Some(name))),
        _ => false,
    }
}

/// The first segment of dotted path `p`.
pub(crate) fn root(p: &str) -> &str {
    p.split('.').next().unwrap_or(p)
}

/// Push the field paths `filter` names onto `out`, through `$and`, `$or`
/// and `$nor`. False when it holds an operator that names fields some
/// other way (`$expr`, `$where`, `$text`, ...), so no path list is sure.
pub(crate) fn filter_paths(filter: &Document, out: &mut Vec<String>) -> bool {
    for (k, v) in filter {
        match k.as_str() {
            "$and" | "$or" | "$nor" => {
                let Bson::Array(a) = v else { return false };
                for c in a {
                    let Bson::Document(c) = c else { return false };
                    if !filter_paths(c, out) {
                        return false;
                    }
                }
            }
            "$comment" => {}
            // An `$expr` that compares a field with a constant names that
            // path, and derives bucket predicates as a plain filter on it
            // does; one that derives none names no path (RM-701).
            // Any other expression names the fields its operands read
            // (an `$and` of comparisons, a computed operand); one that reads
            // a variable such as `$$ROOT` names no sure list.
            "$expr" => {
                if !expr_paths(v, out) {
                    return false;
                }
            }
            k if k.starts_with('$') => return false,
            k => out.push(k.to_string()),
        }
    }
    true
}

/// Push the field paths expression `e` reads onto `out`. False when it
/// reads a variable (`$$ROOT`, `$$CURRENT`, a `$let`'s), or a field some
/// other way, so no path list is sure.
fn expr_paths(e: &Bson, out: &mut Vec<String>) -> bool {
    match e {
        Bson::String(s) if s.starts_with("$$") => false,
        Bson::String(s) => {
            if let Some(p) = s.strip_prefix('$') {
                out.push(p.to_string());
            }
            true
        }
        Bson::Array(a) => a.iter().all(|x| expr_paths(x, out)),
        Bson::Document(d) => d.iter().all(|(k, v)| match k.as_str() {
            "$literal" => true,
            "$let" | "$map" | "$filter" | "$reduce" | "$function" | "$accumulator" => false,
            "$getField" | "$setField" | "$unsetField" => false,
            _ => expr_paths(v, out),
        }),
        _ => true,
    }
}

/// `filter` less the measurement predicates that compare with a string,
/// which derive no bucket predicate under a collation (an `$or` with one
/// in a branch bounds nothing, so it goes whole). The meta field's stay.
fn without_strings(filter: &Document, meta: Option<&str>) -> Document {
    let mut out = Document::new();
    for (k, v) in filter {
        match (k.as_str(), v) {
            ("$and", Bson::Array(items)) => {
                let kept: Vec<Bson> = items
                    .iter()
                    .filter_map(Bson::as_document)
                    .map(|d| without_strings(d, meta))
                    .filter(|d| !d.is_empty())
                    .map(Bson::Document)
                    .collect();
                if !kept.is_empty() {
                    out.insert(k, kept);
                }
            }
            (k, v) if meta.is_some_and(|m| root(k) == m) => {
                out.insert(k, v.clone());
            }
            (_, v) if has_string(v) => {}
            (k, v) => {
                out.insert(k, v.clone());
            }
        }
    }
    out
}

/// `v` is, or holds, a string (a symbol or a regex among them).
fn has_string(v: &Bson) -> bool {
    match v {
        Bson::String(_) | Bson::Symbol(_) | Bson::RegularExpression(_) => true,
        Bson::Document(d) => d.values().any(has_string),
        Bson::Array(a) => a.iter().any(has_string),
        _ => false,
    }
}

/// `hint` names index `name` (key `key`): its name, or its key pattern.
fn hints_index(hint: &Bson, name: &str, key: &Document) -> bool {
    match hint {
        Bson::String(h) => h == name,
        Bson::Document(h) => h == key,
        _ => false,
    }
}

/// The cursor of a pipeline that opens with a `$geoNear`: mongod's ring
/// search, kept between buffers, each ring reading the collection as it is
/// when the search reaches it (RM-347), read through the cursor stage
/// (`DocumentSourceGeoNearCursor`), which gives each document its distance
/// as it buffers it. Anything after it that does not pass each document on
/// reads the whole pipeline at once, as before.
fn geo_near(
    storage: &dyn Storage,
    ask: &Ask,
    spec: &Bson,
) -> Result<Option<(AggStream, Vec<String>)>, CommandError> {
    let read_error = |e| crate::util::read_error_on_namespace(e, "aggregate", ask.ns);
    let rest = &ask.pipeline[1..];
    if !rest.iter().all(streams) || rest.iter().any(mentions_meta) {
        return Ok(None);
    }
    if !storage.can_stream(ask.db, ask.coll).map_err(read_error)? {
        return Ok(None);
    }
    let Some(read) = crate::aggregate::geo_near_read(spec, ask.db, ask.coll, storage) else {
        return Ok(None);
    };
    let Some(index) =
        crate::explain::geo::near_index(storage, ask.db, ask.coll, &read.key, &read.near)
            .map_err(read_error)?
    else {
        return Ok(None);
    };
    let Some((measure, base)) = crate::explain::geo::near_search(
        storage,
        ask.db,
        ask.coll,
        &read.query,
        &index,
        &read.near,
    )
    .map_err(read_error)?
    else {
        return Ok(None);
    };
    // The index use the whole read counts: the plan of the stage's
    // candidate read, when it has one.
    if let Some(filter) =
        crate::aggregate::geo_near_index_filter(spec, ask.db, Some(ask.coll), storage)
    {
        let order = crate::explain::order::Ask {
            db: ask.db,
            coll: ask.coll,
            filter: &filter,
            sort: None,
            hint: ask.hint,
            collation: ask.collation,
            vars: ask.vars,
            limit: 0,
            asked: Default::default(),
        };
        crate::explain::order::count_index_use(storage, &order, crate::explain::order::Uses::Find);
    } else if !crate::explain::order::is_uncounted() {
        // It looks for its plan as any query does.
        crate::explain::plan_cache::note_found(crate::explain::plan_cache::Found::Miss);
    }
    let source = Stream::of_near(ask.db, ask.coll, &read.query, ask.vars, measure, base, 0, 0);
    let mut cursor = AggStream::new(
        Feed::Plan(Box::new(source)),
        Some(FIRST_BUFFER),
        rest.to_vec(),
        ask,
    );
    cursor.geo_near = Some(read);
    Ok(Some((cursor, vec![index.name])))
}

/// The cursor of a pipeline that opens with a `$group` mongod answers from
/// a DISTINCT_SCAN: the scan's first document of each key, read through
/// the cursor stage, made the group's document as mongod's
/// `$groupByDistinctScan` makes it (a value the document lacks is null,
/// measured 8.2.11, 2026-10-25). A blocking stage after it reads them all.
fn distinct_group(
    storage: &dyn Storage,
    ask: &Ask,
    read: crate::explain::DistinctGroupRead,
) -> Result<Option<(AggStream, Vec<String>)>, CommandError> {
    let read_error = |e| crate::util::read_error_on_namespace(e, "aggregate", ask.ns);
    let crate::explain::DistinctGroupRead {
        plan,
        root,
        rest,
        filter,
    } = read;
    let Some(source) =
        Stream::of_plan(&plan, ask.db, ask.coll, &filter, ask.vars).map_err(read_error)?
    else {
        return Ok(None);
    };
    let index = scanned_index(&plan).unwrap_or_default();
    crate::explain::order::note_index_use(storage, ask.db, ask.coll, vec![index.clone()]);
    crate::explain::order::note_group_scan(ask.hint);
    let or_null = |v: Bson| Bson::Document(doc! { "$ifNull": [v, Bson::Null] });
    // A covered scan gives null for a field its document lacks, in a key
    // that is a document too (`{x: null}`); a fetched document does not
    // have it (`{}`; both measured 8.2.11, 2026-11-30).
    let covered = matches!(plan, crate::explain::Node::Projection { .. });
    let root: Document = root
        .into_iter()
        .map(|(k, v)| match v {
            Bson::Document(d) if covered && k == "_id" => {
                let d: Document = d.into_iter().map(|(k, v)| (k, or_null(v))).collect();
                (k, Bson::Document(d))
            }
            v => (k, or_null(v)),
        })
        .collect();
    let whole = !rest.iter().all(streams);
    let mut stages = vec![Bson::Document(doc! {
        "$replaceRoot": {
            "newRoot": root,
            (secantus_core::aggregate::GROUP_FROM_FIRST_DOCUMENT): true,
        }
    })];
    stages.extend(rest);
    let mut cursor = AggStream::new(
        Feed::Plan(Box::new(source)),
        Some(FIRST_BUFFER),
        stages,
        ask,
    );
    // The group is a stage of its own over the cursor stage, one document
    // for each the scan hands it, and the ones behind it are pulled as any
    // are (measured 8.2.11, 2027-01-01).
    let (front, tail) = split_blocking(&cursor.stages);
    let counted = front
        .iter()
        .all(|s| COUNTED_STAGES.contains(&stage_name(s)))
        && counts_blocking(tail);
    let blocking = (counted && !tail.is_empty()).then_some(front.len());
    if whole {
        cursor.unions.clear();
        cursor.whole = true;
    }
    cursor.blocking = blocking;
    cursor.modelled = counted;
    cursor.counted = counted;
    cursor.loads_only = true;
    Ok(Some((cursor, vec![index])))
}

/// The index a DISTINCT_SCAN plan reads.
fn scanned_index(plan: &crate::explain::Node) -> Option<String> {
    match plan {
        crate::explain::Node::DistinctScan(ix, _, _) => Some(ix.index.name.clone()),
        crate::explain::Node::Projection { input, .. } => scanned_index(input),
        _ => None,
    }
}

/// A stage this cursor runs as documents arrive, its spec naming no
/// `$meta` but a document's RecordId and index key, which the read keeps
/// (the other metadata the whole read attaches).
fn streams(stage: &Bson) -> bool {
    let Some((name, spec)) = stage.as_document().and_then(|d| d.iter().next()) else {
        return false;
    };
    STREAMING_STAGES.contains(&name.as_str()) && only_kept_meta(spec)
}

pub(crate) fn mentions_meta(v: &Bson) -> bool {
    match v {
        Bson::Document(d) => d.iter().any(|(k, v)| k == "$meta" || mentions_meta(v)),
        Bson::Array(items) => items.iter().any(mentions_meta),
        _ => false,
    }
}

/// Every `$meta` in `v` asks for `recordId`, `indexKey` or `sortKey`.
fn only_kept_meta(v: &Bson) -> bool {
    match v {
        Bson::Document(d) => d.iter().all(|(k, v)| {
            if k == "$meta" {
                matches!(v, Bson::String(s) if s == "recordId" || s == "indexKey" || s == "sortKey")
            } else {
                only_kept_meta(v)
            }
        }),
        Bson::Array(items) => items.iter().all(only_kept_meta),
        _ => true,
    }
}

/// Where an aggregate's cursor reads from: the collection's read, a
/// `$unionWith`'s pipeline read as it goes, or one read whole.
enum Feed {
    Plan(Box<Stream>),
    Buckets(Box<crate::ts_buckets::BucketScan>),
    Union(Box<AggStream>),
    /// A `$unionWith`'s pipeline that is not one of these, over a collection
    /// too large to hold.
    Nested(Box<crate::pipe::Nested>),
    Read(Vec<Vec<u8>>),
}

/// An aggregate's cursor: its collection read, and the stages after it run
/// on each document as the cursor is read.
struct AggStream {
    feed: Feed,
    /// The stages run for an earlier batch, or an earlier document of this
    /// one, by position: what such a stage reads once has been read.
    ran: std::cell::RefCell<std::collections::HashSet<usize>>,
    /// The next cursor-stage buffer, in documents; `None`: the read is the
    /// batch's own, as many as the batch asks.
    buffer: Option<usize>,
    /// The cursor stage has loaded a buffer of the plan's.
    loaded: bool,
    stages: Vec<Bson>,
    /// The `$skip` and `$limit` counts still to run, by stage.
    counts: Vec<Option<i64>>,
    /// The `$unionWith` stages not reached yet, by position: each one's
    /// documents run through the stages after it.
    unions: VecDeque<usize>,
    /// What the `$unionWith` being read has examined so far. mongod adds it
    /// to what the command examined when the union runs out, not as it is
    /// read (measured 8.2.11, 2027-01-01).
    union_open: Option<(i64, i64)>,
    /// What the unions that ran out examined, which a stage behind them that
    /// closes them, as a met `$limit` does, counts once more.
    unions_read: (i64, i64),
    /// The last of them, until it is closed.
    union_ended: Option<(i64, i64)>,
    /// How the blocking stages close them.
    closing: crate::union_reads::Closing,
    /// What the unions of stages run whole examined, still to be counted as
    /// the cursor, which returned `returned` documents, comes to their ends.
    unions_later: Vec<crate::union_reads::Later>,
    returned: usize,
    /// The stages whose end the cursor found when it reached a
    /// `$unionWith` (the call that opens the union asks each stage ahead of
    /// it, down to the cursor stage, and they answer with their ends): the
    /// stages before this position are no more asked at the pipeline's end.
    paid: Option<usize>,
    /// The first stage the feed's documents run through.
    start: usize,
    /// An `$unwind` can make several documents of one.
    multiplies: bool,
    /// How many documents to run through a `$lookup` at once: each can come
    /// out with a whole collection in it, so it starts at one and grows
    /// while they come out small. `None`: there is no `$lookup`.
    joins: Option<usize>,
    /// Read and not yet run through the stages.
    read: VecDeque<Vec<u8>>,
    /// Through the stages and not yet returned.
    out: VecDeque<Vec<u8>>,
    /// The feed has nothing more to read.
    source_done: bool,
    db: String,
    coll: String,
    ns: String,
    vars: Vars,
    command: Document,
    /// The plan, as every batch's line repeats it.
    summary: Option<String>,
    /// The read runs in SBE.
    sbe: bool,
    /// A stage blocks: every document is read, then run through the stages
    /// at once.
    whole: bool,
    /// The command's collation, which every batch reads and runs under.
    collation: Option<secantus_core::collation::Collation>,
    /// The collection or an index the read needs was dropped: mongod's 175
    /// message, met when the cursor next reads.
    gone: Option<String>,
    /// The aggregation memory budgets in force when it was opened (RM-211).
    budgets: secantus_core::memlimit::Budgets,
    /// Opened under `notablescan`: its namespace, which the stages that
    /// read other collections are checked under.
    notablescan: Option<String>,
    /// The documents read are given their RecordId and their index key, for
    /// the `$meta`s rewritten into reads of them (`agg_meta`).
    metas: (bool, bool),
    /// The read is a leading `$geoNear`'s, which gives each document what
    /// the stage adds to it.
    geo_near: Option<crate::aggregate::GeoNearRead>,
    /// Its stages are mongod's after its cursor stage, and run in the
    /// classic engine: each cursor-stage refill takes the global lock, as
    /// mongod's does, and a `getMore` takes none of its own (RM-360).
    modelled: bool,
    /// Its cursor stage loads buffers, each a global lock, though its
    /// interrupt checks are not counted (RM-355): a `$group` answered from a
    /// DISTINCT_SCAN.
    loads_only: bool,
    /// The collection is there, so mongod's pipeline has a cursor stage
    /// whose buffers take the global lock and whose `getNext`s tick; over a
    /// collection that is not there it has none (measured 8.2.11
    /// 2026-12-10: `[{$addFields}]` counts 3, not 4).
    cursor_stage: bool,
    /// The read is of a collection that is not there.
    nothing_there: bool,
    /// Its interrupt checks are made where mongod's are (RM-360): each
    /// cursor-stage refill, and each `getNext` of a stage after it.
    counted: bool,
    /// How many of the leading stages mongod's plan runs (the projection
    /// it took), which tick no interrupt checker.
    in_plan: usize,
    /// The pipeline interrupt checker's ticks to its next check, kept
    /// between batches as mongod's `ExpressionContext` is.
    ticks: u32,
    /// The `getNext` calls behind each document of `out`, counted when a
    /// batch returns it (see [`run_counted`](Self::run_counted)).
    out_calls: VecDeque<Pull>,
    /// The calls each stage owes the next document it passes on.
    owed: Vec<Pull>,
    /// A time-series read the slot-based engine unpacks one bucket at a
    /// time, with no doubling cursor-stage buffer (RM-456).
    per_bucket: bool,
    /// The slot-based engine runs the whole pipeline over unpacked buckets
    /// and hands the rows over through a `block_to_row`, which ticks the
    /// checker for each row it gives and for the call that finds the end.
    block_rows: bool,
    /// A `$group` of the slot-based engine over unpacked buckets that takes
    /// its rows one at a time behind a `block_to_row`.
    group_rows: bool,
    /// The `block_to_row` stage's own countdown to its next check, kept
    /// between batches (`CanInterrupt`: one for each stage object).
    block_countdown: u32,
    /// The slot-based `GROUP` ticks the same way for each group it hands
    /// on and the call that finds its end (`HashAggStage::getNext`).
    agg_rows: bool,
    /// The plan is read by an outer stream's cursor stage: its second call
    /// is no `getMore` of the statement and takes no lock of its own.
    nested: bool,
    agg_countdown: u32,
    /// The stream's source is the slot-based engine's `$group`, which the
    /// cursor stage reads buffer by buffer; the groups it has handed over,
    /// the groups its buffers have held and the size of the next one.
    sbe_head: bool,
    /// The pipeline is one `$lookup` on `localField` / `foreignField` that
    /// mongod's slot-based engine runs whole (RM-1101): the stages of its
    /// plan that check for interrupt on their own.
    joined: Option<Joined>,
    /// The interrupt checker of the sub-pipelines of the `$lookup`s: they
    /// share one expression context, so one checker, over every outer
    /// document (RM-1101).
    sub_ticks: Vec<u32>,
    /// The cursor let go of this sub-pipeline's query part-way: the rest is
    /// read to learn the plan's works, with none of the locks or checks of
    /// loads mongod never made.
    abandoned: bool,
    /// A sub-pipeline's plan and the results its trial stops at, for the
    /// works its plan cache entry holds (RM-1101).
    plan: Option<(crate::explain::Node, i64, bool)>,
    /// The read's filter is an `_id` point query.
    express_lead: bool,
    /// The planning check of an express executor, which mongod makes when
    /// its first `getNext` builds it: a `batchSize: 0` aggregate's is the
    /// first `getMore`'s (measured 8.2.11, 2026-12-11: 4 then 5).
    express_check_owed: bool,
    /// The bytes a blocking stage's input came to so far.
    held: usize,
    /// The pipeline once that input outgrew what is held, and what was
    /// examined for its first batch before then.
    large: Option<Box<Pipe>>,
    large_read: (i64, i64),
    /// A transaction's statement has locked the foreign collection of its
    /// `$lookup` sub-pipelines: the lock is held to the transaction's end,
    /// so only the first acquisition is a grant.
    foreign_locked: bool,
    /// The `$lookup`s whose uncorrelated sub-pipeline has run, whose result
    /// mongod's sequential document cache keeps for the rest.
    cached: Vec<Option<u64>>,
    /// What the sequential document cache of a `$lookup` keeps of the
    /// stages ahead of the first correlated one (see
    /// [`PipelineLookup::prefix`]).
    prefix_docs: Vec<Option<Vec<Vec<u8>>>>,
    /// Whether the first document's run of a `$lookup` whose cache has a
    /// `$limit` behind it left the cache building (`Some(true)`, every
    /// document then runs the whole sub-pipeline) or froze it; a later
    /// document that differs is not modelled.
    cache_building: Vec<Option<bool>>,
    /// The `$lookup`s that take the `$unwind` after them in (mongod's
    /// `DocumentSourceLookUp::doOptimizeAt`): one stage, whose `getNext`
    /// answers for both.
    absorbs: Vec<bool>,
    /// Where the stages that block begin, when a counted pipeline holds
    /// one: the stages ahead of it are pulled through as the cursor stage's
    /// are, and the blocking stage and those after it by
    /// [`blocking_ticks`] (RM-1101).
    blocking: Option<usize>,
    /// The sub-pipelines of the `$lookup`s that took an `$unwind` in, opened
    /// and read as far as the cursor has taken their results.
    live: Vec<(usize, AggStream)>,
    /// A batch of this cursor ran what this server cannot count the pings of:
    /// every later batch's yields are unknown too, as they are mongod's.
    declined: bool,
    /// Its `$lookup`s note their own queries ([`note_joins`]).
    notes_joins: bool,
    /// The queries of its `$lookup`s that counted what they found, for the
    /// documents that run, and those that counted the indexes they read.
    joins_found: JoinsRun,
    joins_read: std::cell::RefCell<JoinsRun>,
    /// The calls the stages from the last blocking one make at the end,
    /// once each: the tail's own ticks, which a pull of the pipeline's end
    /// makes.
    tail_end: u64,
    /// The cursor stage feeds `$_internalUnpackBucket` (a classic read of a
    /// time-series collection): the stage's `getNext` is the call that
    /// pulls each measurement, and the cursor stage's is the call that
    /// fetches each bucket (RM-1101).
    unpacks: bool,
    /// The unpacking stage is not there: a `$group` or `$count` counting the
    /// buckets' own `control.count` took its place
    /// (`DocumentSourceInternalUnpackBucket::rewriteGroupStage`), so only the
    /// cursor stage's call for each bucket is made (RM-1101).
    bucket_level: bool,
    /// A batch has been asked of this cursor.
    served: bool,
    /// The calls the cursor stage makes for the documents of `read` beyond
    /// the unpacking stage's own: one for the first measurement of each
    /// bucket.
    read_extra: VecDeque<u64>,
    /// The same for the buffer just read, until it joins `read`.
    fresh_extra: Vec<u64>,
    /// The same for the chunk [`run_counted`](Self::run_counted) is given.
    chunk_extra: Vec<u64>,
    /// The pipeline is one `$sort` on the time field, which mongod runs as
    /// `$_internalBoundedSort` over the buckets in order.
    bounded: Option<BoundedSort>,
    /// The `$match`es the unpacking stage runs ahead of the bounded sort.
    bounded_rows: Vec<Document>,
    /// Each document's bucket's `control.min` time and how many fields it
    /// has, for the buffer just read.
    fresh_bound: Vec<(i64, usize)>,
    /// What the bounded sort has been given and not yet taken in: the
    /// documents, the calls behind each beyond the unpacking stage's, and
    /// what `fresh_bound` says of the bucket each is from.
    sort_in: VecDeque<Vec<u8>>,
    sort_in_extra: VecDeque<u64>,
    sort_in_bound: VecDeque<(i64, usize)>,
    /// The cursor stage has handed over its last buffer.
    sort_in_done: bool,
}

/// What mongod's pipeline does to pull one document out: the `getNext` calls
/// it makes (each a tick of the interrupt checker), and the sub-pipelines of
/// the `$lookup`s behind an `$unwind`, which run as the cursor pulls the
/// document through them, not when the `$unwind` has multiplied the one
/// before (RM-1101).
#[derive(Clone, Default)]
struct Pull {
    ticks: u64,
    /// The stage and the document its sub-pipeline runs for.
    subs: Vec<(usize, Document)>,
    /// The sub-pipeline of a `$lookup` that took the `$unwind` after it in,
    /// pulled one result at a time as the cursor takes the documents it
    /// unwinds: the document it opens for, or none for the next result.
    steps: Vec<(usize, Option<Document>)>,
}

impl Pull {
    fn ticks(ticks: u64) -> Pull {
        Pull {
            ticks,
            subs: Vec::new(),
            steps: Vec::new(),
        }
    }

    fn add(&mut self, other: Pull) {
        self.ticks += other.ticks;
        self.subs.extend(other.subs);
        self.steps.extend(other.steps);
    }
}

/// What a streamed `$lookup` keeps between its batches: its spec, the rows
/// it has handed over, and the calls each interrupt-checking stage of its
/// plan had made when the last batch returned.
struct Joined {
    spec: Vec<Document>,
    /// The rows the find layer handed over so far, when one is in front of
    /// the `$lookup`; else the plan reads the whole collection.
    local: Option<Vec<Document>>,
    /// What those rows come to.
    local_bytes: i64,
    allow_disk_use: bool,
    returned: usize,
    /// The rows the plan has handed the cursor stage, which pulls them in
    /// buffers ahead of the rows the stages after it return.
    pulled: usize,
    /// A classic stage follows: the cursor stage pulls the plan.
    streamed: bool,
    /// A `$group` the plan runs on top of the joins reads every row.
    grouped: bool,
    calls: Vec<i64>,
    /// The pings of the plan's joins made so far (RM-355): a hash join's
    /// foreign side, when the first row is pulled, and an indexed or nested
    /// loop join's inner side for each row.
    pinged: i64,
}

/// The `$lookup` that is the whole of `stages`, on `localField` /
/// `foreignField` with nothing else in its spec.
fn plain_lookup(stages: &[Bson]) -> Option<Document> {
    let [only] = stages else {
        return None;
    };
    let spec = only.as_document()?.get_document("$lookup").ok()?;
    (spec.len() == 4
        && ["from", "localField", "foreignField", "as"]
            .iter()
            .all(|k| spec.get_str(k).is_ok()))
    .then(|| spec.clone())
}

pub(crate) fn stage_name(s: &Bson) -> &str {
    s.as_document()
        .and_then(|d| d.keys().next())
        .map_or("", String::as_str)
}

impl AggStream {
    fn new(feed: Feed, buffer: Option<usize>, stages: Vec<Bson>, ask: &Ask) -> AggStream {
        let stages_len = stages.len();
        let stages_copy = stages.clone();
        let counts = stages
            .iter()
            .map(|s| match stage_name(s) {
                "$skip" | "$limit" => s
                    .as_document()
                    .and_then(|d| d.values().next())
                    .and_then(crate::util::as_i64),
                _ => None,
            })
            .collect();
        AggStream {
            ran: Default::default(),
            feed,
            buffer,
            loaded: false,
            multiplies: stages.iter().any(|s| stage_name(s) == "$unwind"),
            joins: has_lookup(&stages).then_some(1),
            paid: None,
            unions: (0..stages.len())
                .filter(|i| stage_name(&stages[*i]) == "$unionWith")
                .collect(),
            union_open: None,
            unions_read: (0, 0),
            union_ended: None,
            closing: crate::union_reads::Closing::Never,
            unions_later: Vec::new(),
            returned: 0,
            start: 0,
            counts,
            stages,
            read: VecDeque::new(),
            out: VecDeque::new(),
            source_done: false,
            db: ask.db.to_string(),
            coll: ask.coll.to_string(),
            ns: ask.ns.to_string(),
            vars: ask.vars.clone(),
            command: ask.command.clone(),
            summary: None,
            sbe: false,
            whole: false,
            collation: ask.collation.cloned(),
            gone: None,
            budgets: secantus_core::memlimit::budgets(),
            notablescan: None,
            metas: (false, false),
            geo_near: None,
            modelled: false,
            cursor_stage: true,
            loads_only: false,
            nothing_there: false,
            counted: false,
            in_plan: 0,
            ticks: secantus_core::deadline::FRESH_TICKS,
            out_calls: VecDeque::new(),
            per_bucket: false,
            block_rows: false,
            group_rows: false,
            block_countdown: secantus_core::deadline::FRESH_TICKS,
            agg_rows: false,
            nested: false,
            agg_countdown: secantus_core::deadline::FRESH_TICKS,
            sbe_head: false,
            owed: vec![Pull::default(); stages_len],
            joined: None,
            sub_ticks: vec![secantus_core::deadline::FRESH_TICKS; stages_len],
            abandoned: false,
            plan: None,
            express_lead: false,
            express_check_owed: false,
            held: 0,
            large: None,
            large_read: (0, 0),
            foreign_locked: false,
            cached: vec![None; stages_len],
            prefix_docs: vec![None; stages_len],
            cache_building: vec![None; stages_len],
            absorbs: (0..stages_len)
                .map(|i| absorbs_unwind(&stages_copy, i))
                .collect(),
            blocking: None,
            live: Vec::new(),
            declined: false,
            notes_joins: false,
            joins_found: HashMap::new(),
            joins_read: Default::default(),
            tail_end: 0,
            unpacks: false,
            bucket_level: false,
            served: false,
            read_extra: VecDeque::new(),
            fresh_extra: Vec::new(),
            chunk_extra: Vec::new(),
            bounded: None,
            bounded_rows: Vec::new(),
            fresh_bound: Vec::new(),
            sort_in: VecDeque::new(),
            sort_in_extra: VecDeque::new(),
            sort_in_bound: VecDeque::new(),
            sort_in_done: false,
        }
    }

    /// A `$group` the slot-based engine runs on top of the plan: run over
    /// every row the plan hands over, with no calls of its own to count.
    fn group_on_top(&mut self, group: Bson) {
        let closing = self.stages.pop();
        self.counts.push(None);
        self.stages.push(group);
        self.owed.push(Pull::default());
        self.sub_ticks.push(secantus_core::deadline::FRESH_TICKS);
        self.cached.push(None);
        self.prefix_docs.push(None);
        self.cache_building.push(None);
        if let Some(closing) = closing {
            self.counts.push(None);
            self.stages.push(closing);
            self.owed.push(Pull::default());
            self.sub_ticks.push(secantus_core::deadline::FRESH_TICKS);
            self.cached.push(None);
            self.prefix_docs.push(None);
            self.cache_building.push(None);
        }
        self.absorbs = (0..self.stages.len())
            .map(|i| absorbs_unwind(&self.stages, i))
            .collect();
        self.whole = true;
    }

    /// A blocking stage and the stages after it, which the cursor runs
    /// when every document ahead of them has been pulled (RM-1101).
    fn block_on(&mut self, tail: &[Bson]) {
        let at = self.stages.len();
        for stage in tail {
            self.counts.push(match stage_name(stage) {
                "$skip" | "$limit" => stage
                    .as_document()
                    .and_then(|d| d.values().next())
                    .and_then(crate::util::as_i64),
                _ => None,
            });
            self.stages.push(stage.clone());
            self.owed.push(Pull::default());
            self.sub_ticks.push(secantus_core::deadline::FRESH_TICKS);
            self.cached.push(None);
            self.prefix_docs.push(None);
            self.cache_building.push(None);
        }
        self.multiplies = self.stages.iter().any(|s| stage_name(s) == "$unwind");
        self.joins = has_lookup(&self.stages).then_some(1);
        self.absorbs = (0..self.stages.len())
            .map(|i| absorbs_unwind(&self.stages, i))
            .collect();
        self.blocking = Some(at);
        self.whole = true;
    }

    /// The sub-pipeline of the `$lookup` at `at` for `doc`: planned, read
    /// through a cursor stage and run by the stages of its own, each a tick
    /// of the `$lookup`'s own checker (RM-1101).
    fn run_sub_pipeline(
        &mut self,
        storage: &dyn Storage,
        at: usize,
        doc: &Document,
        lazy: bool,
    ) -> Result<(), CommandError> {
        let _model = crate::foreign_reads::modelled();
        // What the join itself is given, a `getMore`'s as the first batch's:
        // a sort refused in the one is refused in the other.
        let _disk_use = secantus_core::memlimit::allow_disk_use(
            self.command.get_bool("allowDiskUse").unwrap_or(true),
        );
        let _budgets = secantus_core::memlimit::with_budgets(self.budgets);
        // The one before it, of the same `$lookup`, is read to its end.
        self.close_sub_pipeline(storage, at)?;
        // The `$lookup` the plan runs in the slot-based engine, ahead of
        // the stages the classic engine runs, has no sub-pipelines.
        if let Some(joined) = self.joined.as_ref() {
            let first = self.stages.iter().position(|s| stage_name(s) == "$lookup");
            if first.is_some_and(|f| (f..f + joined.spec.len()).contains(&at)) {
                return Ok(());
            }
        }
        let Some(sub) = pipeline_lookup(self.express_lead, storage, &self.db, &self.stages[at])
        else {
            return Ok(());
        };
        let written = self.stages[at].as_document().and_then(|d| d.get("$lookup"));
        if let Some(e) = crate::aggregate::lookup_fold_error(written, &self.ns) {
            return Err(e);
        }
        // Only the calls the stages make are taken from this run, which holds
        // what it reads: over a collection the join itself does not hold,
        // they are not counted.
        if crate::aggregate::too_large_to_pool(storage, &self.db, &sub.from)? {
            self.counted = false;
            self.notes_joins = true;
            return Ok(());
        }
        // The cache stage that replaces an uncorrelated sub-pipeline hands
        // over what the first run kept, then reports the end: a `getNext`,
        // and so a tick of the sub-pipeline's checker, for each.
        if let (true, Some(kept)) = (sub.once, self.cached[at]) {
            let outer = secantus_core::deadline::ticks_to_check();
            secantus_core::deadline::resume_ticks(self.sub_ticks[at]);
            let ticked = secantus_core::deadline::tick_stages(kept + 1);
            self.sub_ticks[at] = secantus_core::deadline::ticks_to_check();
            secantus_core::deadline::resume_ticks(outer);
            return ticked.map_err(Into::into);
        }
        if sub.time_series {
            let joins = sub.joins.map(|(l, f)| (l.to_string(), f.to_string()));
            return self.run_time_series_sub_pipeline(storage, at, doc, &sub.from, joins);
        }
        let spec = self.stages[at]
            .as_document()
            .and_then(|d| d.get_document("$lookup").ok())
            .cloned()
            .unwrap_or_default();
        let let_spec = spec.get_document("let").ok();
        let mut vars = self.vars.clone();
        if let Some(ls) = let_spec {
            for (k, expr) in ls.iter() {
                if let Ok(v) = secantus_core::expressions::evaluate_field(doc, expr, &self.vars) {
                    vars.insert(k.clone(), v);
                }
            }
        }
        let mut pipeline: Vec<Bson> = sub.view.clone();
        if let Some((local, foreign)) = sub.joins {
            pipeline.push(Bson::Document(bson::doc! {
                "$match": crate::aggregate::lookup_filter(doc, local, foreign)
            }));
        }
        if let Ok(user) = spec.get_array("pipeline") {
            pipeline.extend(
                user.iter()
                    .map(|s| crate::aggregate::bind_let_constants(s, let_spec, &vars)),
            );
        }
        // The optimizer has moved each `$match` ahead of the `$lookup` it
        // does not read, and the stages after a `$unionWith` ahead of it.
        let pipeline = optimized_stages(&pipeline);
        // The stages behind the sequential document cache, run over what it
        // kept of the ones ahead of it.
        let prefix = match sub.prefix {
            Some((at, total)) if total == pipeline.len() && !lazy => Some(at),
            Some(_) => {
                self.counted = false;
                return Ok(());
            }
            None => None,
        };
        // A `$limit` behind the first correlated stage that has its count
        // before the source runs dry leaves the cache building for ever: the
        // limit answers end-of-input without asking its source again, so
        // `DocumentSourceSequentialDocumentCache::doGetNext` never sees the
        // end that freezes it, and each document runs every stage again
        // (measured 8.2.11, 2026-12-13). The stages behind the cache are
        // pulled as mongod's chain pulls them, one call for each tick, and
        // the stages ahead of it are asked for as many documents as the chain
        // takes from the cache, no more (`CacheChain`).
        let mut chain: Option<CacheChain> = None;
        if let (Some(at_cache), true) = (prefix, sub.suffix_limited) {
            if self.prefix_docs[at].is_none() {
                let Some(c) = CacheChain::of(&pipeline[at_cache..]) else {
                    self.counted = false;
                    return Ok(());
                };
                chain = Some(c);
            }
        }
        if let (Some(at_cache), Some(docs)) = (prefix, self.prefix_docs[at].clone()) {
            return self.run_cached_suffix(storage, at, &pipeline[at_cache..], docs, &vars);
        }
        // The stages the first document runs: the whole pipeline, or those
        // ahead of the cache, with a `$sort` among them blocking as it does
        // anywhere.
        let (read_stages, blocking) = match prefix {
            Some(at_cache) => split_blocking(&pipeline[..at_cache]),
            None => split_blocking(&pipeline[..]),
        };
        let ask = Ask {
            db: &self.db,
            coll: &sub.from,
            ns: &self.ns,
            pipeline: read_stages,
            hint: None,
            vars: &vars,
            batch_size: 0,
            command: &self.command,
            collation: self.collation.as_ref(),
            direct: false,
            kept: 0,
            reads: None,
            in_union: false,
        };
        // A `$group` an index's keys answer reads one document for each group,
        // and its stages are its own (measured 8.2.11, 2027-01-01).
        let whole = Ask {
            pipeline: &pipeline,
            ..ask
        };
        let grouped = prefix.is_none()
            && blocking.first().is_some_and(|s| stage_name(s) == "$group")
            && crate::explain::without_checks(|| {
                crate::explain::distinct_group_read(
                    storage,
                    &self.db,
                    &sub.from,
                    &pipeline,
                    None,
                    self.collation.as_ref(),
                )
            })
            .is_ok_and(|read| read.is_some());
        let blocked = !blocking.is_empty() && !grouped;
        // The sub-pipeline's query is planned with the plan cache forced
        // on (`setForcePlanCache`), so a single plan is multi-planned and
        // cached too: the first two runs of a shape are trials, each with a
        // check of its own, and the rest run the cached plan.
        // The plan cache keys the sub-pipeline's query by its shape: two
        // `$lookup`s of one shape share an entry, whatever their `as`, and
        // whatever follows the query the cursor stage holds (the stages of a
        // view, or the pipeline's own, behind its `$match`): a `$lookup` of
        // a collection and one of a view of it share the query's entry
        // (measured 8.2.11, 2026-12-12).
        let spec_key = sub.plan_key(&spec, doc);
        let bound = crate::explain::pipeline_canonical(&sub.from, &pipeline);
        if self.command.contains_key("autocommit")
            && !std::mem::replace(&mut self.foreign_locked, true)
        {
            crate::lock_manager::note_secondary_collection_lock(&self.db, &sub.from)?;
        }
        let forced =
            crate::explain::plan_cache::forced_run(storage, &self.db, &sub.from, &spec_key);
        let trial = forced == crate::explain::plan_cache::Forced::Trial;
        // Its executor is prepared under a lock of its own (the global IS
        // grant, ticket and check of `AutoGetCollectionForRead`), let go
        // before the cursor stage's first load takes another (measured
        // 8.2.11, 2026-12-11: two global grants and two tickets for each
        // local document).
        crate::lock_manager::let_statement_ticket_go();
        crate::lock_manager::global_read()?;
        crate::explain::plans_again();
        // The runs after the trials follow the cached plan: one check for
        // each scan, none for the enumeration.
        if !trial {
            crate::explain::plan_is_cached();
        }
        // `$indexStats` counts the sub-pipeline's reads where `$lookup` runs
        // them (RM-966), not again for this model of its checks.
        crate::explain::order::take_joined();
        let built = crate::explain::order::uncounted_but_cached(|| match grouped {
            true => build(storage, &whole, false),
            false => build(storage, &ask, true),
        });
        crate::explain::plan_cache::note_forced(storage, &self.db, &sub.from, &bound, forced);
        *self.joins_found.entry(join_of(&spec)).or_default() += 1;
        crate::explain::plans_nothing();
        // The sort of a plan on trial is refused under the planner's prefix,
        // and the trial leaves no entry (measured 8.2.11, 2026-12-29).
        let (db, from) = (self.db.clone(), sub.from.clone());
        let entry = crate::explain::plan_cache::forced_entry(storage, (&db, &from), &spec_key);
        let refused = |mut e: CommandError| {
            const SORT: &str = "Sort exceeded memory limit";
            if let (true, 292, Some(at)) = (trial, e.code, e.errmsg.find(SORT)) {
                e.errmsg.insert_str(at, crate::near::MULTIPLANNER);
                let of = (db.as_str(), from.as_str());
                crate::explain::plan_cache::forced_restore(storage, of, &spec_key, entry);
            }
            e
        };
        let built = built.map_err(refused);
        let Some((mut inner, _)) = built? else {
            self.counted = false;
            return Ok(());
        };
        // A `$group` read by keys leaves the entry its one plan does, unless
        // its query matches everything, which no entry is kept for.
        if grouped && trial && !bound.filter.is_empty() {
            crate::explain::plan_cache::forced_set(storage, &self.db, &sub.from, &spec_key, 0, 0);
        }
        // What the trial or the cached plan's run did to the cache entry.
        // A point read on `_id` is never cached (measured 8.2.11,
        // 2027-01-01: each of a join's reads on `_id` plans alone).
        let point = crate::explain::is_id_point(&bound.filter);
        if let Some((plan, need, true)) = inner.plan.take().filter(|_| !point) {
            crate::explain::order::settle_forced(
                storage,
                &self.db,
                &sub.from,
                &spec_key,
                &vars,
                self.collation.as_ref(),
                &plan,
                need,
                forced,
            );
        }
        inner.summary = None;
        inner.modelled = true;
        inner.counted = true;
        inner.ticks = self.sub_ticks[at];
        if let Feed::Plan(source) = &mut inner.feed {
            source.as_trial_executor();
        }
        // A `$lookup` that took the `$unwind` after it in asks its
        // sub-pipeline for one result for each document it unwinds.
        if lazy && !blocked && !sub.once {
            if let Feed::Plan(source) = &mut inner.feed {
                source
                    .read_ahead_trial(storage)
                    .map_err(|e| crate::util::read_error_on_namespace(e, "aggregate", &self.ns))
                    .map_err(refused)?;
            }
            self.live.push((at, inner));
            return self.step_sub_pipeline(storage, at);
        }
        let outer = secantus_core::deadline::ticks_to_check();
        let mut results = 0;
        let mut read: Vec<Vec<u8>> = Vec::new();
        let mut building = false;
        let mut chain_ticks = 0;
        let drained = if let (Some(mut chain), Some(at_cache)) = (chain, prefix) {
            let stages = &pipeline[at_cache..];
            let mut pull = |read: &mut Vec<Vec<u8>>| -> Result<Option<Document>, CommandError> {
                loop {
                    let b = inner.next_batch(storage, 1, MAX_GETMORE_BATCH_BYTES)?;
                    if let Some(blob) = b.docs.into_iter().next() {
                        read.push(blob.clone());
                        return Ok(crate::util::decode_docs(vec![blob])?.into_iter().next());
                    }
                    if b.exhausted {
                        return Ok(None);
                    }
                }
            };
            let mut apply =
                |stage: &Bson, doc: Document| -> Result<Option<Document>, CommandError> {
                    let saved = secantus_core::deadline::ticks_to_check();
                    let out = crate::aggregate::run_segmented(
                        vec![doc],
                        std::slice::from_ref(stage),
                        &self.db,
                        Some(&sub.from),
                        &vars,
                        storage,
                        self.collation.as_ref(),
                        &self.command,
                        None,
                    );
                    secantus_core::deadline::resume_ticks(saved);
                    Ok(out?.into_iter().next())
                };
            let driven = chain.run(stages, &mut read, &mut pull, &mut apply);
            building = !chain.end_seen;
            chain_ticks = chain.ticks;
            results = read.len() as u64;
            driven
        } else {
            loop {
                match inner.next_batch(storage, 0, MAX_GETMORE_BATCH_BYTES) {
                    Ok(b) => {
                        results += b.docs.len() as u64;
                        if blocked || prefix.is_some() {
                            read.extend(b.docs);
                        }
                        if b.exhausted {
                            break Ok(());
                        }
                    }
                    Err(e) => break Err(e),
                }
            }
        };
        let drained = drained.map_err(refused);
        self.sub_ticks[at] = inner.ticks;
        // A document that finds the cache in the other state than the first
        // one did is not modelled.
        if drained.is_ok() && sub.suffix_limited && prefix.is_some() {
            if self.cache_building[at].is_some_and(|was| was != building) {
                secantus_core::deadline::resume_ticks(outer);
                self.counted = false;
                return Ok(());
            }
            self.cache_building[at] = Some(building);
        }
        // The cache stage and each stage behind it are asked for the
        // documents the chain takes, and the end of the stages behind is
        // asked of the last one.
        let drained = match (drained, building) {
            (Ok(()), true) => {
                secantus_core::deadline::resume_ticks(self.sub_ticks[at]);
                let ticked = secantus_core::deadline::tick_stages(chain_ticks);
                self.sub_ticks[at] = secantus_core::deadline::ticks_to_check();
                ticked.map_err(Into::into)
            }
            (drained, _) => drained,
        };
        // The blocking stage the sub-pipeline holds, and those after it,
        // are asked for their documents and once more for the end: a
        // `getNext` and so a tick of the checker for each.
        let drained = match (drained, blocked) {
            (Ok(()), true) => {
                let all = crate::util::decode_docs(if prefix.is_some() {
                    read.clone()
                } else {
                    std::mem::take(&mut read)
                })?;
                let counted = secantus_core::memlimit::rehearsed(|| {
                    blocking_ticks(
                        storage,
                        &self.db,
                        &self.coll,
                        &vars,
                        &self.command,
                        self.collation.as_ref(),
                        all,
                        blocking,
                    )
                });
                let (calls, out, _) = counted?;
                results = out;
                secantus_core::deadline::resume_ticks(self.sub_ticks[at]);
                let ticked = secantus_core::deadline::tick_stages(calls);
                self.sub_ticks[at] = secantus_core::deadline::ticks_to_check();
                ticked.map_err(Into::into)
            }
            (drained, _) => drained,
        };
        self.cached[at] = sub.once.then_some(results);
        // The cache keeps what the stages ahead of it passed on, and the
        // stages behind it run over that, as for every later document.
        if let (Some(at_cache), Ok(()), false) = (prefix, &drained, building) {
            secantus_core::deadline::resume_ticks(outer);
            self.prefix_docs[at] = Some(read.clone());
            return self.run_cached_suffix(storage, at, &pipeline[at_cache..], read, &vars);
        }
        // The cache stage at the end of the sub-pipeline builds its kept
        // documents as the first run passes them through.
        let ticked = if drained.is_ok() && sub.once {
            secantus_core::deadline::resume_ticks(self.sub_ticks[at]);
            let t = secantus_core::deadline::tick_stages(results + 1);
            self.sub_ticks[at] = secantus_core::deadline::ticks_to_check();
            t.map_err(Into::into)
        } else {
            Ok(())
        };
        secantus_core::deadline::resume_ticks(outer);
        drained.and(ticked)
    }

    /// The stages of a `$lookup`'s sub-pipeline behind its sequential
    /// document cache, over the documents the cache keeps: the cache stage
    /// is their source, and each `getNext` of it, and of the stages behind
    /// it, ticks the sub-pipeline's checker (RM-1101).
    fn run_cached_suffix(
        &mut self,
        storage: &dyn Storage,
        at: usize,
        suffix: &[Bson],
        docs: Vec<Vec<u8>>,
        vars: &Vars,
    ) -> Result<(), CommandError> {
        let _model = crate::foreign_reads::modelled();
        let (front, blocks) = split_blocking(suffix);
        let ask = Ask {
            db: &self.db,
            coll: &self.coll,
            ns: &self.ns,
            pipeline: front,
            hint: None,
            vars,
            batch_size: 0,
            command: &self.command,
            collation: self.collation.as_ref(),
            direct: false,
            kept: 0,
            reads: None,
            in_union: false,
        };
        let mut inner = AggStream::new(Feed::Read(docs), Some(FIRST_BUFFER), front.to_vec(), &ask);
        inner.modelled = true;
        inner.counted = true;
        if !blocks.is_empty() {
            inner.block_on(blocks);
        }
        inner.ticks = self.sub_ticks[at];
        let outer = secantus_core::deadline::ticks_to_check();
        let drained = loop {
            match inner.next_batch(storage, 0, MAX_GETMORE_BATCH_BYTES) {
                Ok(b) if b.exhausted => break Ok(()),
                Ok(_) => {}
                Err(e) => break Err(e),
            }
        };
        self.sub_ticks[at] = inner.ticks;
        secantus_core::deadline::resume_ticks(outer);
        drained
    }

    /// The next result of the sub-pipeline open for the `$lookup` at `at`,
    /// its checker going on from where it left off; at its end the
    /// sub-pipeline is closed.
    fn step_sub_pipeline(&mut self, storage: &dyn Storage, at: usize) -> Result<(), CommandError> {
        let _model = crate::foreign_reads::modelled();
        let Some(k) = self.live.iter().position(|(a, _)| *a == at) else {
            return Ok(());
        };
        let outer = secantus_core::deadline::ticks_to_check();
        let step = self.live[k]
            .1
            .next_batch(storage, 1, MAX_GETMORE_BATCH_BYTES);
        secantus_core::deadline::resume_ticks(outer);
        match step {
            Ok(b) if !(b.docs.is_empty() || b.exhausted) => Ok(()),
            done => {
                let (_, inner) = self.live.remove(k);
                self.sub_ticks[at] = inner.ticks;
                done.map(|_| ())
            }
        }
    }

    /// Read the open sub-pipeline of the `$lookup` at `at` to its end, as the
    /// cursor does when it moves on to the next document.
    fn close_sub_pipeline(&mut self, storage: &dyn Storage, at: usize) -> Result<(), CommandError> {
        let _model = crate::foreign_reads::modelled();
        // What the cursor never asked for is not pinged: the executor ran
        // only the loads its stage was asked to fill.
        if let Some((_, inner)) = self.live.iter_mut().find(|(a, _)| *a == at) {
            if let Feed::Plan(source) = &mut inner.feed {
                source.abandoned_after_taking();
                inner.abandoned = true;
            }
        }
        secantus_core::deadline::drain_uncounted(|| {
            while self.live.iter().any(|(a, _)| *a == at) {
                self.step_sub_pipeline(storage, at)?;
            }
            Ok(())
        })
    }

    /// The sub-pipeline of a `$lookup` over a time-series collection for
    /// `doc` (RM-1101): `$_internalUnpackBucket`, its event filter the
    /// join's `$match`, behind a cursor stage over the buckets, run in the
    /// classic engine (a query on the inner side of a `$lookup` is not SBE's).
    /// A time-series collection's query is planned each time: the plan cache
    /// holds none of its plans. Each buffer of buckets the cursor stage loads
    /// (32, then twice as many) takes the global lock, and the two stages
    /// tick the sub-pipeline's one checker: the unpacking stage once for each
    /// measurement it returns and once for the end, the cursor stage once for
    /// each bucket it hands over and once for its end
    /// (`DocumentSourceInternalUnpackBucket::doGetNext` asks it for the next
    /// bucket when its own is spent).
    fn run_time_series_sub_pipeline(
        &mut self,
        storage: &dyn Storage,
        at: usize,
        doc: &Document,
        from: &str,
        joins: Option<(String, String)>,
    ) -> Result<(), CommandError> {
        let _model = crate::foreign_reads::modelled();
        let Some((local, foreign)) = joins else {
            return Ok(());
        };
        let filter = crate::aggregate::lookup_filter(doc, &local, &foreign);
        if self.command.contains_key("autocommit")
            && !std::mem::replace(&mut self.foreign_locked, true)
        {
            crate::lock_manager::note_secondary_collection_lock(&self.db, from)?;
        }
        // The executor is prepared under a lock of its own, let go before the
        // cursor stage's first load takes another.
        crate::lock_manager::let_statement_ticket_go();
        crate::lock_manager::global_read()?;
        crate::explain::plans_again();
        crate::explain::planned_collection_scan();
        crate::explain::plans_nothing();
        let Some(mut scan) =
            crate::ts_buckets::BucketScan::of(storage, &self.db, from, &self.ns, &filter)?
        else {
            self.counted = false;
            return Ok(());
        };
        let (mut returned, mut buckets) = (0u64, 0u64);
        loop {
            crate::lock_manager::let_statement_ticket_go();
            crate::lock_manager::global_read()?;
            let want = scan.refill_size();
            let read = scan.next_buffer(storage, want, BUFFER_BYTES)?;
            buckets += read.buckets as u64;
            let measurements = crate::util::decode_docs(read.docs)?;
            let ran = crate::aggregate::run_segmented(
                measurements,
                &[Bson::Document(doc! { "$match": filter.clone() })],
                &self.db,
                Some(from),
                &self.vars,
                storage,
                self.collation.as_ref(),
                &self.command,
                None,
            )?;
            returned += ran.len() as u64;
            // A buffer the executor fills to its count has not yet found
            // the end of the buckets: the cursor stage loads again to learn
            // it (`DocumentSourceCursor::loadBatch` stops at the count).
            if read.exhausted && read.buckets < want {
                break;
            }
        }
        let outer = secantus_core::deadline::ticks_to_check();
        secantus_core::deadline::resume_ticks(self.sub_ticks[at]);
        let ticked = secantus_core::deadline::tick_stages(returned + 1 + buckets + 1);
        self.sub_ticks[at] = secantus_core::deadline::ticks_to_check();
        secantus_core::deadline::resume_ticks(outer);
        ticked.map_err(Into::into)
    }

    /// The interrupt checks a streamed `$lookup`'s plan made while the batch
    /// of `rows` was pulled from it: each `coscan` and `unwind` of its tree
    /// checks on every 128th call it has had, over the cursor's life
    /// (`CanInterrupt::checkForInterruptNoYield`, RM-1101). The plan is run
    /// again for the rows handed over so far, its counts the stages' calls.
    fn check_joined(
        &mut self,
        storage: &dyn Storage,
        rows: usize,
        over: bool,
        asked_end: bool,
    ) -> Result<(), CommandError> {
        let Some(joined) = self.joined.as_mut() else {
            return Ok(());
        };
        joined.returned += rows;
        let demand = (!over && !joined.grouped).then_some(if joined.streamed {
            joined.pulled
        } else {
            joined.returned
        });
        // The counts below are worked out over the collections joined, held
        // whole several times over for each batch: past `MOST_COUNTED` they
        // are not, and the log line prints none.
        let from = joined.spec.iter().filter_map(|s| s.get_str("from").ok());
        let local = joined.local.is_none().then_some(self.coll.as_str());
        for coll in from.chain(local) {
            if crate::views::is_view(storage, &self.db, coll) {
                continue;
            }
            let sizes = storage
                .collection_sizes(&self.db, coll)
                .map_err(crate::util::command_error)?;
            if sizes.data_size + sizes.records * PER_DOCUMENT > MOST_COUNTED {
                secantus_core::deadline::yields_unmodelled();
                return Ok(());
            }
        }
        // The hash joins read their foreign sides when the first row is
        // asked for, and an indexed or nested loop join pings for each row
        // it is asked for; each pings the yield policy as its stages do
        // (RM-355). A join whose stages are not counted leaves the
        // operation's `numYields` unknown.
        if joined.returned > 0 || joined.pulled > 0 || over {
            let pings = secantus_core::deadline::without_counting(|| {
                let _quiet = crate::topstats::uncounted();
                crate::explain::lookup_hash_pings(
                    storage,
                    &self.db,
                    &self.coll,
                    &joined.spec,
                    joined.allow_disk_use,
                    self.collation.as_ref(),
                    demand,
                    joined.local.as_deref(),
                )
            });
            // A `$group` on top of the joins reads every row, which its
            // first `getNext` does; its own `HashAggStage` is then asked
            // for each group and for its end (RM-355).
            let pings = pings.map(|p| {
                if joined.grouped {
                    p + joined.returned as i64 + i64::from(over && asked_end)
                } else {
                    p
                }
            });
            match pings {
                Some(total) => {
                    let new = total - joined.pinged;
                    joined.pinged = joined.pinged.max(total);
                    if new > 0 {
                        if let Feed::Plan(source) = &self.feed {
                            source.resume_tracker();
                        }
                        let pinged = secantus_core::deadline::work_units(new);
                        if let Feed::Plan(source) = &mut self.feed {
                            source.sync_tracker();
                        }
                        pinged?;
                    }
                }
                None => secantus_core::deadline::yields_unmodelled(),
            }
        }
        let Some(joined) = self.joined.as_mut() else {
            return Ok(());
        };
        let calls = secantus_core::deadline::without_counting(|| {
            let _quiet = crate::topstats::uncounted();
            crate::explain::lookup_interrupt_calls(
                storage,
                &self.db,
                &self.coll,
                &joined.spec,
                joined.allow_disk_use,
                self.collation.as_ref(),
                demand,
                joined.local.as_deref(),
            )
        });
        let Some(calls) = calls else {
            return Ok(());
        };
        joined.calls.resize(calls.len().max(joined.calls.len()), 0);
        for (seen, now) in joined.calls.iter_mut().zip(calls) {
            for _ in 0..(now / 128 - *seen / 128).max(0) {
                secantus_core::deadline::check_for_interrupt()?;
            }
            *seen = now;
        }
        secantus_core::deadline::pipeline_counted();
        Ok(())
    }

    /// The stages the plan runs in the slot-based engine, when a cursor stage
    /// buffers the results of a `$lookup` among them.
    fn weighing_stages(&self) -> Option<Vec<Bson>> {
        let joined = self.joined.as_ref().filter(|j| j.streamed)?;
        if joined
            .spec
            .iter()
            .any(|s| s.get_str("as").is_ok_and(|a| a.contains('.')))
        {
            return None;
        }
        let end = self.stages.iter().position(|s| {
            s.as_document()
                .is_some_and(|d| d.get_bool(secantus_core::sbe::ENGINE_STAGE) == Ok(false))
        })?;
        Some(self.stages[..=end].to_vec())
    }

    /// What the plan's result for the local document `doc` weighs toward
    /// the cursor stage's buffer ([`crate::doc_size`]): the `$lookup`s run
    /// for it, uncounted, as the stage is read ahead.
    fn weigh(&self, storage: &dyn Storage, prefix: &[Bson], doc: &[u8]) -> Option<usize> {
        let local = crate::util::decode_docs(vec![doc.to_vec()]).ok()?;
        let made = secantus_core::deadline::without_counting(|| {
            let _quiet = crate::topstats::uncounted();
            crate::explain::order::uncounted(|| {
                self.run_stages(storage, local, &mut prefix.to_vec(), 0)
            })
        })
        .ok()?;
        let [result] = <[Document; 1]>::try_from(made).ok()?;
        crate::doc_size::object(&result)
    }

    /// Whether this cursor reads through a cursor stage whose stages after
    /// it are counted (see [`COUNTED_STAGES`]).
    fn ticking(&self) -> bool {
        self.counted && self.buffer.is_some() && !(self.sbe && self.unpacks)
    }

    /// mongod's stages' `getNext` calls, `n` of them, each a tick of the
    /// pipeline's interrupt checker.
    /// `n` calls of a `block_to_row`, whose checker is its own.
    fn block_tick(&mut self, n: usize) -> Result<(), CommandError> {
        let pipeline = secantus_core::deadline::ticks_to_check();
        secantus_core::deadline::resume_ticks(self.block_countdown);
        let ran = secantus_core::deadline::tick_stages(n as u64);
        self.block_countdown = secantus_core::deadline::ticks_to_check();
        secantus_core::deadline::resume_ticks(pipeline);
        Ok(ran?)
    }

    fn agg_tick(&mut self, n: usize) -> Result<(), CommandError> {
        let pipeline = secantus_core::deadline::ticks_to_check();
        secantus_core::deadline::resume_ticks(self.agg_countdown);
        let ran = secantus_core::deadline::tick_stages(n as u64);
        self.agg_countdown = secantus_core::deadline::ticks_to_check();
        secantus_core::deadline::resume_ticks(pipeline);
        Ok(ran?)
    }

    fn tick(&self, n: usize) -> Result<(), CommandError> {
        if self.ticking() {
            secantus_core::deadline::tick_stages(n as u64)?;
        }
        Ok(())
    }

    /// Still reading the collection the cursor was opened on.
    fn reading_collection(&self) -> bool {
        self.start == 0 && !self.source_done
    }

    /// A `$limit` at or after `start` has passed all it will: documents
    /// that run from `start` go no further.
    fn limited(&self, start: usize) -> bool {
        (start..self.stages.len()).any(|i| {
            self.counts[i] == Some(0)
                && self.stages[i]
                    .as_document()
                    .is_some_and(|d| d.contains_key("$limit"))
        })
    }

    /// The sub-pipeline of `union`, opened as [`Self::open_union`] opens one.
    fn open_staged_union(
        &self,
        storage: &dyn Storage,
        union: &StagedUnion,
    ) -> Result<Option<Feed>, CommandError> {
        let (front, tail) = split_staged(&union.stages, union.pushed);
        let ask = Ask {
            db: &self.db,
            coll: &union.base,
            ns: &self.ns,
            pipeline: front,
            hint: None,
            vars: &self.vars,
            batch_size: 0,
            command: &self.command,
            collation: self.collation.as_ref(),
            direct: false,
            kept: 0,
            reads: None,
            in_union: false,
        };
        let mut inner = if !union.exists {
            // An executor that finds no collection, planned by no planner.
            let mut inner = AggStream::new(
                Feed::Read(Vec::new()),
                Some(FIRST_BUFFER),
                front.to_vec(),
                &ask,
            );
            inner.nothing_there = true;
            inner
        } else if union.pushed > 0 {
            let plan = |pipeline: &[Bson]| {
                crate::explain::front_planned_unread(
                    storage,
                    &self.db,
                    &union.base,
                    pipeline,
                    None,
                    self.collation.as_ref(),
                );
                let mut command = doc! {
                    "aggregate": &union.base, "pipeline": pipeline.to_vec(), "cursor": {},
                };
                if let Some(c) = self.command.get("collation") {
                    command.insert("collation", c.clone());
                }
                crate::explain::summary::plan_info_unhashed(storage, &self.db, &command);
            };
            crate::explain::plans_again();
            plan(&union.stages);
            crate::explain::plans_nothing();
            let head = doc! {
                "$unionWith": {
                    "coll": &union.base,
                    "pipeline": union.stages[..union.pushed].to_vec(),
                }
            };
            // What it examines is counted where it runs: no cursor stage here
            // reads the collection.
            let docs = {
                let _nested = crate::foreign_reads::nested();
                self.read_whole(storage, Bson::Document(head))?
            };
            let mut head = AggStream::new(
                Feed::Read(crate::util::encode_docs(docs)?),
                None,
                Vec::new(),
                &ask,
            );
            head.nested = true;
            // Under the query's own limit the first buffer takes it all.
            let limit = crate::explain::pipeline_canonical(&union.base, &union.stages).limit;
            let first = if limit > 0 {
                usize::MAX / 2
            } else {
                FIRST_BUFFER
            };
            let mut inner = AggStream::new(
                Feed::Union(Box::new(head)),
                Some(first),
                front.to_vec(),
                &ask,
            );
            inner.sbe_head = true;
            inner
        } else {
            crate::explain::plans_again();
            let built = build(storage, &ask, true);
            crate::explain::plans_nothing();
            let Some((mut inner, _)) = built? else {
                return Ok(None);
            };
            inner.summary = None;
            inner
        };
        crate::lock_manager::let_statement_ticket_go();
        crate::lock_manager::global_read()?;
        inner.modelled = true;
        inner.counted = true;
        if !tail.is_empty() {
            inner.block_on(tail);
        }
        Ok(Some(Feed::Union(Box::new(inner))))
    }

    /// What `stage`, a `$unionWith`, adds, read at once.
    fn read_whole(
        &self,
        storage: &dyn Storage,
        stage: Bson,
    ) -> Result<Vec<Document>, CommandError> {
        let _command = crate::aggregate::InCommand::enter(&self.ns);
        let _engine = secantus_core::sbe::enter(false);
        let _budgets = secantus_core::memlimit::with_budgets(self.budgets);
        let _spill = secantus_core::spill_table::with_tables(storage.spill_tables());
        crate::aggregate::run_segmented(
            Vec::new(),
            &[stage],
            &self.db,
            Some(&self.coll),
            &self.vars,
            storage,
            self.collation.as_ref(),
            &self.command,
            None,
        )
    }

    /// The pipeline of the `$unionWith` at `at`, opened now that the cursor
    /// has reached it: read through a cursor stage of its own when it
    /// streams over a collection (measured 8.2.11, 2026-10-25), else whole.
    fn open_union(&self, storage: &dyn Storage, at: usize) -> Result<Feed, CommandError> {
        // Held to the command's limits, in a `getMore` as in its first batch.
        let _budgets = secantus_core::memlimit::with_budgets(self.budgets);
        let _disk_use = secantus_core::memlimit::allow_disk_use(
            self.command.get_bool("allowDiskUse").unwrap_or(true),
        );
        let spec = self.stages[at]
            .as_document()
            .and_then(|d| d.get("$unionWith"))
            .cloned()
            .unwrap_or(Bson::Null);
        // A union of `$documents` reads no collection: its stages run over
        // the one empty document a `$queue` holds, ticking a checker of
        // their own, with no cursor stage's lock to take.
        if self.counted {
            if let Some(stages) = documents_union(&self.stages[at]) {
                let ask = Ask {
                    db: &self.db,
                    coll: &self.coll,
                    ns: &self.ns,
                    pipeline: &stages,
                    hint: None,
                    vars: &self.vars,
                    batch_size: 0,
                    command: &self.command,
                    collation: self.collation.as_ref(),
                    direct: false,
                    kept: 0,
                    reads: None,
                    in_union: false,
                };
                let queue = crate::util::encode_docs(vec![Document::new()])?;
                let mut inner =
                    AggStream::new(Feed::Read(queue), Some(FIRST_BUFFER), stages.clone(), &ask);
                inner.modelled = true;
                inner.counted = true;
                let (front, tail) = split_blocking(&stages);
                if !tail.is_empty() {
                    inner.blocking = Some(front.len());
                    inner.whole = true;
                }
                return Ok(Feed::Union(Box::new(inner)));
            }
        }
        if self.counted && plain_union(storage, &self.db, &self.stages[at]).is_none() {
            if let Some(union) =
                staged_union(storage, &self.db, &self.stages[at], self.collation.as_ref())
            {
                if let Some(feed) = self.open_staged_union(storage, &union)? {
                    return Ok(feed);
                }
            }
        }
        // A union of a time-series collection reads the buckets through the
        // cursor stage and the unpacking stage, as the whole pipeline does.
        if self.counted {
            if let Some(BucketUnion {
                from,
                stages: user,
                kept,
                classic,
                sbe_cursor,
            }) = time_series_union(storage, &self.db, &self.command, &self.stages[at])
            {
                // A `$match` split around a `$project` leaves the part
                // behind it to the cursor stage's own pipeline.
                let (user, behind) = match kept {
                    0 => split_around_a_project(&user).unwrap_or((user, Vec::new())),
                    _ => (user, Vec::new()),
                };
                // A guarded one is the classic stages whole, the split
                // `$match`es among them.
                let (user, behind) = if classic {
                    (user.into_iter().chain(behind).collect(), Vec::new())
                } else {
                    (user, behind)
                };
                let ask = Ask {
                    db: &self.db,
                    coll: &from,
                    ns: &self.ns,
                    pipeline: &user,
                    hint: None,
                    vars: &self.vars,
                    batch_size: 0,
                    command: &self.command,
                    collation: self.collation.as_ref(),
                    direct: false,
                    kept,
                    reads: None,
                    in_union: classic,
                };
                crate::explain::plans_again();
                let built = time_series(storage, &ask);
                crate::explain::plans_nothing();
                if let Some((mut inner, _)) = built? {
                    if inner.counted {
                        inner.summary = None;
                        crate::lock_manager::let_statement_ticket_go();
                        crate::lock_manager::global_read()?;
                        if sbe_cursor {
                            // The slot-based plan is the one buffer's source
                            // of a cursor stage of its own, as under a `$group`.
                            inner.nested = true;
                            let mut outer = AggStream::new(
                                Feed::Union(Box::new(inner)),
                                Some(FIRST_BUFFER),
                                behind,
                                &ask,
                            );
                            outer.modelled = true;
                            outer.counted = true;
                            outer.cursor_stage = true;
                            outer.sbe_head = true;
                            return Ok(Feed::Union(Box::new(outer)));
                        }
                        return Ok(Feed::Union(Box::new(inner)));
                    }
                }
            }
        }
        let (from, pipeline): (Option<&str>, Vec<Bson>) = match &spec {
            Bson::String(s) => (Some(s.as_str()), Vec::new()),
            Bson::Document(d) => (
                d.get_str("coll").ok(),
                d.get_array("pipeline").cloned().unwrap_or_default(),
            ),
            _ => (None, Vec::new()),
        };
        // A view is read as `$unionWith` resolves it: its pipeline ahead of
        // the union's own, over the collection it is a view of
        // (`buildPipelineFromViewDefinition`, RM-1101).
        let base: String;
        let (from, pipeline) = match from {
            Some(name)
                if storage
                    .get_collection_options(&self.db, name)
                    .is_ok_and(|o| o.contains_key("viewOn")) =>
            {
                match resolve_from(storage, &self.db, name) {
                    Some((on, mut resolved)) => {
                        base = on;
                        resolved.extend(pipeline);
                        (Some(base.as_str()), resolved)
                    }
                    None => (from, pipeline),
                }
            }
            _ => (from, pipeline),
        };
        if let Some(from) = from {
            let ns = Some(self.ns.as_str());
            crate::aggregate::nested_meta_sort_problem(storage, &self.db, from, &pipeline, ns)?;
        }
        // A default collation or a time-series collection is read as the
        // whole pipeline reads it.
        // Under `notablescan` too, whose check of the read is the whole
        // pipeline's.
        // One that is a search is read whole.
        let plain = self.notablescan.is_none()
            && !crate::text_pipeline::searches(&pipeline)
            // One with no name is refused there.
            && from.filter(|c| !c.is_empty()).is_some_and(|c| {
                storage
                    .get_collection_options(&self.db, c)
                    .map_or(true, |o| {
                        !o.contains_key("viewOn")
                            && !o.contains_key("collation")
                            && !o.contains_key("timeseries")
                    })
            });
        if let (true, Some(from)) = (plain, from) {
            let ask = Ask {
                db: &self.db,
                coll: from,
                ns: &self.ns,
                pipeline: &pipeline,
                hint: None,
                vars: &self.vars,
                batch_size: 0,
                command: &self.command,
                collation: self.collation.as_ref(),
                direct: false,
                kept: 0,
                reads: None,
                in_union: false,
            };
            let counted =
                self.counted && plain_union(storage, &self.db, &self.stages[at]).is_some();
            if counted {
                crate::explain::plans_again();
            }
            let built = build(storage, &ask, true);
            if counted {
                crate::explain::plans_nothing();
            }
            if let Some((mut inner, _)) = built? {
                inner.summary = None;
                // A counted pipeline prepares the sub-pipeline when the
                // cursor reaches it: the collection is locked again, and the
                // cursor stage it reads through counts its own buffers and
                // ticks (RM-1101). The cursor stage's end was found by the
                // call that reached it.
                if counted {
                    crate::lock_manager::let_statement_ticket_go();
                    crate::lock_manager::global_read()?;
                    inner.modelled = true;
                    inner.counted = true;
                }
                return Ok(Feed::Union(Box::new(inner)));
            }
        }
        let _command = crate::aggregate::InCommand::enter(&self.ns);
        let _engine = secantus_core::sbe::enter(false);
        let _spill = secantus_core::spill_table::with_tables(storage.spill_tables());
        let union = crate::aggregate::open_union(
            Some(&spec),
            &self.db,
            &self.vars,
            storage,
            self.collation.as_ref(),
        )?;
        Ok(match union {
            crate::pipe::Union::Held(docs) => Feed::Read(crate::util::encode_docs(docs)?),
            crate::pipe::Union::Nested(nested) => Feed::Nested(nested),
        })
    }

    /// Close the unions read so far, as the stage behind them does once it
    /// needs no more of them: what they examined, counted again for the ones
    /// that ran out and for the first time for the one that did not.
    fn close_unions(&mut self) -> (i64, i64) {
        let (mut keys, mut docs) = std::mem::take(&mut self.unions_read);
        self.union_ended = None;
        if let Some((k, d)) = self.union_open.take() {
            keys += k;
            docs += d;
            if let Feed::Union(inner) = &mut self.feed {
                let (k, d) = inner.close_unions();
                keys += k;
                docs += d;
            }
        }
        (keys, docs)
    }

    /// The feed's next documents: a cursor-stage buffer, or what the batch
    /// still wants (`left`, 0: as many as fit) when the read is the batch's.
    fn read_feed(
        &mut self,
        storage: &dyn Storage,
        left: usize,
        max_bytes: usize,
    ) -> Result<StreamedBatch, CommandError> {
        let read = if self.union_open.is_some() {
            let (read, (k, d)) =
                crate::foreign_reads::apart(|| self.read_feed_from(storage, left, max_bytes));
            let mut read = read?;
            if let Some(open) = self.union_open.as_mut() {
                open.0 += k + std::mem::take(&mut read.keys_examined);
                open.1 += d + std::mem::take(&mut read.docs_examined);
            }
            read
        } else {
            self.read_feed_from(storage, left, max_bytes)?
        };
        if let Some(joined) = self.joined.as_mut() {
            joined.pulled += read.docs.len();
            // Kept for the counts [`check_joined`](Self::check_joined) makes,
            // which are of no more than `MOST_COUNTED`.
            joined.local_bytes += read
                .docs
                .iter()
                .map(|d| d.len() as i64 + PER_DOCUMENT)
                .sum::<i64>();
            if joined.local.is_some() && joined.local_bytes > MOST_COUNTED {
                self.joined = None;
                self.declined = true;
                // Nor is the join then one of the classic engine's.
                self.counted = false;
            } else if let Some(local) = joined.local.as_mut() {
                local.extend(crate::util::decode_docs(read.docs.clone())?);
            }
        }
        Ok(read)
    }

    fn read_feed_from(
        &mut self,
        storage: &dyn Storage,
        left: usize,
        max_bytes: usize,
    ) -> Result<StreamedBatch, CommandError> {
        // What the cursor stage holds is returned; the next read fails
        // (measured 8.2.11, 2026-10-25: 31 more documents of a buffer of 32,
        // then 175, the whole `getMore`).
        if let Some(reason) = &self.gone {
            return Err(CommandError::new(175, "QueryPlanKilled", reason.clone()));
        }
        let ns = self.ns.clone();
        let read_error = |e| crate::util::read_error_on_namespace(e, "aggregate", &ns);
        // A `$lookup`'s joined arrays make the results the plan hands the
        // cursor stage far larger than the documents it reads: its buffer
        // is cut by what they weigh (RM-1101).
        let mut weighed = None;
        if let (Some(n), Some(prefix)) = (self.buffer, self.weighing_stages()) {
            if let Feed::Plan(mut source) =
                std::mem::replace(&mut self.feed, Feed::Read(Vec::new()))
            {
                let engine = secantus_core::sbe::enter(self.sbe);
                let read = {
                    let weigh = |doc: &[u8]| self.weigh(storage, &prefix, doc);
                    source.next_weighed_buffer(storage, n, BUFFER_BYTES, &weigh)
                };
                drop(engine);
                self.feed = Feed::Plan(source);
                weighed = Some(read);
            }
        }
        match &mut self.feed {
            Feed::Plan(source) => {
                let engine = secantus_core::sbe::enter(self.sbe);
                let read = match self.buffer {
                    Some(n) => {
                        // mongod's cursor stage takes the collection again
                        // for each refill (`DocumentSourceCursor::loadBatch`):
                        // the global IS, its ticket, and the check the
                        // lock's grant makes (RM-360).
                        if (self.modelled || self.loads_only)
                            && self.cursor_stage
                            && !self.abandoned
                        {
                            crate::lock_manager::let_statement_ticket_go();
                            crate::lock_manager::global_read()?;
                        }
                        self.buffer = Some(n.saturating_mul(2));
                        let read = match weighed.take() {
                            Some(read) => read,
                            None => source.next_buffer(storage, n, BUFFER_BYTES),
                        };
                        // The load ends in `releaseAllAcquiredResources`: a
                        // save, a detach and a reattach, which starts the
                        // plan executor's yield tracker again
                        // (`PlanExecutorImpl::reattachToOperationContext`
                        // calls `resetTimer`, r8.2.11), so the pings a load
                        // left short of the iterations are not carried to
                        // the next (`[$addFields]` over 100 documents at 10
                        // iterations: 3 + 6 + 0 yields, not 10; RM-355).
                        secantus_core::deadline::start_yield_clock();
                        // A query-layer sort read through the cursor stage
                        // is reported once for each buffer the stage loads
                        // (RM-326): the first load ran it and counted it.
                        if self.loaded {
                            if let Some(sort) = source.sort_counts() {
                                secantus_core::memlimit::add_sort_counts(&sort, 1);
                            }
                        }
                        self.loaded = true;
                        read
                    }
                    None => source.next_batch(storage, left, max_bytes),
                }
                .map_err(read_error)?;
                drop(engine);
                let (record_id, index_key) = self.metas;
                // mongod has an index key only for a read of one index scan.
                let index_key = index_key && source.single_scan();
                let docs = if let Some(geo) = &self.geo_near {
                    let decoded = crate::util::decode_docs(read.docs)?;
                    crate::util::encode_docs(
                        decoded
                            .into_iter()
                            .filter_map(|d| geo.annotate(d))
                            .collect(),
                    )?
                } else if record_id || index_key {
                    let mut decoded = crate::util::decode_docs(read.docs)?;
                    for (i, doc) in decoded.iter_mut().enumerate() {
                        if record_id {
                            doc.insert(crate::agg_meta::RECORD_ID, read.rids[i].to_bson());
                        }
                        if let (true, Some(key)) = (index_key, &read.keys[i]) {
                            doc.insert(crate::agg_meta::INDEX_KEY, Bson::Document(key.clone()));
                        }
                    }
                    crate::util::encode_docs(decoded)?
                } else {
                    read.docs
                };
                Ok(StreamedBatch {
                    docs,
                    exhausted: read.exhausted,
                    keys_examined: read.keys_examined,
                    docs_examined: read.docs_examined,
                })
            }
            Feed::Buckets(scan) => {
                let n = if self.per_bucket {
                    self.buffer.unwrap_or(FIRST_BUFFER)
                } else {
                    scan.refill_size()
                };
                // The cursor stage takes the global lock for each buffer it
                // loads, as over any collection (RM-1101).
                if self.modelled && self.cursor_stage {
                    crate::lock_manager::let_statement_ticket_go();
                    crate::lock_manager::global_read()?;
                }
                let read = scan.next_buffer(storage, n, BUFFER_BYTES)?;
                if self.unpacks {
                    // A descending bounded sort has a `$match` on each
                    // bucket's span ahead of the unpacking stage: a call
                    // of its own for each bucket.
                    let first = 1 + u64::from(self.bounded.as_ref().is_some_and(|b| !b.ascending));
                    for size in &read.sizes {
                        self.fresh_extra.push(first);
                        self.fresh_extra
                            .extend(std::iter::repeat_n(0, size.saturating_sub(1)));
                    }
                }
                if self.bounded.is_some() {
                    let buckets = read.mins.into_iter().zip(read.fields);
                    for (size, bucket) in read.sizes.iter().zip(buckets) {
                        self.fresh_bound.extend(std::iter::repeat_n(bucket, *size));
                    }
                }
                Ok(StreamedBatch {
                    docs: read.docs,
                    exhausted: read.exhausted || scan.limit_reached(),
                    keys_examined: read.keys,
                    docs_examined: read.examined,
                })
            }
            Feed::Union(inner) => {
                // The sub-pipeline has an expression context, and so an
                // interrupt checker, of its own.
                let outer = secantus_core::deadline::ticks_to_check();
                // A `$limit` behind the union stops asking its source once
                // it has its count, and mongod's `getNext` pulls one
                // document through the sub-pipeline's stages at a time: one
                // is read, so the burst an `$unwind` makes is not pulled
                // past the document the limit stops at.
                let counting = self.counts[self.start..].iter().enumerate().any(|(i, c)| {
                    c.is_some_and(|n| n > 0) && stage_name(&self.stages[self.start + i]) == "$limit"
                });
                let left = if counting { 1 } else { left };
                // The cursor stage over the slot-based plan takes the global
                // lock for each buffer it loads (32 groups, then twice as
                // many) and asks the plan for all of them at once.
                let left = if self.sbe_head {
                    if self.modelled {
                        crate::lock_manager::let_statement_ticket_go();
                        crate::lock_manager::global_read()?;
                    }
                    let n = self.buffer.unwrap_or(FIRST_BUFFER);
                    self.buffer = Some(n.saturating_mul(2));
                    n
                } else {
                    left
                };
                // It is part of this command, under the same limits.
                inner.budgets = self.budgets;
                let read = inner.next_batch(storage, left, max_bytes);
                secantus_core::deadline::resume_ticks(outer);
                read
            }
            Feed::Nested(nested) => {
                let _command = crate::aggregate::InCommand::enter(&self.ns);
                let _budgets = secantus_core::memlimit::with_budgets(self.budgets);
                let _spill = secantus_core::spill_table::with_tables(storage.spill_tables());
                let _disk_use = secantus_core::memlimit::allow_disk_use(
                    self.command.get_bool("allowDiskUse").unwrap_or(true),
                );
                let _sub = crate::aggregate::in_union();
                let docs = nested.next_raw(storage)?;
                Ok(StreamedBatch {
                    exhausted: docs.is_none(),
                    docs: docs.unwrap_or_default(),
                    keys_examined: 0,
                    docs_examined: 0,
                })
            }
            Feed::Read(docs) if self.nothing_there && self.modelled => {
                // The cursor stage of a read of nothing loads its one buffer
                // as the others do.
                crate::lock_manager::let_statement_ticket_go();
                crate::lock_manager::global_read()?;
                Ok(StreamedBatch {
                    docs: std::mem::take(docs),
                    exhausted: true,
                    keys_examined: 0,
                    docs_examined: 0,
                })
            }
            Feed::Read(docs) => Ok(StreamedBatch {
                docs: std::mem::take(docs),
                exhausted: true,
                keys_examined: 0,
                docs_examined: 0,
            }),
        }
    }

    /// Run `docs` through the stages from `start`, counting off each
    /// `$skip` and `$limit`; a `$unionWith` passes them on.
    fn run(
        &mut self,
        storage: &dyn Storage,
        docs: Vec<Document>,
    ) -> Result<Vec<Document>, CommandError> {
        let mut docs = docs;
        let mut run: Vec<Bson> = Vec::new();
        let mut from = self.start;
        for i in self.start..self.stages.len() {
            if stage_name(&self.stages[i]) == "$unionWith" {
                if run.is_empty() {
                    from = i + 1;
                }
                continue;
            }
            let Some(left) = self.counts[i] else {
                if run.is_empty() {
                    from = i;
                }
                run.push(self.stages[i].clone());
                continue;
            };
            docs = self.run_stages(storage, docs, &mut run, from)?;
            let skip = stage_name(&self.stages[i]) == "$skip";
            let n = (left.max(0) as usize).min(docs.len());
            if skip {
                docs.drain(..n);
            } else {
                docs.truncate(n);
            }
            self.counts[i] = Some(left - n as i64);
        }
        self.run_stages(storage, docs, &mut run, from)
    }

    /// [`run`](Self::run), one stage at a time, with the `getNext` calls
    /// that pulled each document out: mongod's pipeline pulls a document
    /// through a `getNext` of every stage it passes, the cursor stage's
    /// first, each a tick of its interrupt checker (RM-360). A document's
    /// calls are counted when a batch returns it, as mongod makes them when
    /// its cursor asks for it; a stage that takes in a document and passes
    /// none on (`$skip`, an `$unwind` of an empty array) owes its calls to
    /// the next document it passes on, or to the end of the pipeline.
    fn run_counted(
        &mut self,
        storage: &dyn Storage,
        docs: Vec<Document>,
    ) -> Result<Vec<(Document, Pull)>, CommandError> {
        let extra = std::mem::take(&mut self.chunk_extra);
        let mut items: Vec<(Document, Pull)> = docs
            .into_iter()
            .enumerate()
            .map(|(i, d)| {
                (
                    d,
                    Pull::ticks(u64::from(!self.bucket_level) + extra.get(i).copied().unwrap_or(0)),
                )
            })
            .collect();
        for i in self.start..self.blocking.unwrap_or(self.stages.len()) {
            let own = u64::from(i >= self.in_plan && !self.absorbs[i]);
            let mut owed = std::mem::take(&mut self.owed[i]);
            let mut passed: Vec<(Document, Pull)> = Vec::with_capacity(items.len());
            // What a stage that drops documents owes once the last it passes
            // on is behind it: the calls of the documents it dropped after it,
            // which are not those of the documents it passed on.
            let mut trailing = Pull::default();
            match self.counts[i] {
                // A `$limit` passes on its count and asks for no more: the
                // documents after it were never pulled, nor their calls made.
                Some(left) if stage_name(&self.stages[i]) == "$limit" => {
                    let n = (left.max(0) as usize).min(items.len());
                    items.truncate(n);
                    self.counts[i] = Some(left - n as i64);
                    passed = items;
                }
                // `$skip`.
                Some(left) => {
                    let n = (left.max(0) as usize).min(items.len());
                    for (_, t) in items.drain(..n) {
                        owed.add(t);
                    }
                    self.counts[i] = Some(left - n as i64);
                    passed = items;
                }
                // A filter pulls from its source until a document passes:
                // those it drops owe their calls to the next it passes on.
                None if matches!(stage_name(&self.stages[i]), "$match" | "$redact") => {
                    // A `$match` the unpacking stage took in drops its
                    // measurements without a `getNext` of its own: what
                    // it owes the next it passes on is the bucket fetches.
                    let absorbed = self.unpacks && i < self.in_plan;
                    for (doc, t) in items {
                        let mut one = vec![self.stages[i].clone()];
                        let made = self.run_stages(storage, vec![doc], &mut one, i)?;
                        owed.add(if absorbed && made.is_empty() {
                            Pull::ticks(t.ticks.saturating_sub(1))
                        } else {
                            t
                        });
                        match <[Document; 1]>::try_from(made) {
                            Ok([d]) => passed.push((d, std::mem::take(&mut owed))),
                            Err(made) if made.is_empty() => {}
                            Err(_) => self.counted = false,
                        }
                    }
                    trailing = std::mem::take(&mut owed);
                }
                None if stage_name(&self.stages[i]) == "$unwind" => {
                    for (doc, mut t) in items {
                        // The `$lookup` before it that took it in pulls its
                        // sub-pipeline as the cursor takes each result.
                        let mut absorbed = Vec::new();
                        if i > 0 && self.absorbs[i - 1] {
                            let (mine, rest): (Vec<_>, Vec<_>) =
                                t.subs.drain(..).partition(|(at, _)| *at == i - 1);
                            t.subs = rest;
                            absorbed = mine;
                        }
                        let mut one = vec![self.stages[i].clone()];
                        let made = self.run_stages(storage, vec![doc], &mut one, i)?;
                        owed.add(t);
                        if made.is_empty() {
                            // No result to take: read at once, to its end.
                            owed.subs.extend(absorbed.iter().cloned());
                        }
                        for (k, d) in made.into_iter().enumerate() {
                            let mut pull = std::mem::take(&mut owed);
                            for (at, source) in &absorbed {
                                pull.steps.push((*at, (k == 0).then(|| source.clone())));
                            }
                            passed.push((d, pull));
                        }
                    }
                    trailing = std::mem::take(&mut owed);
                }
                // A `$unionWith` passes on what it is given (the
                // collection it reads is opened when the cursor reaches
                // its end).
                None if stage_name(&self.stages[i]) == "$unionWith" => {
                    passed = items;
                }
                None => {
                    // Behind an `$unwind` the cursor pulls the unwound
                    // documents through the `$lookup` as a batch asks for
                    // them, so their sub-pipelines run then.
                    // A `$limit` behind it pulls the documents as it counts
                    // its own, and asks for no more once it has them.
                    let lazy = self.absorbs[i]
                        || (self.start..i).any(|j| stage_name(&self.stages[j]) == "$unwind")
                        || self.stages[i + 1..]
                            .iter()
                            .any(|s| stage_name(s) == "$limit");
                    if stage_name(&self.stages[i]) == "$lookup" {
                        for (doc, t) in items.iter_mut() {
                            if lazy {
                                t.subs.push((i, doc.clone()));
                            } else {
                                self.run_sub_pipeline(storage, i, doc, false)
                                    .map_err(|e| crate::aggregate::joined_error(e, &self.ns))?;
                            }
                        }
                    }
                    let ticks: Vec<Pull> = items.iter().map(|(_, t)| t.clone()).collect();
                    let docs = items.into_iter().map(|(d, _)| d).collect();
                    let mut one = vec![self.stages[i].clone()];
                    if stage_name(&one[0]) == "$lookup" {
                        // In the engine it is of, which has a limit of its own.
                        let engine = self.stages[..i]
                            .iter()
                            .rfind(|s| stage_name(s) == secantus_core::sbe::ENGINE_STAGE);
                        one.splice(0..0, engine.cloned());
                        if crate::pipe::unwound_join(&self.stages, i).is_some() {
                            crate::aggregate::unwound_next();
                        }
                    }
                    let made = self.run_stages(storage, docs, &mut one, i)?;
                    // The counted stages pass each document on.
                    if made.len() != ticks.len() {
                        self.counted = false;
                    }
                    passed = made.into_iter().zip(ticks).collect();
                }
            }
            for (_, t) in passed.iter_mut() {
                t.ticks += own;
                t.add(std::mem::take(&mut owed));
            }
            owed.add(trailing);
            self.owed[i] = owed;
            items = passed;
        }
        Ok(items)
    }

    /// The next document `$_internalBoundedSort` returns, pulling its source
    /// only as far as `BoundedSorter` needs to have one ready
    /// (`DocumentSourceSort::doGetNext`): a call of its own, then for each
    /// document it takes in a call of the unpacking stage and, for the first
    /// of a bucket, of the cursor stage; the call that finds the source's end
    /// asks the unpacking stage and the cursor stage once more. `false`: the
    /// sorter is done and holds no more.
    fn bounded_next(
        &mut self,
        storage: &dyn Storage,
        max_bytes: usize,
        keys: &mut i64,
        examined: &mut i64,
    ) -> Result<bool, CommandError> {
        let _command = crate::aggregate::InCommand::enter(&self.ns);
        let _disk_use = secantus_core::memlimit::allow_disk_use(
            self.command.get_bool("allowDiskUse").unwrap_or(true),
        );
        let _budgets = secantus_core::memlimit::with_budgets(self.budgets);
        let _spill = secantus_core::spill_table::with_tables(storage.spill_tables());
        let mut ticks = 1u64;
        loop {
            let Some(sorter) = self.bounded.as_mut() else {
                return Ok(false);
            };
            match sorter.state() {
                SorterState::Ready => {
                    let held = sorter.held.pop().map_err(crate::aggregate::budget_error)?;
                    sorter.held.report(false);
                    let held = held.unwrap_or_default();
                    sorter.sorted += 1;
                    // The sort's own call is the one the stages after it
                    // count; what it pulled from its source goes with it.
                    self.read.push_back(held);
                    self.read_extra.push_back(ticks - 1);
                    return Ok(true);
                }
                SorterState::Done => return Ok(false),
                SorterState::Wait => {}
            }
            if self.sort_in.is_empty() {
                if self.sort_in_done {
                    // The source's end: the unpacking stage asks the cursor
                    // stage, which has nothing more (and so does a `$match`
                    // ahead of the unpacking of a descending sort).
                    ticks += u64::from(self.unpacks)
                        + u64::from(self.cursor_stage && !self.nothing_there)
                        + u64::from(!sorter.ascending);
                    sorter.done = true;
                    continue;
                }
                let read = self.read_feed(storage, 0, max_bytes)?;
                *keys += read.keys_examined;
                *examined += read.docs_examined;
                self.sort_in_done = read.exhausted;
                self.sort_in.extend(read.docs);
                self.sort_in_extra
                    .extend(std::mem::take(&mut self.fresh_extra));
                self.sort_in_bound
                    .extend(std::mem::take(&mut self.fresh_bound));
                continue;
            }
            let blob = self.sort_in.pop_front().unwrap_or_default();
            let extra = self.sort_in_extra.pop_front().unwrap_or(0);
            let bucket = self.sort_in_bound.pop_front().unwrap_or((0, 0));
            let doc = secantus_core::bsondoc::from_bytes(&blob[..])
                .map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))?;
            if !self.bounded_rows.is_empty()
                && !crate::ts_buckets::row_passes(&doc, &self.bounded_rows)?
            {
                continue;
            }
            ticks += 1 + extra;
            sorter.add(doc, blob, bucket)?;
        }
    }

    /// The `getNext` calls that find the pipeline over: one of each stage,
    /// down to the cursor stage, and those the stages still owe.
    /// A `$limit` that has passed its count ends the pipeline there: the
    /// calls stop at it, and what the stages before it owe was never made.
    fn calls_at_eof(&self) -> u64 {
        // The bounded sort found the source's end when it was last asked
        // for a document; this call finds its own.
        if self.bounded.is_some() {
            return (self.stages.len() - self.absorbs.iter().filter(|a| **a).count()) as u64
                + self.owed.iter().map(|o| o.ticks).sum::<u64>();
        }
        if self.blocking.is_some() {
            return self.tail_end;
        }
        let spent = (0..self.stages.len())
            .rev()
            .find(|&i| self.counts[i] == Some(0) && stage_name(&self.stages[i]) == "$limit");
        match spent {
            Some(at) => {
                (self.stages.len() - at.max(self.in_plan)) as u64
                    - self.absorbs[at.max(self.in_plan)..]
                        .iter()
                        .filter(|a| **a)
                        .count() as u64
                    + self.owed[at + 1..].iter().map(|o| o.ticks).sum::<u64>()
            }
            None => {
                // No cursor stage's call to a collection that is not there.
                let from = self.paid.unwrap_or(self.in_plan).max(self.in_plan);
                u64::from(self.unpacks)
                    + u64::from(self.paid.is_none() && self.cursor_stage && !self.nothing_there)
                    + (self.stages.len().saturating_sub(from)
                        - self.absorbs[from.min(self.stages.len())..]
                            .iter()
                            .filter(|a| **a)
                            .count()) as u64
                    + self.owed.iter().map(|o| o.ticks).sum::<u64>()
            }
        }
    }

    /// A pipeline with a blocking stage at `at`, read whole: the stages
    /// ahead of it are pulled through for every document and once more for
    /// the end, all by the blocking stage's first `getNext`, and its tail
    /// answers each pull of the cursor with the calls of the stages from the
    /// last blocking one, as [`blocking_ticks`] counts them (RM-1101).
    fn drain_blocking(
        &mut self,
        storage: &dyn Storage,
        all: Vec<Document>,
        at: usize,
    ) -> Result<(), CommandError> {
        // A `$group` read from an index's keys hands the stages behind it
        // documents with room for every field, which they size: one run of
        // all of them keeps it, where a second run of the rest would not.
        let grouped = self.loads_only.then(|| all.clone());
        let mut front = Vec::with_capacity(all.len());
        let extra = std::mem::take(&mut self.chunk_extra);
        let mut all = all.into_iter();
        let mut at_doc = 0;
        // Those behind a `$lookup` in runs, as a cursor that streams has
        // them.
        while all.len() > 0 || at_doc == 0 {
            let take = self.joins.unwrap_or(usize::MAX).min(all.len());
            self.chunk_extra = extra.iter().skip(at_doc).take(take).copied().collect();
            front.extend(self.run_counted(storage, all.by_ref().take(take).collect())?);
            self.joined(take);
            at_doc += take.max(1);
        }
        let mut drained: u64 = front.iter().map(|(_, pull)| pull.ticks).sum();
        drained += self.owed[..at].iter().map(|o| o.ticks).sum::<u64>();
        // The sub-pipelines of the `$lookup`s among them, run for each
        // document as the blocking stage pulls it.
        for (_, pull) in &front {
            self.run_pull(storage, pull)?;
        }
        let owed: Vec<Pull> = self.owed[..at].iter_mut().map(std::mem::take).collect();
        for pull in &owed {
            self.run_pull(storage, pull)?;
        }
        let open: Vec<usize> = self.live.iter().map(|(a, _)| *a).collect();
        for lookup in open {
            self.close_sub_pipeline(storage, lookup)?;
        }
        // The end of the stages ahead of it: the cursor stage's call, and
        // each of the stages, once.
        let from = self.in_plan.min(at);
        drained += u64::from(self.cursor_stage && !self.nothing_there)
            + u64::from(self.unpacks && !self.bucket_level)
            + (at - from - self.absorbs[from..at].iter().filter(|a| **a).count()) as u64;
        let docs: Vec<Document> = front.into_iter().map(|(d, _)| d).collect();
        let tail = self.stages[at..].to_vec();
        // Counting the calls runs the stages once more over copies of the
        // documents: past `MOST_COUNTED` they run once, uncounted, and the
        // log line prints no count.
        let mut bytes = 0i64;
        if docs.iter().any(|d| {
            bytes += crate::doc_size::object(d).unwrap_or(0) as i64 + PER_DOCUMENT;
            bytes > MOST_COUNTED
        }) {
            self.counted = false;
            let ran = self.run_stages(storage, docs, &mut self.stages[at..].to_vec(), at)?;
            self.out_calls
                .extend(std::iter::repeat_n(Pull::default(), ran.len()));
            self.out.extend(crate::util::encode_docs(ran)?);
            return Ok(());
        }
        // Run to count calls, whose checks are not the pipeline's.
        let counted = secantus_core::memlimit::rehearsed(|| {
            secantus_core::deadline::without_counting(|| {
                blocking_ticks(
                    storage,
                    &self.db,
                    &self.coll,
                    &self.vars,
                    &self.command,
                    self.collation.as_ref(),
                    docs.clone(),
                    &tail,
                )
            })
        });
        let (calls, _, answers) = counted?;
        let ran = match grouped {
            Some(all) => self.run_stages(storage, all, &mut self.stages.clone(), 0)?,
            None => self.run_stages(storage, docs, &mut self.stages[at..].to_vec(), at)?,
        };
        // The stages from the last blocking one answer every pull of the
        // cursor, and the one that finds its end, with the calls they make
        // in it: the rest is drained by the first.
        let answered: u64 = answers.iter().sum();
        self.tail_end = answers.last().copied().unwrap_or(0);
        self.closing = crate::union_reads::closing(&tail);
        self.tick(calls.saturating_sub(answered) as usize + drained as usize)?;
        let pulls: Vec<Pull> = answers
            .iter()
            .take(ran.len())
            .map(|t| Pull::ticks(*t))
            .collect();
        self.out_calls.extend(pulls);
        crate::util::check_results(&ran, &self.ns)?;
        self.out.extend(crate::util::encode_docs(ran)?);
        Ok(())
    }

    /// The pipeline's blocking stage was given [`LARGE`] bytes and there are
    /// more: it runs from here on as one that pulls its input ([`Pipe`]).
    ///
    /// [`LARGE`]: crate::explain::stream::LARGE
    fn pull(&mut self) {
        let env = crate::pipe::Env {
            db: self.db.clone(),
            coll: self.coll.clone(),
            ns: self.ns.clone(),
            vars: self.vars.clone(),
            collation: self.collation.clone(),
            command: self.command.clone(),
            budgets: self.budgets,
            facet: None,
        };
        // What is left of the pipeline, its `$skip`s and `$limit`s counted
        // down.
        let stages: Vec<Bson> = (self.start..self.stages.len())
            .map(|i| match (self.counts[i], stage_name(&self.stages[i])) {
                (Some(left), name @ ("$skip" | "$limit")) => {
                    let mut stage = Document::new();
                    stage.insert(name, left);
                    Bson::Document(stage)
                }
                _ => self.stages[i].clone(),
            })
            .collect();
        let mut pipe = Pipe::new(env, &stages, None, None);
        if !self.ran.borrow().is_empty() {
            pipe.ran.joins = (0..stages.len())
                .collect::<std::collections::BTreeSet<_>>()
                .into();
        }
        pipe.joins = JoinNotes {
            read: self.joins_read.take(),
            found: std::mem::take(&mut self.joins_found),
            ..Default::default()
        };
        self.large = Some(Box::new(pipe));
        self.counted = false;
        self.read_extra.clear();
    }

    /// Whether a stage can make several documents of one, or a large one.
    fn expands(&self) -> bool {
        !self.nested && self.stages.iter().any(crate::pipe::multiplies)
    }

    fn next_large(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        max_bytes: usize,
    ) -> Result<StreamedBatch, CommandError> {
        let Some(mut pipe) = self.large.take() else {
            return Err(CommandError::new(1, "InternalError", "no pipeline to pull"));
        };
        let (mut keys, mut examined) = std::mem::take(&mut self.large_read);
        let batch = pipe.next_batch(
            storage,
            &mut |storage: &dyn Storage| loop {
                if !self.read.is_empty() {
                    return Ok(Some(crate::pipe::chunk_of(&mut self.read)));
                }
                if self.source_done {
                    return Ok(None);
                }
                let read = self.read_feed(storage, 0, max_bytes)?;
                self.fresh_extra.clear();
                keys += read.keys_examined;
                examined += read.docs_examined;
                self.source_done = read.exhausted;
                self.read.extend(read.docs);
                if let Some((k, d)) = self.union_open.take_if(|_| read.exhausted) {
                    keys += k;
                    examined += d;
                    self.unions_read.0 += k;
                    self.unions_read.1 += d;
                }
            },
            want,
            max_bytes,
        );
        let closed = pipe.ran.closed.take();
        self.large = Some(pipe);
        let (docs, exhausted) = batch?;
        if closed {
            let (k, d) = self.close_unions();
            keys += k;
            examined += d;
        }
        Ok(StreamedBatch {
            docs,
            exhausted,
            keys_examined: keys,
            docs_examined: examined,
        })
    }

    /// The sub-pipelines a pull of the cursor runs: the `$lookup`s' for the
    /// document it takes, or the results it takes of one's.
    fn run_pull(&mut self, storage: &dyn Storage, pull: &Pull) -> Result<(), CommandError> {
        for (at, doc) in &pull.subs {
            self.run_sub_pipeline(storage, *at, doc, false)
                .map_err(|e| crate::aggregate::joined_error(e, &self.ns))?;
        }
        for (at, doc) in &pull.steps {
            match doc {
                // `DocumentSourceLookUp::unwindResult` takes the first
                // result and the one after it, which it keeps to know
                // whether more follow; each result it returns takes the
                // next.
                Some(doc) => {
                    self.run_sub_pipeline(storage, *at, doc, true)
                        .map_err(|e| crate::aggregate::joined_error(e, &self.ns))?;
                    self.step_sub_pipeline(storage, *at)?;
                }
                None => self.step_sub_pipeline(storage, *at)?,
            }
        }
        Ok(())
    }

    /// `ran` documents went through the `$lookup`s: how many the next run
    /// takes, by what they came to.
    fn joined(&mut self, ran: usize) {
        if self.joins.is_some() {
            let each = crate::aggregate::take_joined() / ran.max(1);
            let most = (JOINED_AT_ONCE / each.max(1)).max(1);
            self.joins = Some(most.min(ran * 2));
        }
    }

    fn run_stages(
        &self,
        storage: &dyn Storage,
        docs: Vec<Document>,
        stages: &mut Vec<Bson>,
        from: usize,
    ) -> Result<Vec<Document>, CommandError> {
        let stages = std::mem::take(stages);
        if docs.is_empty() || stages.is_empty() {
            return Ok(docs);
        }
        self.run_taken(storage, docs, stages, from)
    }

    /// Run `stages` over no document, for what they read all the same.
    fn run_empty(&self, storage: &dyn Storage, stages: &mut Vec<Bson>) -> Result<(), CommandError> {
        self.run_taken(storage, Vec::new(), std::mem::take(stages), 0)
            .map(drop)
    }

    fn run_taken(
        &self,
        storage: &dyn Storage,
        docs: Vec<Document>,
        stages: Vec<Bson>,
        from: usize,
    ) -> Result<Vec<Document>, CommandError> {
        // The stages run here are the pipeline's from `from`: what came
        // before decides the document a run-time error names (RM-809).
        let _behind = secantus_core::aggregate::behind_stages(&self.stages[..from]);
        let _command = crate::aggregate::InCommand::enter(&self.ns);
        let mut notes = JoinNotes {
            modelled: !self.notes_joins,
            ..Default::default()
        };
        let joins = note_joins(&mut notes);
        // The engine markers switch to SBE and back.
        let _engine = secantus_core::sbe::enter(false);
        // A run made for what it weighs is none of the cursor's.
        let again = crate::explain::order::is_uncounted() || !self.ran.borrow_mut().insert(from);
        let _again = crate::foreign_reads::continued(again);
        let _disk_use = secantus_core::memlimit::allow_disk_use(
            self.command.get_bool("allowDiskUse").unwrap_or(true),
        );
        let _budgets = secantus_core::memlimit::with_budgets(self.budgets);
        let _spill = secantus_core::spill_table::with_tables(storage.spill_tables());
        let made = crate::aggregate::run_segmented(
            docs,
            &stages,
            &self.db,
            Some(&self.coll),
            &self.vars,
            storage,
            self.collation.as_ref(),
            &self.command,
            None,
        );
        drop(joins);
        let mut read = self.joins_read.borrow_mut();
        for (join, ran) in notes.ran {
            *read.entry(join).or_default() += ran;
        }
        made
    }
}

impl StreamCursor for AggStream {
    fn next_batch(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        max_bytes: usize,
    ) -> Result<StreamedBatch, CommandError> {
        let _active = secantus_core::collation::activate(self.collation.as_ref());
        let _notablescan = crate::notablescan::aggregate_on(self.notablescan.clone());
        if self.large.is_some() {
            return self.next_large(storage, want, max_bytes);
        }
        // The pings of a plan the slot-based engine runs are not counted on
        // this path (RM-355).
        // A streamed `$lookup` counts its own in `check_joined`.
        if self.joined.is_none()
            && (self.sbe
                || self
                    .stages
                    .iter()
                    .any(|s| stage_name(s) == secantus_core::sbe::ENGINE_STAGE))
        {
            secantus_core::deadline::yields_unmodelled();
        }
        // A `getMore` of the slot-based engine's plan over a time-series
        // collection takes the locks of the view and of the buckets again
        // (measured 8.2.11, 2026-12-13: 5 checks for each, against the
        // classic engine's 3).
        if self.sbe
            && self.unpacks
            && self.counted
            && std::mem::replace(&mut self.served, true)
            && !self.nested
        {
            crate::lock_manager::global_read()?;
        }
        if std::mem::take(&mut self.express_check_owed) {
            let _ = secantus_core::deadline::check_for_interrupt();
        }
        // The pipeline's interrupt checker goes on from where the last
        // batch left it.
        if self.counted {
            secantus_core::deadline::resume_ticks(self.ticks);
        }
        let (mut keys, mut examined) = (0, 0);
        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut bytes = 0usize;
        let full = |out: &Vec<Vec<u8>>| want > 0 && out.len() >= want;
        let _pools = self.joins.map(|_| crate::aggregate::keep_pools());
        crate::aggregate::take_joined();
        // The pipeline ran out while filling the batch.
        let mut eof = false;
        'batch: loop {
            while let Some(blob) = self.out.pop_front() {
                // The calls that pulled it out are this batch's, even when
                // it is held for the next: mongod's cursor got it and keeps
                // it for the next batch.
                let pull = self.out_calls.pop_front().unwrap_or_default();
                self.tick(pull.ticks as usize)?;
                self.run_pull(storage, &pull)?;
                crate::pipe::fits(blob.len(), &self.ns)?;
                if !out.is_empty() && bytes + blob.len() > max_bytes {
                    self.out.push_front(blob);
                    self.out_calls.push_front(Pull::default());
                    break 'batch;
                }
                bytes += blob.len();
                out.push(blob);
                if full(&out) {
                    break 'batch;
                }
            }
            if self.limited(self.start) {
                let (k, d) = self.close_unions();
                keys += k;
                examined += d;
                self.read.clear();
                self.read_extra.clear();
                self.source_done = true;
            }
            if self.read.is_empty() {
                // The bounded sort returns a document as the stages after it
                // ask for one.
                if self.bounded.is_some() {
                    if self.bounded_next(storage, max_bytes, &mut keys, &mut examined)? {
                        continue;
                    }
                    if let Some(sorter) = self.bounded.as_mut() {
                        sorter.held.report(true);
                    }
                    self.source_done = true;
                }
                if self.source_done {
                    if let Some((k, d)) = self.union_open.take() {
                        keys += k;
                        examined += d;
                        self.union_ended = Some((k, d));
                        self.unions_read.0 += k;
                        self.unions_read.1 += d;
                    }
                    // The next `$unionWith`, opened as the cursor reaches it.
                    let Some(at) = self.unions.pop_front() else {
                        // A blocking `$sort` that was handed nothing ran
                        // too: the line says `hasSortStage` (`[$sort {m},
                        // $match {v: {$gte: 10000}}, $sort {v}]`, measured
                        // 8.2.11, 2026-12-16).
                        if self.whole && self.stages.iter().any(|s| stage_name(s) == "$sort") {
                            secantus_core::memlimit::note_sort_stage();
                        }
                        eof = true;
                        break;
                    };
                    if !self.limited(at + 1) {
                        // The call that reaches the union asks the stages
                        // ahead of it, which answer with their ends.
                        let from = self.paid.unwrap_or(self.in_plan.min(at));
                        let ends = at.saturating_sub(from)
                            - self.absorbs[from.min(at)..at]
                                .iter()
                                .filter(|a| **a)
                                .count();
                        let cursor = u64::from(
                            self.paid.is_none() && self.cursor_stage && !self.nothing_there,
                        );
                        self.tick(ends + cursor as usize)?;
                        self.paid = Some(at);
                        let (feed, examined_to_open) =
                            crate::foreign_reads::apart(|| self.open_union(storage, at));
                        self.feed =
                            feed.map_err(|e| crate::aggregate::joined_error(e, &self.ns))?;
                        self.union_open = Some(examined_to_open);
                        self.start = at + 1;
                        self.source_done = false;
                    }
                    continue;
                }
                let left = if want > 0 { want - out.len() } else { 0 };
                let read = self.read_feed(storage, left, max_bytes)?;
                keys += read.keys_examined;
                examined += read.docs_examined;
                self.source_done = read.exhausted;
                self.read.extend(read.docs);
                self.read_extra
                    .extend(std::mem::take(&mut self.fresh_extra));
                continue;
            }
            // A blocking stage runs once, over everything read.
            if self.whole {
                if !self.source_done {
                    let read = self.read_feed(storage, 0, max_bytes)?;
                    keys += read.keys_examined;
                    examined += read.docs_examined;
                    self.source_done = read.exhausted;
                    self.held += read.docs.iter().map(Vec::len).sum::<usize>();
                    self.read.extend(read.docs);
                    self.read_extra
                        .extend(std::mem::take(&mut self.fresh_extra));
                    if self.held >= crate::explain::stream::LARGE
                        && !self.source_done
                        && self.unions.is_empty()
                    {
                        self.pull();
                        (self.large_read.0, self.large_read.1) = (keys, examined);
                        return self.next_large(storage, want, max_bytes);
                    }
                    continue;
                }
                // The cursor stage's call for each bucket is made as the
                // blocking stage pulls the measurements out.
                self.chunk_extra = std::mem::take(&mut self.read_extra).into();
                let kept = (self.expands() && self.unions.is_empty())
                    .then(|| (self.read.clone(), self.counts.clone()));
                let all = crate::util::decode_docs(self.read.drain(..).collect())?;
                // Its stages are given what they make a part at a time once
                // that is too much to hold.
                let limit = kept
                    .is_some()
                    .then(|| secantus_core::memlimit::limit_made(crate::explain::stream::LARGE));
                if self.group_rows {
                    let mut matches: Vec<Bson> = self
                        .stages
                        .iter()
                        .take_while(|s| stage_name(s) == "$match")
                        .cloned()
                        .collect();
                    let rows = match matches.is_empty() {
                        true => all.len(),
                        false => self
                            .run_stages(storage, all.clone(), &mut matches, 0)?
                            .len(),
                    };
                    self.block_tick(rows + 1)?;
                }
                self.joins_found.clear();
                self.joins_read.take();
                let before = (self.ran.borrow().clone(), crate::foreign_reads::so_far());
                let blocking = self.blocking.filter(|_| self.ticking());
                let ran = match blocking {
                    Some(at) => self.drain_blocking(storage, all, at),
                    None => {
                        crate::union_reads::batched(None);
                        let ran = self.run_stages(storage, all, &mut self.stages.clone(), 0);
                        self.unions_later = crate::union_reads::later();
                        ran.and_then(|ran| {
                            self.out_calls
                                .extend(std::iter::repeat_n(Pull::default(), ran.len()));
                            crate::util::check_results(&ran, &self.ns)?;
                            self.out.extend(crate::util::encode_docs(ran)?);
                            Ok(())
                        })
                    }
                };
                let hit = limit.as_ref().is_some_and(|limit| limit.hit());
                drop(limit);
                match (ran, kept) {
                    (Err(_), Some((read, counts))) if hit => {
                        (self.read, self.counts) = (read, counts);
                        self.ran.replace(before.0);
                        crate::foreign_reads::back_to(before.1);
                        self.pull();
                        (self.large_read.0, self.large_read.1) = (keys, examined);
                        return self.next_large(storage, want, max_bytes);
                    }
                    (ran, _) => ran?,
                }
                if blocking.is_some() && self.closing == crate::union_reads::Closing::AtOnce {
                    let (k, d) = self.close_unions();
                    keys += k;
                    examined += d;
                }
                continue;
            }
            // As many read documents as the batch still wants (one at a
            // time behind an `$unwind`), so a document the batch does not
            // reach is not run yet.
            let take = match (want, self.multiplies) {
                (0, _) => self.read.len(),
                (_, true) => 1,
                _ => (want - out.len()).clamp(1, self.read.len()),
            };
            let take = take.min(self.joins.unwrap_or(take));
            let chunk: Vec<Vec<u8>> = self.read.drain(..take).collect();
            self.chunk_extra = self
                .read_extra
                .drain(..take.min(self.read_extra.len()))
                .collect();
            let kept = self.expands().then(|| (chunk.clone(), self.counts.clone()));
            let limit = kept
                .is_some()
                .then(|| secantus_core::memlimit::limit_made(crate::explain::stream::LARGE));
            let docs = crate::util::decode_docs(chunk)?;
            self.joins_found.clear();
            self.joins_read.take();
            let before = (self.ran.borrow().clone(), crate::foreign_reads::so_far());
            let ran = if self.ticking() {
                self.run_counted(storage, docs)
            } else {
                self.run(storage, docs)
                    .map(|ran| ran.into_iter().map(|d| (d, Pull::default())).collect())
            };
            let hit = limit.as_ref().is_some_and(|limit| limit.hit());
            drop(limit);
            let ran = match (ran, kept) {
                (Err(_), Some((chunk, counts))) if hit => {
                    self.counts = counts;
                    self.ran.replace(before.0);
                    crate::foreign_reads::back_to(before.1);
                    for blob in chunk.into_iter().rev() {
                        self.read.push_front(blob);
                    }
                    self.pull();
                    if let Some(pipe) = self.large.as_mut() {
                        pipe.begun = out;
                    }
                    (self.large_read.0, self.large_read.1) = (keys, examined);
                    return self.next_large(storage, want, max_bytes);
                }
                (ran, _) => ran?,
            };
            self.out_calls
                .extend(ran.iter().map(|(_, pull)| pull.clone()));
            let ran: Vec<Document> = ran.into_iter().map(|(d, _)| d).collect();
            crate::util::check_results(&ran, &self.ns)?;
            self.out.extend(crate::util::encode_docs(ran)?);
            self.joined(take);
        }
        let (k, d) =
            crate::union_reads::take_due(&mut self.unions_later, self.returned, out.len(), want);
        keys += k;
        examined += d;
        self.returned += out.len();
        // A `$limit` closes what is ahead of it as it returns its last document.
        if self.out.is_empty() && self.limited(self.start) {
            let (k, d) = self.close_unions();
            keys += k;
            examined += d;
        }
        if self.block_rows {
            self.block_tick(out.len() + usize::from(eof))?;
        }
        if self.agg_rows {
            self.agg_tick(out.len() + usize::from(eof))?;
        }
        if eof && self.closing == crate::union_reads::Closing::AtEnd {
            let (k, d) = self.close_unions();
            keys += k;
            examined += d;
        }
        // The slot-based engine scans for a hash join though no row comes to
        // it, unless the collection is not there.
        if eof && self.sbe && !self.nothing_there && self.ran.borrow().is_empty() {
            let mut joins: Vec<Bson> = (self.stages.iter())
                .filter(|s| matches!(stage_name(s), "$lookup" | secantus_core::sbe::ENGINE_STAGE))
                .cloned()
                .collect();
            if joins.iter().any(|s| stage_name(s) == "$lookup") {
                self.run_empty(storage, &mut joins)?;
            }
        }
        if eof {
            self.tick(self.calls_at_eof() as usize)?;
            // What the stages still owe was pulled before the end too.
            let owed: Vec<Pull> = self
                .owed
                .iter_mut()
                .map(|o| Pull {
                    ticks: 0,
                    subs: std::mem::take(&mut o.subs),
                    steps: std::mem::take(&mut o.steps),
                })
                .collect();
            for pull in &owed {
                self.run_pull(storage, pull)?;
            }
            let open: Vec<usize> = self.live.iter().map(|(a, _)| *a).collect();
            for at in open {
                self.close_sub_pipeline(storage, at)?;
            }
        }
        // A sub-pipeline left open between batches has had its trial pinged
        // and its results since only as far as they were taken: not counted
        // here, so the yields are unknown.
        if self
            .live
            .iter()
            .any(|(_, inner)| !matches!(&inner.feed, Feed::Plan(s) if s.pings_open_reads()))
        {
            secantus_core::deadline::yields_unmodelled();
        }
        if self.declined {
            secantus_core::deadline::yields_unmodelled();
        }
        if self.joined.is_some() {
            let streamed = self.joined.as_ref().is_some_and(|j| j.streamed);
            let over = if streamed {
                // The plan ran dry when the cursor stage read its last buffer.
                self.source_done
            } else {
                self.out.is_empty()
                    && self.read.is_empty()
                    && self.source_done
                    && self.unions.is_empty()
            };
            // The `$group` on top of the joins finds its end only when it is
            // asked for a group past its last.
            let asked_end = want == 0 || out.len() < want;
            self.check_joined(storage, out.len(), over, asked_end)?;
        }
        self.declined |= secantus_core::deadline::is_yields_unmodelled();
        if self.counted {
            secantus_core::deadline::pipeline_counted();
            self.ticks = secantus_core::deadline::ticks_to_check();
        }
        // Through a cursor stage, mongod knows the pipeline is over only once
        // it asks for a document and gets none: a batch that fills exactly
        // leaves the cursor open (measured 8.2.11, 2026-10-25). A plan
        // executor's read is over when it reaches the end filling a batch;
        // one with a `$group` on top of its plan knows it only when it asks
        // for a group and gets none.
        let group_asked_again =
            self.joined.as_ref().is_none_or(|j| !j.grouped) || want == 0 || out.len() < want;
        let exhausted = self.out.is_empty()
            && group_asked_again
            && match self.buffer {
                Some(_) => eof,
                None => self.read.is_empty() && self.source_done && self.unions.is_empty(),
            };
        // A cursor stage that hands out its last result has asked its
        // executor for one more by the time it knows it is the last: a load
        // that came back full did not find the plan's end until then.
        if exhausted {
            if let Feed::Plan(source) = &mut self.feed {
                // That load takes the collection again like the others.
                if source.is_trial_executor()
                    && !source.end_is_found()
                    && (self.modelled || self.loads_only)
                    && self.cursor_stage
                    && !self.abandoned
                {
                    crate::lock_manager::let_statement_ticket_go();
                    crate::lock_manager::global_read()?;
                }
                source
                    .end_asked()
                    .map_err(|e| crate::util::read_error_on_namespace(e, "aggregate", &self.ns))?;
            }
        }
        Ok(StreamedBatch {
            docs: out,
            exhausted,
            keys_examined: keys,
            docs_examined: examined,
        })
    }

    fn plan_summary(&self) -> Option<String> {
        self.summary.clone()
    }

    /// `$_internalBoundedSort` is a `DocumentSourceSort`: mongod reports
    /// `hasSortStage` on every batch of a time-series read that uses it
    /// (measured 8.2.11).
    fn has_sort_stage(&self) -> bool {
        self.bounded.is_some()
    }

    fn originating_command(&self) -> Document {
        self.command.clone()
    }

    fn source_gone(&mut self, reason: &str) -> bool {
        // A plan executor's read has nothing buffered.
        if self.buffer.is_none() {
            return false;
        }
        self.gone = Some(reason.to_string());
        true
    }

    fn locks_internally(&self) -> bool {
        self.modelled && self.buffer.is_some()
    }
}

/// An `aggregate` asked for a first batch of none, which mongod runs nothing
/// of until the first `getMore` (measured 8.2.11, 2026-10-25: its `$out` is
/// unwritten, its errors and its reads are the `getMore`'s). The cursor
/// holds the command, which that `getMore` runs (`cursors::deferred_get_more`).
pub(crate) struct Deferred {
    pub(crate) command: Document,
}

impl StreamCursor for Deferred {
    fn next_batch(
        &mut self,
        _storage: &dyn Storage,
        _want: usize,
        _max_bytes: usize,
    ) -> Result<StreamedBatch, CommandError> {
        Ok(StreamedBatch {
            docs: Vec::new(),
            exhausted: true,
            keys_examined: 0,
            docs_examined: 0,
        })
    }

    fn plan_summary(&self) -> Option<String> {
        None
    }

    fn originating_command(&self) -> Document {
        self.command.clone()
    }

    fn deferred(&self) -> Option<Document> {
        Some(self.command.clone())
    }
}
