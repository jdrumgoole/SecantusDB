//! Which engine mongod runs a time-series `aggregate` in, and which `$sort`
//! its planner sees (RM-938).
//!
//! mongod puts `$_internalUnpackBucket` in front of the pipeline, rewrites
//! what it can onto the buckets, and only then chooses the engine: a
//! `$sort`, `$skip` or `$limit` the query layer takes over a plain
//! collection stays behind the unpacking here. All of it was measured on
//! mongod 8.2.11 (2026-12-01), by profile entry and `explain`:
//! - a `$match` on the meta field alone goes to the buckets; any other is
//!   the unpacking's own filter, and SBE takes an unpacking that filters and
//!   knows its fields, whatever `$limit`, `$skip`, `$unwind` or `$sort` (not
//!   on the time field) follows;
//! - an unpacking that filters nothing goes to SBE only with the `$group`
//!   right behind it;
//! - a `$sort` on the meta field alone goes to the buckets when nothing
//!   filters measurements, and one right before a `$group` of `$first` /
//!   `$last` goes into its accumulators;
//! - a `$group` rewritten to count buckets, to read each series' last
//!   point, or to a DISTINCT_SCAN is classic.

use bson::{doc, Bson, Document};

use super::deps;
use crate::agg_stream::{filter_paths, root, stage_name};
use crate::timeseries::Fields;

/// Whether the read's filter stays with the unpacking: some path of it, or
/// one that cannot be told, is not the meta field or in it.
pub(crate) fn filters_measurements(filter: &Document, meta: Option<&str>) -> bool {
    let mut paths = Vec::new();
    !filter_paths(filter, &mut paths) || paths.iter().any(|p| Some(root(p)) != meta)
}

/// Whether mongod's planner sees `sort`, over the buckets.
pub(crate) fn sorts_buckets(sort: &Document, filter: &Document, meta: Option<&str>) -> bool {
    sort.keys().all(|k| Some(root(k)) == meta) && !filters_measurements(filter, meta)
}

fn spec(stage: &Bson) -> Option<&Bson> {
    stage.as_document()?.values().next()
}

/// Whether `expr` reads no field but the meta field (or reads none).
fn reads_meta_only(expr: &Bson, meta: Option<&str>) -> bool {
    match expr {
        Bson::String(s) => match s.strip_prefix('$') {
            Some(path) => Some(root(path)) == meta,
            None => true,
        },
        Bson::Document(d) => d.values().all(|v| reads_meta_only(v, meta)),
        Bson::Array(a) => a.iter().all(|v| reads_meta_only(v, meta)),
        _ => true,
    }
}

/// The accumulators of a `$group`: each one's operator and argument.
fn accumulators(group: &Document) -> Vec<(&str, &Bson)> {
    group
        .iter()
        .filter(|(k, _)| k.as_str() != "_id")
        .filter_map(|(_, v)| v.as_document()?.iter().next())
        .map(|(op, arg)| (op.as_str(), arg))
        .collect()
}

fn counts(op: &str, arg: &Bson) -> bool {
    match (op, arg) {
        ("$count", _) | ("$sum", Bson::Int32(1) | Bson::Int64(1)) => true,
        ("$sum", Bson::Double(n)) => *n == 1.0,
        _ => false,
    }
}

/// A `$group` (or a stage mongod expands into one) it rewrites to one over
/// the buckets that counts their measurements: keyed on the meta field or a
/// constant, with a count, and beside it only a `$min` or `$max` of a field
/// each bucket keeps. A bucket's `control.min` of the time field is
/// rounded, so a `$min` of that one is not rewritten.
fn counts_buckets(stage: &Bson, fields: &Fields) -> bool {
    let meta = fields.meta.as_deref();
    match (stage_name(stage), spec(stage)) {
        ("$count", _) => true,
        ("$sortByCount", Some(by)) => reads_meta_only(by, meta),
        ("$group", Some(Bson::Document(group))) => {
            let accs = accumulators(group);
            group.get("_id").is_some_and(|id| reads_meta_only(id, meta))
                && accs.iter().any(|(op, arg)| counts(op, arg))
                && accs.iter().all(|(op, arg)| {
                    let path = arg
                        .as_str()
                        .and_then(|s| s.strip_prefix('$'))
                        .filter(|p| !p.starts_with('$'));
                    counts(op, arg)
                        || match *op {
                            "$max" => path.is_some(),
                            "$min" => path.is_some_and(|p| root(p) != fields.time),
                            _ => false,
                        }
                })
        }
        _ => false,
    }
}

/// The path a `$group` is keyed on: `"$m"`, or the one field of `{x: "$m"}`.
fn key_path(group: &Document) -> Option<&str> {
    let key = match group.get("_id")? {
        Bson::Document(d) if d.len() == 1 => d.values().next()?,
        other => other,
    };
    key.as_str()?
        .strip_prefix('$')
        .filter(|p| !p.starts_with('$'))
}

/// A `$group` with no accumulator on the meta field itself, which mongod
/// answers from a DISTINCT_SCAN of an index `meta_indexed` says there is.
fn scans_distinct(stage: &Bson, fields: &Fields, meta_indexed: bool) -> bool {
    let Some(Bson::Document(group)) = spec(stage).filter(|_| stage_name(stage) == "$group") else {
        return false;
    };
    meta_indexed
        && group.len() == 1
        && fields.meta.is_some()
        && key_path(group) == fields.meta.as_deref()
}

/// Whether `group` takes the `$sort` right before it into its accumulators:
/// it has a `$first` or a `$last`, and every other accumulator reads its
/// input in any order (`$push`, `$mergeObjects` and `$firstN` do not).
fn takes_sort(group: &Document) -> bool {
    let accs = accumulators(group);
    accs.iter().any(|(op, _)| matches!(*op, "$first" | "$last"))
        && accs.iter().all(|(op, _)| {
            matches!(
                *op,
                "$first"
                    | "$last"
                    | "$sum"
                    | "$count"
                    | "$avg"
                    | "$min"
                    | "$max"
                    | "$addToSet"
                    | "$stdDevPop"
                    | "$stdDevSamp"
                    | "$top"
                    | "$bottom"
            )
        })
}

/// Whether `group` behind `sort` asks for each series' last measurement,
/// which mongod reads from the last bucket of each: every accumulator is
/// `$last` by ascending time or `$first` by descending, and the sort is the
/// time field's, behind the key's own path or alone.
fn last_point(sort: &Document, group: &Document, fields: &Fields) -> bool {
    let Some(key) = key_path(group).filter(|k| Some(root(k)) == fields.meta.as_deref()) else {
        return false;
    };
    let sorted: Vec<(&String, &Bson)> = sort.iter().collect();
    let direction = match sorted.as_slice() {
        [(t, dir)] if **t == fields.time => dir,
        [(k, _), (t, dir)] if k.as_str() == key && **t == fields.time => dir,
        _ => return false,
    };
    let last = match crate::util::as_i64(direction) {
        Some(1) => "$last",
        Some(-1) => "$first",
        _ => return false,
    };
    accumulators(group).iter().all(|(op, _)| *op == last)
}

/// Whether mongod runs `hoisted`, a pipeline over a time-series collection
/// of `fields` as its optimizer leaves the front, in its slot-based engine.
/// `meta_indexed`: an index over the buckets starts with the meta field.
pub(crate) fn runs_in_sbe(hoisted: &[Bson], fields: &Fields, meta_indexed: bool) -> bool {
    let meta = fields.meta.as_deref();
    // The leading `$match`es, those behind a leading `$sort` or inclusion
    // `$project` among them: mongod moves them ahead.
    let mut stages: Vec<&Bson> = Vec::new();
    let mut matches: Vec<Bson> = Vec::new();
    for (i, stage) in hoisted.iter().enumerate() {
        match (stage_name(stage), spec(stage)) {
            ("$match", _) => matches.push(stage.clone()),
            ("$sort", _) if stages.is_empty() => stages.push(stage),
            ("$project", Some(Bson::Document(p)))
                if stages.is_empty() && !secantus_core::sbe::is_exclusion(p) =>
            {
                stages.push(stage);
            }
            _ => {
                stages.extend(&hoisted[i..]);
                break;
            }
        }
    }
    let filters = matches
        .iter()
        .any(|m| !matches!(spec(m), Some(Bson::Document(f)) if !filters_measurements(f, meta)));
    // What SBE compiles of the front, with `next` behind it.
    let compiles = |next: &[Bson]| {
        let mut front = matches.clone();
        front.extend_from_slice(next);
        secantus_core::sbe::pushdown(&front, &|_| true).is_some()
    };
    let any_group = || Bson::Document(doc! { "$group": { "_id": Bson::Null } });
    let mut rest = stages.as_slice();
    if let [first, behind @ ..] = rest {
        if let ("$sort", Some(Bson::Document(sort))) = (stage_name(first), spec(first)) {
            let group = behind
                .first()
                .filter(|s| stage_name(s) == "$group")
                .and_then(|s| spec(s))
                .and_then(Bson::as_document);
            if !filters && sort.keys().all(|k| Some(root(k)) == meta) {
                rest = behind;
            } else if let Some(group) = group.filter(|g| takes_sort(g)) {
                if !filters && last_point(sort, group, fields) {
                    return false;
                }
                // The group reads the sort's fields, and is not rewritten.
                let read: Vec<Document> = rest
                    .iter()
                    .filter_map(|s| s.as_document().cloned())
                    .collect();
                return deps::takes_exclusion(&read) == Some(false)
                    && compiles(&[(*behind[0]).clone()]);
            } else if !filters || sort.keys().any(|k| root(k) == fields.time) {
                return false;
            }
        }
    }
    let read: Vec<Document> = rest
        .iter()
        .filter_map(|s| s.as_document().cloned())
        .collect();
    if deps::takes_exclusion(&read) != Some(false) {
        return false;
    }
    if !filters {
        // The unpacking takes an inclusion in, and nothing else. A count
        // behind one is not rewritten; a DISTINCT_SCAN still is.
        let mut included = false;
        if let [first, behind @ ..] = rest {
            if let ("$project", Some(Bson::Document(p))) = (stage_name(first), spec(first)) {
                if !p.values().all(is_flag) || secantus_core::sbe::is_exclusion(p) {
                    return false;
                }
                rest = behind;
                included = true;
            }
        }
        let Some(next) = rest.first() else {
            return false;
        };
        return matches!(
            stage_name(next),
            "$group" | "$count" | "$sortByCount" | "$bucket"
        ) && (included || !counts_buckets(next, fields))
            && !scans_distinct(next, fields, meta_indexed)
            && compiles(&[(*next).clone()]);
    }
    // Behind a `$sort` on the meta field, which the buckets' index gives, a
    // stage SBE does not push (`$set`, `$unset`, `$addFields`...) right
    // after the sort leaves the whole read to the classic engine (measured
    // 8.2.11, 2026-12-16: `[$sort {m}, $match {v}, $set, $limit 7, $project
    // {v: 1}]` reads 32 buckets classic, where `[$sort, $match, $project,
    // $set, $limit 7]` and `[$sort, $match, $limit 7, $project, $set]` are
    // SBE's). One behind the `$limit` is no such stage: the fields the
    // stages after it read are known (checked above) or they are not, and
    // `[$sort, $match, $limit 7, $set, $group]` is SBE's (RM-10043).
    if let [first, behind @ ..] = rest {
        let next = behind.first().copied();
        if stage_name(first) == "$sort"
            && next.is_some_and(|s| {
                matches!(
                    stage_name(s),
                    "$set" | "$addFields" | "$unset" | "$replaceRoot" | "$replaceWith"
                )
            })
        {
            return false;
        }
    }
    match rest.first().map(|s| (stage_name(s), *s)) {
        Some(("$project", stage)) => compiles(&[stage.clone(), any_group()]),
        Some((
            "$group" | "$count" | "$sortByCount" | "$bucket" | "$limit" | "$skip" | "$sort"
            | "$unwind",
            _,
        )) => compiles(&[any_group()]),
        _ => false,
    }
}

/// A field a projection keeps or drops, and does not compute.
fn is_flag(v: &Bson) -> bool {
    matches!(
        v,
        Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_)
    )
}
