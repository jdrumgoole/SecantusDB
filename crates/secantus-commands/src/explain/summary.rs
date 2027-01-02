//! The `planSummary` of a `Slow query` log line (RM-023).
//!
//! mongod's line names the leaf stages of the plan it ran, an index scan
//! with its key pattern (`Explain::getPlanSummary`): `COLLSCAN`,
//! `IXSCAN { x: 1 }`, `IXSCAN { x: 1 }, IXSCAN { y: 1 }` for an `$or`,
//! `EXPRESS_IXSCAN { _id: 1 }`, `COUNT_SCAN { y: 1 }`, `DISTINCT_SCAN { y: 1 }`
//! and `EOF` (measured 8.2.11, 2026-10-16). The plan is the one `explain`
//! derives, but made from the index catalog alone: no document is read, so
//! logging a slow query never reads the collection again. Where several
//! indexes could serve the query, the planner's fixed preference stands in
//! for mongod's trial of them.

use bson::{doc, Bson, Document};

use super::shape::{self, Shape};
use super::{bounds, catalog, parsed, plan, resolve_hint, Kind, Node, Query};
use crate::ts_buckets::Layout;
use crate::CommandContext;

/// The shape of a `find`, `count`, `distinct` or `aggregate`; `None` for
/// any other command.
fn shape_of(request: &Document) -> Option<Shape> {
    let name = request.keys().next()?.as_str();
    let coll = request.get_str(name).ok()?;
    match name {
        "find" => shape::find(coll, request).ok(),
        "count" => shape::count(coll, request).ok(),
        "distinct" => shape::distinct(coll, request).ok(),
        "aggregate" => {
            let mut s = shape::find(coll, &doc! { "find": coll }).ok()?;
            let stages: Vec<Document> = request
                .get_array("pipeline")
                .ok()?
                .iter()
                .map_while(|s| s.as_document().cloned())
                .collect();
            // The query takes in the `$sort` a window or a `$densify` is
            // parsed into, and is keyed with it (measured 8.2.11, 2027-01-02).
            let whole: Vec<Bson> = stages.into_iter().map(Bson::Document).collect();
            let stages: Vec<Document> = shape::desugared(&whole)
                .into_iter()
                .filter_map(|s| match s {
                    Bson::Document(d) => Some(d),
                    _ => None,
                })
                .collect();
            // A pipeline that starts with its own source reads no collection.
            if stages.first().is_some_and(shape::own_source) {
                return None;
            }
            shape::absorb(&mut s, &stages);
            // The aggregate's own hint plans its leading read.
            if s.hint.is_none() {
                s.hint = crate::argtypes::given_hint(request).cloned();
            }
            Some(s)
        }
        _ => None,
    }
}

/// Whether `request` is an `aggregate` whose pipeline is its own source
/// (`$documents`, ...): it reads no collection, and examines nothing.
pub(crate) fn reads_no_collection(request: &Document) -> bool {
    request.keys().next().map(String::as_str) == Some("aggregate")
        && request
            .get_array("pipeline")
            .ok()
            .and_then(|p| p.first())
            .and_then(Bson::as_document)
            .is_some_and(shape::own_source)
}

/// The leaf stages of `plan`, depth first, as a `planSummary` names them.
pub(crate) fn leaves_of(plan: &Node, out: &mut Vec<String>) {
    leaves(&plan.to_doc(None), None, out);
}

/// The leaf stages of an explain plan document, depth first. `buckets`: the
/// layout of the time-series collection read, whose indexes are named as
/// its buckets keep them.
fn leaves(stage: &Document, buckets: Option<&Layout>, out: &mut Vec<String>) {
    let mut inner = false;
    if let Ok(input) = stage.get_document("inputStage") {
        leaves(input, buckets, out);
        inner = true;
    }
    if let Ok(inputs) = stage.get_array("inputStages") {
        for input in inputs.iter().filter_map(Bson::as_document) {
            leaves(input, buckets, out);
        }
        inner = true;
    }
    if inner {
        return;
    }
    let Ok(name) = stage.get_str("stage") else {
        return;
    };
    // An express stage gives its key pattern already printed.
    out.push(match stage.get("keyPattern") {
        // mongod reads a time-series collection's index on its buckets,
        // and names it as they keep it: the meta field is `meta`, a
        // measurement field its pair of bounds (measured 8.2.11,
        // 2026-11-13: `IXSCAN { meta.a: 1, control.max.t: -1,
        // control.min.t: -1 }` for an index on `{m.a: 1, t: -1}`).
        Some(Bson::Document(key)) => match buckets {
            Some(layout) => format!(
                "{name} {}",
                bounds::render_key_pattern(&crate::ts_buckets::bucket_key(key, layout))
            ),
            None => format!("{name} {}", bounds::render_key_pattern(key)),
        },
        Some(Bson::String(key)) => format!("{name} {key}"),
        _ => name.to_string(),
    });
}

/// The `planSummary` of the winning plan a reply's `queryPlanner` shows.
pub(crate) fn summary_of_reply(planner: &Document) -> Option<String> {
    let winning = planner.get_document("winningPlan").ok()?;
    let plan = winning.get_document("queryPlan").unwrap_or(winning);
    let mut out = Vec::new();
    leaves(plan, None, &mut out);
    (!out.is_empty()).then(|| out.join(", "))
}

/// The `planSummary` of `plan`, the plan a read of `coll` on `db` ran:
/// its leaves, named as [`leaves`] names them. A read that chose its plan
/// by trial names the plan that won, which the catalog alone cannot say
/// (RM-576: mongod 8.2.11 names each `$or` branch's winning index).
pub(crate) fn summary_of_plan(
    plan: &Node,
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
) -> Option<String> {
    let buckets = storage
        .get_collection_options(db, coll)
        .ok()
        .and_then(|options| Layout::of(&options));
    let mut out = Vec::new();
    leaves(&plan.to_doc(None), buckets.as_ref(), &mut out);
    (!out.is_empty()).then(|| out.join(", "))
}

/// The `planSummary` for `request`, or `None` for a command with no plan.
pub(crate) fn plan_summary(request: &Document, ctx: &CommandContext) -> Option<String> {
    match ctx.storage().ok() {
        Some(storage) => plan_info_with(storage, &ctx.db_name, request, false).summary,
        None => None,
    }
}

/// What a `Slow query` line and profile entry say of a command's plan
/// (RM-023): its `planSummary`; the plan cache key's hashes
/// (`planCacheShapeHash` / `queryHash`, `planCacheKey`), where mongod keys
/// the query; and the engine that runs it (`queryFramework`).
#[derive(Default)]
pub(crate) struct PlanInfo {
    pub summary: Option<String>,
    pub hashes: Option<(String, String)>,
    pub framework: Option<&'static str>,
}

/// [`PlanInfo`] for `request`: a `find`, `count`, `distinct` or `aggregate`
/// over a collection. Nothing for any other command.
///
/// mongod 8.2.11 prints the cache key's hashes for every such read it
/// plans through its plan cache, a `count` it answers from the collection's
/// record count included, and not for an `_id` point read (`EXPRESS`), a
/// `distinct` from a DISTINCT_SCAN, or a collection that does not exist
/// (measured 2026-10-27). `queryFramework` is `sbe` for an `aggregate`
/// whose `$group` or `$lookup` its engine takes, and for a `find` a query
/// setting puts in SBE (RM-418), `classic` for the other `find`s,
/// `distinct`s and `aggregate`s; a `count` prints none.
pub(crate) fn plan_info(request: &Document, ctx: &CommandContext) -> PlanInfo {
    // Reported after the read ran: under its query settings again.
    let _settings = crate::query_settings::reenter(request, ctx);
    match ctx.storage().ok() {
        Some(storage) => plan_info_in(storage, &ctx.db_name, request),
        None => PlanInfo::default(),
    }
}

/// [`plan_info`] for `request` on `db` of `storage`.
pub(crate) fn plan_info_in(
    storage: &dyn crate::storage::Storage,
    db: &str,
    request: &Document,
) -> PlanInfo {
    plan_info_with(storage, db, request, true)
}

/// [`plan_info_in`] without the cache key's hashes: what a `currentOp` row
/// names of a running read's plan (RM-216).
pub(crate) fn plan_info_unhashed(
    storage: &dyn crate::storage::Storage,
    db: &str,
    request: &Document,
) -> PlanInfo {
    plan_info_with(storage, db, request, false)
}

/// [`plan_info_in`], with the cache key's hashes when `hashes`.
fn plan_info_with(
    storage: &dyn crate::storage::Storage,
    db: &str,
    request: &Document,
    hashes: bool,
) -> PlanInfo {
    let on_buckets = crate::raw_data::routed(storage, db, request);
    let request = on_buckets.as_ref().unwrap_or(request);
    let name = request.keys().next().map(String::as_str).unwrap_or("");
    let mut out = PlanInfo::default();
    // A read of a view is the view's pipeline over its collection, with the
    // read's query -- or an `aggregate`'s own pipeline -- after it: planned
    // as that `aggregate`. mongod 8.2.11 names the plan over the collection
    // beneath (`COUNT_SCAN { x: 1 }` for a `count_documents` of a view
    // bounding `x`, `IXSCAN { x: 1 }` for a `$group`) and prints that
    // aggregate's cache hashes (RM-494, measured 2026-11-13).
    if let Some(Bson::String(coll)) = request.get(name) {
        if matches!(name, "find" | "count" | "distinct" | "aggregate")
            && crate::views::is_view(storage, db, coll)
        {
            let tail: Vec<Bson> = if name == "aggregate" {
                request.get_array("pipeline").cloned().unwrap_or_default()
            } else {
                let mut tail = Vec::new();
                let filter = match name {
                    "find" => request.get_document("filter").ok(),
                    _ => request.get_document("query").ok(),
                };
                if let Some(f) = filter.filter(|f| !f.is_empty()) {
                    tail.push(Bson::Document(doc! { "$match": f.clone() }));
                }
                if let Ok(sort) = request.get_document("sort") {
                    tail.push(Bson::Document(doc! { "$sort": sort.clone() }));
                }
                tail
            };
            let Ok((base, pipeline)) = crate::aggregate::resolve_view(storage, db, coll, tail)
            else {
                return out;
            };
            let resolved = doc! { "aggregate": base, "pipeline": pipeline, "cursor": {} };
            let mut info = plan_info_with(storage, db, &resolved, hashes);
            if name == "count" {
                info.framework = None;
            }
            return info;
        }
    }
    let Some(s) = shape_of(request) else {
        // A pipeline with a source of its own still runs in an engine.
        if name == "aggregate" {
            out.framework = Some("classic");
        }
        return out;
    };
    let stages: Vec<Document> = match name {
        "aggregate" => request
            .get_array("pipeline")
            .map(|p| p.iter().filter_map(|s| s.as_document().cloned()).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    out.framework = match name {
        "find" => {
            let collation = crate::util::effective_collation(storage, db, &s.coll, request)
                .ok()
                .flatten();
            let sbe = super::find_runs_in_sbe(
                storage,
                db,
                &s.coll,
                &s.filter,
                s.projection.as_ref(),
                s.skip,
                s.hint.as_ref(),
                collation.as_ref(),
            );
            Some(if sbe { "sbe" } else { "classic" })
        }
        "distinct" => Some("classic"),
        "aggregate" => {
            let pipeline: Vec<Bson> = stages.iter().cloned().map(Bson::Document).collect();
            let hoisted = super::hoist::hoist_matches(&pipeline);
            // A `$sort` on the meta field that opens a time-series pipeline
            // goes into the cursor over the buckets and absorbs no `$limit`
            // behind a `$set` (`[$sort {m}, $match {v}, $set, $limit 7,
            // $group]` is classic and `[..., $limit 7, $set, $group]` is
            // SBE's; measured 8.2.11, 2026-12-16): the engine is told from
            // the stages as the sort leaves them, as the read of the buckets
            // tells it (RM-1130).
            let hoisted = storage
                .get_collection_options(db, &s.coll)
                .ok()
                .and_then(|o| crate::timeseries::Fields::of(&o))
                .and_then(|f| {
                    let meta = f.meta?;
                    let sort = pipeline
                        .first()?
                        .as_document()?
                        .get_document("$sort")
                        .ok()?;
                    sort.keys()
                        .all(|k| crate::agg_stream::root(k) == meta)
                        .then(|| {
                            let mut stages = vec![pipeline[0].clone()];
                            stages.extend(super::hoist::hoist_matches(&pipeline[1..]));
                            stages
                        })
                })
                .unwrap_or(hoisted);
            let collation = crate::util::effective_collation(storage, db, &s.coll, request)
                .ok()
                .flatten();
            let pushed = super::sbe_pushdown(
                storage,
                db,
                &s.coll,
                &hoisted,
                request.get("hint"),
                collation.as_ref(),
            );
            let sbe = super::time_series_in_sbe(storage, db, &s.coll, &hoisted, pushed.is_some());
            Some(if sbe { "sbe" } else { "classic" })
        }
        _ => None,
    };
    if !crate::stats_admin::has_stats(storage, db, &s.coll) {
        out.summary = Some("EOF".to_string());
        return out;
    }
    let buckets = storage
        .get_collection_options(db, &s.coll)
        .ok()
        .and_then(|options| Layout::of(&options));
    // A time-series collection's planner sees only a sort of its buckets:
    // any other runs on what was unpacked, whatever index its fields have
    // (RM-938). The cache key's hashes are still the whole shape's.
    let mut read = s.clone();
    let mut pushed_sort = false;
    if let (Some(layout), Some(sort)) = (&buckets, &s.sort) {
        if !super::ts_engine::sorts_buckets(sort, &s.filter, layout.meta.as_deref()) {
            // A `$sort` on the meta field that opens an `aggregate` is
            // pushed below the unpacking before a `$match` on measurements
            // behind it can move ahead, so the planner sees it over the
            // buckets with the conjuncts on the meta field alone
            // (`[$sort {m}, $match {v}]` is `IXSCAN { meta: 1, ... }`;
            // measured 8.2.11, 2026-12-16).
            let meta = layout.meta.as_deref();
            // The leading `$sort`, not the query's last one: a `$sort` on a
            // measurement behind it replaces the query's sort, and the
            // pushed one is still what the planner reads (`[$sort {m},
            // $match {v}, $sort {v}, ...]` is `IXSCAN { meta: 1, ... }`;
            // measured 8.2.11, 2026-12-16, RM-10044).
            let leading = (name == "aggregate")
                .then(|| stages.first().and_then(|st| st.get_document("$sort").ok()))
                .flatten()
                .filter(|lead| {
                    lead.keys()
                        .all(|k| Some(crate::agg_stream::root(k)) == meta)
                });
            if let Some(lead) = leading {
                read.sort = Some(lead.clone());
                pushed_sort = true;
                let mut kept = Document::new();
                for (k, v) in &s.filter {
                    let one = doc! { k.clone(): v.clone() };
                    if !super::ts_engine::filters_measurements(&one, meta) {
                        kept.insert(k.clone(), v.clone());
                    }
                }
                read.filter = kept;
            } else {
                read.sort = None;
            }
        }
    }
    if read.plan_tailable(storage, db).is_err() {
        return out;
    }
    // A filter on measurements is planned over the buckets, as the read
    // itself plans it (`explain::bucket_access`): mongod's planner sees the
    // bucket-level filter, not the measurement one (RM-985).
    // (Not behind a sort pushed below the unpacking, whose plan is the
    // default index's: the measurement filter bounds nothing there.)
    let over_buckets = buckets
        .as_ref()
        .filter(|_| !pushed_sort)
        .and_then(|layout| bucket_leaves(storage, db, &s, layout));
    let Some(mut node) = planned(storage, db, &read) else {
        return out;
    };
    let collation = crate::util::effective_collation(storage, db, &s.coll, &s.options)
        .ok()
        .flatten();
    // A group that reads no field counts the keys of a plan of one index
    // scan: mongod names the COUNT_SCAN it runs (RM-494). Not over a
    // time-series collection's buckets, whose measurements are unpacked to
    // be counted (RM-496: `IXSCAN { meta.a: 1, control.max.t: -1, ... }`).
    if name == "aggregate"
        && buckets.is_none()
        && super::shape_counts_keys(storage, db, &s, collation.as_ref(), &stages)
    {
        if let Some(scan) = super::count_scan_of(&node) {
            node = scan;
        }
    }
    let mut leaves_of = Vec::new();
    match over_buckets {
        Some(found) => leaves_of = found,
        None => leaves(&node.to_doc(None), buckets.as_ref(), &mut leaves_of),
    }
    // mongod clusters a time-series collection's buckets by `_id`, whose
    // timestamp is each bucket's start, so a Date bound on the time field
    // bounds the `_id`s a scan reads: it names a CLUSTERED_IXSCAN where
    // this plan scans the whole collection (RM-600).
    if let Some(layout) = &buckets {
        if leaves_of == ["COLLSCAN"] && bounds_time(&s.filter, &layout.time) {
            leaves_of = vec!["CLUSTERED_IXSCAN".to_string()];
        }
    }
    out.summary = (!leaves_of.is_empty()).then(|| leaves_of.join(", "));
    let scan = match &node {
        Node::Projection { input, .. } => input.as_ref(),
        other => other,
    };
    let distinct_scan =
        matches!(scan, Node::DistinctScan(..)) && matches!(s.kind, Kind::Distinct(_));
    if distinct_scan {
        out.framework = None;
    }
    let unkeyed =
        distinct_scan || matches!(node, Node::Express { .. } | Node::IdHack(_) | Node::Eof(_));
    if hashes && !unkeyed {
        let keyed = s.keyed(false);
        out.hashes = super::cache_hashes(storage, db, &keyed, collation.as_ref(), &stages);
    }
    out
}
/// The leaves of mongod's plan over the buckets of time-series collection
/// `s.coll` for a read whose filter names a measurement field: the plan
/// [`super::bucket_access`] gives for the bucket-level filter over the
/// indexes the buckets keep, as the read takes it (RM-985; measured 8.2.11,
/// 2026-12-01: `COLLSCAN` for `{v: {$gt: 3}}` beside `v_1`). `None` where
/// that planner is not sure, or for a hinted read or one on the meta field
/// alone, which the measurement-level plan already names.
fn bucket_leaves(
    storage: &dyn crate::storage::Storage,
    db: &str,
    s: &Shape,
    layout: &Layout,
) -> Option<Vec<String>> {
    if s.hint.is_some()
        || !matches!(s.kind, Kind::Find)
        || !super::ts_engine::filters_measurements(&s.filter, layout.meta.as_deref())
    {
        return None;
    }
    let ns = crate::ts_store::buckets_ns(&s.coll);
    let on_buckets = storage.list_indexes(db, &ns).ok()?;
    let bucket_key = |name: &str| {
        on_buckets
            .iter()
            .find(|spec| spec.get_str("name") == Ok(name))
            .and_then(|spec| spec.get_document("key").ok())
    };
    let fields = storage
        .get_collection_options(db, &s.coll)
        .ok()
        .and_then(|options| crate::timeseries::Fields::of(&options));
    let mut readable: Vec<String> = storage
        .list_indexes(db, &s.coll)
        .ok()?
        .iter()
        .filter(|spec| crate::ts_store::built_on_buckets(spec))
        .filter_map(|spec| spec.get_str("name").ok().map(String::from))
        .filter(|name| bucket_key(name).is_some())
        .collect();
    if let Some((name, _)) = fields.and_then(|f| f.default_index()) {
        if bucket_key(&name).is_some() && !readable.contains(&name) {
            readable.push(name);
        }
    }
    let collation = crate::util::effective_collation(storage, db, &s.coll, &s.options)
        .ok()
        .flatten();
    let scan = crate::ts_buckets::BucketScan::of(storage, db, &s.coll, &ns, &s.filter)
        .ok()
        .flatten()?;
    let planned = super::bucket_access(
        storage,
        db,
        &ns,
        scan.bucket_filter(),
        &readable,
        None,
        collation.as_ref(),
    )
    .ok()?;
    let ixscan = |name: &str| {
        bucket_key(name).map(|key| format!("IXSCAN {}", bounds::render_key_pattern(key)))
    };
    match planned.access {
        super::BucketAccess::Scan => Some(vec!["COLLSCAN".to_string()]),
        super::BucketAccess::Index(name, _) => Some(vec![ixscan(&name)?]),
        super::BucketAccess::Union(children) => children.iter().map(|c| ixscan(&c.index)).collect(),
        super::BucketAccess::Unsure => None,
    }
}

/// Whether `filter` bounds the time field `time` by a Date, in a conjunct
/// mongod turns into bounds on a time-series collection's clustered `_id`
/// (measured 8.2.11, 2026-11-17): `$eq` (or an implicit one), `$gt`,
/// `$gte`, `$lt`, `$lte`, an `$in` of one Date, under `$and` or in an
/// `$expr` comparison of `$<time>` and a Date. A bound by any other type,
/// `$ne`, `$not`, `$nor` or one arm of an `$or` bounds nothing.
fn bounds_time(filter: &Document, time: &str) -> bool {
    let date = |v: &Bson| matches!(v, Bson::DateTime(_));
    filter
        .iter()
        .any(|(key, value)| match (key.as_str(), value) {
            ("$and", Bson::Array(arms)) => arms
                .iter()
                .filter_map(Bson::as_document)
                .any(|arm| bounds_time(arm, time)),
            ("$expr", Bson::Document(expr)) => expr.iter().any(|(op, args)| {
                matches!(op.as_str(), "$eq" | "$gt" | "$gte" | "$lt" | "$lte")
                    && matches!(args, Bson::Array(a) if a.len() == 2
                    && a[0].as_str() == Some(&format!("${time}"))
                    && date(&a[1]))
            }),
            (field, Bson::Document(ops))
                if field == time && ops.keys().all(|k| k.starts_with('$')) =>
            {
                ops.iter().any(|(op, v)| match op.as_str() {
                    "$eq" | "$gt" | "$gte" | "$lt" | "$lte" => date(v),
                    "$in" => matches!(v, Bson::Array(a) if a.len() == 1 && date(&a[0])),
                    _ => false,
                })
            }
            (field, v) if field == time => date(v),
            _ => false,
        })
}

/// The plan [`plan_info`] names for the read shaped `s` on `db`, planned
/// apart from the plan cache. `None`: no such plan.
fn planned(storage: &dyn crate::storage::Storage, db: &str, s: &Shape) -> Option<Node> {
    let Ok(collation) = crate::util::effective_collation(storage, db, &s.coll, &s.options) else {
        return None;
    };
    let Ok(full) = catalog(storage, db, &s.coll, None) else {
        return None;
    };
    let (catalog, _) = crate::index_filters::apply(
        storage,
        db,
        &s.coll,
        &s.filter,
        s.sort.as_ref(),
        s.projection.as_ref(),
        collation.as_ref(),
        full,
    );
    let Ok(hint) = resolve_hint(s.hint.as_ref(), &catalog) else {
        return None;
    };
    let canonical = parsed::parsed_query_under(&s.filter, collation.as_ref());
    let implies = super::plan::answered_once(|partial: &Document| {
        storage.query_implies_partial(&s.filter, partial)
    });
    let q = Query {
        canonical: &canonical,
        sort: s.sort.as_ref(),
        projection: s.projection.as_ref(),
        skip: s.skip,
        limit: s.limit,
        spent: s.spent,
        hint,
        collation: collation.as_ref(),
        min_max: s.min_max.is_some(),
        clustered_ends: None,
        return_key: s.return_key,
        show_record_id: s.show_record_id,
        batch_size: s.batch_size.is_some(),
        keys_only: false,
        no_fields: false,
        projected: s.kind == super::Kind::Find
            && s.projection.as_ref().is_some_and(|p| !p.is_empty()),
        wanted: None,
        sbe: false,
        implies: &implies,
        oplog: plan::OplogRead::of(db, &s.coll, s.tailable),
        trial: None,
    };
    Some(match &s.kind {
        Kind::Find => plan::plan(&q, &catalog),
        Kind::Count => plan::count(&q, &catalog),
        Kind::Distinct(key) => plan::distinct(&q, &catalog, key, !s.filter.is_empty()),
        _ => return None,
    })
}

/// What a plan examined, `(keys, docs)`, as it returned each document,
/// and in all.
pub(crate) type Examined = (Vec<(i64, i64)>, (i64, i64));

/// What a `find` of `request` examined, for a read that did not count it
/// as it read (a clustered collection's, which no stream reads): its plan
/// run over the collection's documents, as `explain`'s `executionStats`
/// runs it, with where each returned document left the count, for a read
/// whose cursor stays open (RM-586, RM-708). `None`: not a `find` of a
/// collection there is.
pub(crate) fn find_examined_marks(
    storage: &dyn crate::storage::Storage,
    db: &str,
    request: &Document,
) -> Option<Examined> {
    let mut s = shape_of(request)?;
    if !matches!(s.kind, Kind::Find) || !storage.collection_exists(db, &s.coll).unwrap_or(false) {
        return None;
    }
    // A tailable read of a capped collection is its scan (RM-1009).
    s.plan_tailable(storage, db).ok()?;
    let node = planned(storage, db, &s)?;
    let collation = crate::util::effective_collation(storage, db, &s.coll, &s.options).ok()?;
    let raw = storage
        .find_collated(
            db,
            &s.coll,
            &Document::new(),
            None,
            None,
            None,
            &secantus_core::vars::Vars::new(),
        )
        .ok()?;
    let docs = crate::util::decode_docs(raw).ok()?;
    let env = super::exec::Env {
        failed: None,
        vars: None,
        docs: &docs,
        collation: collation.as_ref(),
        skip: s.skip,
        limit: s.limit,
        multi: true,
        upsert: false,
        returns: false,
        upsert_returns: false,
        known: None,
        query: Some(&s.filter),
        clustered: false,
    };
    let (marks, stats) = super::exec::run_marks(&node, &env);
    Some((marks, stats.totals()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(plan: Document) -> String {
        let mut out = Vec::new();
        leaves(&plan, None, &mut out);
        out.join(", ")
    }

    /// The shapes mongod 8.2.11 printed for the same plans.
    #[test]
    fn leaves_are_named_with_their_key_patterns() {
        assert_eq!(summary(doc! {"stage": "COLLSCAN"}), "COLLSCAN");
        assert_eq!(
            summary(
                doc! {"stage": "FETCH", "inputStage": {"stage": "IXSCAN", "keyPattern": {"x": 1}}}
            ),
            "IXSCAN { x: 1 }"
        );
        assert_eq!(
            summary(
                doc! {"stage": "SUBPLAN", "inputStage": {"stage": "FETCH", "inputStage": {
                "stage": "OR", "inputStages": [
                    {"stage": "IXSCAN", "keyPattern": {"x": 1}},
                    {"stage": "IXSCAN", "keyPattern": {"y": 1}},
                ]}}}
            ),
            "IXSCAN { x: 1 }, IXSCAN { y: 1 }"
        );
        assert_eq!(
            summary(doc! {"stage": "EXPRESS_IXSCAN", "keyPattern": "{ _id: 1 }"}),
            "EXPRESS_IXSCAN { _id: 1 }"
        );
        assert_eq!(summary(doc! {"stage": "EOF"}), "EOF");
    }

    /// The bounds on a time field mongod 8.2.11 read as a CLUSTERED_IXSCAN
    /// of the buckets (RM-600), and the ones it read as a COLLSCAN.
    #[test]
    fn a_date_bound_on_the_time_field_bounds_the_clustered_buckets() {
        let d = Bson::DateTime(bson::DateTime::from_millis(1_704_412_800_000));
        for f in [
            doc! {"t": {"$gt": d.clone()}},
            doc! {"t": {"$lte": d.clone()}},
            doc! {"t": d.clone()},
            doc! {"t": {"$in": [d.clone()]}},
            doc! {"t": {"$gt": d.clone(), "$lt": 5}},
            doc! {"v": 1, "$and": [{"t": {"$gte": d.clone()}}]},
            doc! {"$expr": {"$gt": ["$t", d.clone()]}},
        ] {
            assert!(bounds_time(&f, "t"), "{f}");
        }
        for f in [
            doc! {"t": {"$gt": 5}},
            doc! {"t": {"$ne": d.clone()}},
            doc! {"t": {"$not": {"$lt": d.clone()}}},
            doc! {"t": {"$in": [d.clone(), 5]}},
            doc! {"$or": [{"t": {"$gt": d.clone()}}, {"v": 1}]},
            doc! {"$nor": [{"t": {"$lt": d.clone()}}]},
            doc! {"u": {"$gt": d.clone()}},
        ] {
            assert!(!bounds_time(&f, "t"), "{f}");
        }
    }

    /// A time-series collection's indexes as mongod 8.2.11 named them in
    /// its `planSummary` (RM-496): on its buckets.
    #[test]
    fn a_time_series_index_is_named_as_its_buckets_keep_it() {
        let layout = Layout::of(&doc! {"timeseries": {"timeField": "t", "metaField": "m"}})
            .expect("a time-series layout");
        let named = |key: Document| {
            let mut out = Vec::new();
            let plan =
                doc! {"stage": "FETCH", "inputStage": {"stage": "IXSCAN", "keyPattern": key}};
            leaves(&plan, Some(&layout), &mut out);
            out.join(", ")
        };
        assert_eq!(
            named(doc! {"m": 1, "t": 1}),
            "IXSCAN { meta: 1, control.min.t: 1, control.max.t: 1 }"
        );
        assert_eq!(
            named(doc! {"m.a": 1, "t": -1}),
            "IXSCAN { meta.a: 1, control.max.t: -1, control.min.t: -1 }"
        );
        assert_eq!(named(doc! {"m.b": -1}), "IXSCAN { meta.b: -1 }");
        assert_eq!(
            named(doc! {"v": 1}),
            "IXSCAN { control.min.v: 1, control.max.v: 1 }"
        );
    }
}
