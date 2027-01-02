//! `explain`: the plan mongod would report for a command, and what running
//! it would examine.
//!
//! The reply is built from mongod's planning RULES, measured on 8.2.11 with
//! `tools/probes/explain_commands.py`: which predicates bound which index
//! and how the bounds print, what the fetch rechecks, when an index serves
//! the sort or covers the projection, and the stage vocabulary of each
//! command. It is a description of the plan mongod runs for the query. This
//! server's own storage layer may read the same documents another way.
//!
//! The choice mongod makes by trial when several plans could serve one
//! query is counted over the collection (`trial.rs`), with its plan
//! ranker's scores and tie-breaking bonuses, and the plans it tried are
//! listed as `rejectedPlans` and `allPlansExecution`. Without the
//! collection to count over, a fixed order of preference decides
//! (`plan.rs`). A read keeps mongod's plan cache (`plan_cache.rs`, keyed by
//! `cache_key.rs`); `explain` neither reads nor writes it, as mongod's does
//! not, but reports the key's hashes and which plan is cached (`isCached`).

mod bounds;
mod cache_key;
mod change_stream;
pub(crate) mod debug_string;
mod deps;
pub(crate) mod distinct;
mod entry_size;
mod enumerator;
mod exec;
pub(crate) mod geo;
pub(crate) mod hoist;
pub(crate) mod hybrid;
mod json_schema;
pub(crate) mod looks;
pub(crate) mod multi_planner;
mod node;
pub(crate) mod order;
pub(crate) mod parsed;
mod plan;
pub(crate) mod plan_cache;
mod reads;
mod sbe;
pub(crate) mod shape;
mod simplify;
pub(crate) mod stream;
mod sub_stages;
pub(crate) mod summary;
pub(crate) mod text;
mod trial;
pub(crate) mod ts_engine;
mod union;

use crate::index_bytes::Edge;
use crate::util::{as_i64, command_error, decode_docs};
use crate::{CommandContext, CommandError, HandlerResult, SERVER_VERSION};
use bson::{doc, Bson, Document};
pub(crate) use debug_string::{index_entry_text, value as printed_value, CanonicalQuery};
pub(crate) use node::IndexInfo;
pub(crate) use node::Node;
use node::{num, Stats};
pub(crate) use parsed::parsed_query;
pub(crate) use plan::{
    begin_operation, is_id_point, near_refusal, plan_is_cached, plan_untried, planned_apart,
    planned_collection_scan, planned_scans, planning_scope, planning_spent, plans_again,
    plans_nothing, refused_plan, replanned, wildcard_hint_refusal, without_checks,
};
use plan::{Hint, Query};
use secantus_core::collation::Collation;
use secantus_core::query::bson_type_name;
pub(crate) use shape::{is_no_partition, tailable_hint};
use shape::{Kind, Shape};
use std::sync::Arc;

fn err(code: i32, name: &str, msg: impl Into<String>) -> CommandError {
    CommandError::new(code, name, msg.into())
}

#[derive(Clone, Copy, PartialEq)]
enum Verbosity {
    QueryPlanner,
    ExecutionStats,
    AllPlans,
}

/// The commands mongod knows but will not explain.
fn known_command(name: &str) -> bool {
    crate::lookup(name).is_some()
}

fn verbosity_of(doc: &Document) -> Result<Verbosity, CommandError> {
    match doc.get("verbosity") {
        None | Some(Bson::Null) => Ok(Verbosity::AllPlans),
        Some(Bson::String(s)) => match s.as_str() {
            "queryPlanner" => Ok(Verbosity::QueryPlanner),
            "executionStats" => Ok(Verbosity::ExecutionStats),
            "allPlansExecution" => Ok(Verbosity::AllPlans),
            other => Err(err(
                2,
                "BadValue",
                format!(
                    "Enumeration value '{other}' for field 'explain.verbosity' is not a valid value."
                ),
            )),
        },
        Some(other) => Err(err(
            14,
            "TypeMismatch",
            format!(
                "BSON field 'explain.verbosity' is the wrong type '{}', expected type 'string'",
                bson_type_name(other)
            ),
        )),
    }
}

/// Run the command itself for its argument checks, and throw the result away.
fn validate(
    handler: crate::Handler,
    inner: &Document,
    ctx: &mut CommandContext,
) -> Result<(), CommandError> {
    let reply = order::uncounted(|| handler(inner, ctx))?;
    // A streamed first batch is the dry run's, not the reply's.
    ctx.pending_batch = None;
    if let Ok(cursor) = reply.get_document("cursor") {
        if let Some(id) = cursor.get("id").and_then(as_i64).filter(|id| *id != 0) {
            if let Ok(cursors) = ctx.cursors() {
                cursors.kill(&[id]);
            }
        }
    }
    let ok = reply.get("ok").is_some_and(crate::util::truthy);
    if ok {
        return Ok(());
    }
    Err(err(
        reply.get("code").and_then(as_i64).unwrap_or(1) as i32,
        reply.get_str("codeName").unwrap_or("InternalError"),
        reply.get_str("errmsg").unwrap_or("command failed"),
    ))
}

/// The collection a command names, or mongod's refusal of the name.
fn collection(inner: &Document, name: &str, db: &str) -> Result<String, CommandError> {
    match inner.get(name) {
        Some(Bson::String(s)) if !s.is_empty() => Ok(s.clone()),
        Some(Bson::String(_)) => Err(err(
            73,
            "InvalidNamespace",
            format!("Invalid namespace specified: {db}"),
        )),
        Some(uuid) if crate::is_uuid(uuid) && matches!(name, "find" | "count") => {
            crate::generic::uuid(name, uuid)?;
            Err(err(
                73,
                "InvalidNamespace",
                if name == "find" {
                    "Providing collection UUID for explain is forbidden"
                } else {
                    crate::NOT_BY_UUID
                },
            ))
        }
        Some(uuid) if crate::is_uuid(uuid) => Err(err(73, "InvalidNamespace", crate::NOT_BY_UUID)),
        Some(other) => Err(err(
            73,
            "InvalidNamespace",
            format!("Collection name has invalid type {}", bson_type_name(other)),
        )),
        None => Err(err(
            73,
            "InvalidNamespace",
            "Collection name has invalid type missing",
        )),
    }
}

/// An unknown hint, in the words every command on this server uses for it
/// (mongod prints its parse of the query here; `tasks/backlog-rust-mongodb.md`).
fn bad_hint(hint: &Bson) -> CommandError {
    let rendered = match hint {
        Bson::String(s) => format!("\"{s}\""),
        other => secantus_core::aggregate::render_value_compact(other),
    };
    err(
        2,
        "BadValue",
        format!("hint {rendered} does not correspond to an existing index"),
    )
}

/// mongod's planner error for `s`, as it prints the query it was asked.
fn planner_error(ns: &str, s: &Shape, reason: &str) -> String {
    with_canonical(ns, s, |query| query.planner_error(reason))
}

/// What `print` makes of the query `s` asks of `ns`, as mongod prints it.
fn with_canonical(ns: &str, s: &Shape, print: impl Fn(&CanonicalQuery) -> String) -> String {
    let simple = doc! {"locale": "simple"};
    let named = s.options.get_document("collation").ok();
    // An aggregate's collation is spelled out in full; a find's is as given.
    let full = named
        .filter(|_| s.pipeline)
        .and_then(secantus_core::collation::parse);
    let named = full.as_ref().map(|c| c.spec()).or(named);
    let query = CanonicalQuery {
        ns: ns.to_string(),
        filter: &s.filter,
        sort: s.sort.as_ref(),
        projection: s.projection.as_ref(),
        skip: Some(s.skip),
        limit: Some(if s.spent { 0 } else { s.limit }),
        collation: if s.pipeline {
            named.or(Some(&simple))
        } else {
            named
        },
        batch_size: s.batch_size,
    };
    print(&query)
}

fn resolve_hint(hint: Option<&Bson>, catalog: &[Arc<IndexInfo>]) -> Result<Hint, CommandError> {
    match hint {
        None | Some(Bson::Null) => Ok(Hint::None),
        Some(given @ Bson::String(name)) => catalog
            .iter()
            .find(|ix| ix.clustered.as_ref().unwrap_or(&ix.name) == name)
            .map(|ix| Hint::Index(ix.name.clone()))
            .ok_or_else(|| bad_hint(given)),
        Some(Bson::Document(d)) if d.is_empty() => Ok(Hint::None),
        Some(given @ Bson::Document(d)) => {
            if let Some(n) = d.get("$natural").and_then(as_i64) {
                return Ok(Hint::Natural(n < 0));
            }
            catalog
                .iter()
                .find(|ix| secantus_core::order::same_key_pattern(&ix.key, d))
                .map(|ix| Hint::Index(ix.name.clone()))
                .ok_or_else(|| bad_hint(given))
        }
        Some(_) => Err(err(
            9,
            "FailedToParse",
            "Hint must be a string or an object",
        )),
    }
}

/// Why `notablescan` refuses a read: the plan mongod would run scans the
/// collection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TableScan {
    /// No index serves the query.
    Unindexed,
    /// A `{$natural: ±1}` hint forces the scan.
    Natural,
    /// The read is tailable, so it can be nothing else.
    Tailable,
}

/// Whether `plan` reads the collection rather than an index.
fn scans_collection(plan: &Node) -> bool {
    match plan {
        // A scan between two `_id`s of a clustered collection reads no more
        // than an index scan would (`collscanIsBounded`).
        Node::CollScan { range, .. } => range.is_none(),
        Node::Fetch { input, .. }
        | Node::Sort { input, .. }
        | Node::TextMatch { input, .. }
        | Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::Projection { input, .. }
        | Node::ReturnKey(input)
        | Node::SortKeyGenerator(input)
        | Node::Subplan(input)
        | Node::Count(input)
        | Node::Update(input)
        | Node::Delete { input, .. } => scans_collection(input),
        Node::Or(inputs)
        | Node::TextOr(inputs)
        | Node::AndSorted(inputs)
        | Node::SortMerge { inputs, .. } => inputs.iter().any(scans_collection),
        Node::IxScan(_)
        | Node::GeoNear { .. }
        | Node::Eof(_)
        | Node::Express { .. }
        | Node::IdHack(_)
        | Node::ExpressWrite { .. }
        | Node::CountScan(_)
        | Node::FastCount
        | Node::DistinctScan(..) => false,
    }
}

/// What `notablescan` makes of `plan`, planned with `hint`.
fn table_scan(plan: &Node, hint: &Hint) -> Option<TableScan> {
    if !scans_collection(plan) {
        return None;
    }
    Some(match hint {
        Hint::Natural(_) => TableScan::Natural,
        _ => TableScan::Unindexed,
    })
}

/// Whether the plan mongod runs for a read of `coll` -- `filter`, `sort`
/// (a find's or a findAndModify's; `None` for the rest), `hint` and
/// `collation` -- scans the collection. The read's own checks have already
/// passed; a hint the planner does not know is the read's to refuse, so it
/// is not refused here.
pub(crate) fn plans_table_scan(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    sort: Option<&Document>,
    hint: Option<&Bson>,
    collation: Option<&Collation>,
) -> Result<Option<TableScan>, CommandError> {
    let catalog = catalog(storage, db, coll, None).map_err(command_error)?;
    let (catalog, _) =
        crate::index_filters::apply(storage, db, coll, filter, sort, None, collation, catalog);
    let Ok(hint) = resolve_hint(hint, &catalog) else {
        return Ok(None);
    };
    let canonical = parsed::parsed_query_under(filter, collation);
    let implies =
        plan::answered_once(|partial: &Document| storage.query_implies_partial(filter, partial));
    let q = Query {
        canonical: &canonical,
        sort: sort.filter(|s| order::plain_sort(s)),
        projection: None,
        skip: 0,
        limit: 0,
        spent: false,
        hint: hint.clone(),
        collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: false,
        projected: false,
        read_behind: false,
        wanted: None,
        sbe: false,
        implies: &implies,
        oplog: plan::OplogRead::of(db, coll, false),
        trial: None,
    };
    Ok(table_scan(&plan::plan(&q, &catalog), &hint))
}

/// The access mongod's planner takes to the buckets of a time-series
/// collection for a read (RM-701).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BucketAccess {
    /// The buckets in order, a collection scan.
    Scan,
    /// One index over the buckets, by name: FETCH over its IXSCAN, with
    /// its bounds where it is a plain ascending scan they can be read in.
    Index(String, Option<crate::ts_buckets::UnionScan>),
    /// An `OR` of index scans over the buckets, each child read to its end
    /// in turn (an `$or` every branch of which an index answers).
    Union(Vec<crate::ts_buckets::UnionScan>),
    /// A plan this planner cannot tell from mongod's without a trial run of
    /// several candidates, or one that is not a plain index scan.
    Unsure,
}

/// How mongod's planner reads the buckets for a read, and what its trial
/// left buffered.
#[derive(Debug)]
pub(crate) struct BucketPlan {
    pub access: BucketAccess,
    /// The buckets the winner of a trial between several plans handed over
    /// in it (`MultiPlanStage`): the cursor stage's first buffer holds them
    /// all (measured 8.2.11, 2026-11-28: 20, 40, 100 and 101 buckets for
    /// 20, 40, 100 and 300 that match, against 32 with one plan). 0 when no
    /// trial ran.
    pub buffered: usize,
    /// Several candidates ran a trial: the planner's checks are the leaves of
    /// all of them, which this planner does not build.
    pub contested: bool,
}

/// The plan for `bucket_filter`, a read's bucket-level predicates, over
/// the indexes of `system.buckets.<coll>` named in `only` and its clustered
/// `_id` (a filter on the time field bounds it), planned with `hint` (an
/// index by name) and `collation`. Where several plans could answer it,
/// mongod's trial runs them over the buckets (RM-701, RM-810).
pub(crate) fn bucket_access(
    storage: &dyn crate::storage::Storage,
    db: &str,
    buckets: &str,
    bucket_filter: &Document,
    only: &[String],
    hint: Option<&str>,
    collation: Option<&Collation>,
) -> Result<BucketPlan, CommandError> {
    let unsure = BucketPlan {
        access: BucketAccess::Unsure,
        buffered: 0,
        contested: false,
    };
    let catalog: Vec<_> = catalog(storage, db, buckets, None)
        .map_err(command_error)?
        .into_iter()
        .filter(|ix| ix.clustered.is_some() || only.contains(&ix.name))
        .collect();
    let hint = match hint {
        Some(name) if catalog.iter().any(|ix| ix.name == name) => Hint::Index(name.to_string()),
        Some(_) => return Ok(unsure),
        None => Hint::None,
    };
    let canonical = parsed::parsed_query(bucket_filter);
    // mongod proves a bucket filter's `$_internalExpr` comparisons against a
    // partial index's as the comparisons they say (measured 8.2.11,
    // 2026-11-26: `v < 3000, v > 5` is an index scan beside a partial
    // filter of `v > 5`).
    let as_query = as_comparisons(bucket_filter);
    let implies = plan::answered_once(|partial: &Document| {
        storage.query_implies_partial(&as_query, &as_comparisons(partial))
    });
    let q = Query {
        canonical: &canonical,
        sort: None,
        projection: None,
        skip: 0,
        limit: 0,
        spent: false,
        hint: hint.clone(),
        collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: false,
        projected: false,
        read_behind: false,
        wanted: None,
        sbe: false,
        implies: &implies,
        oplog: plan::OplogRead::No,
        trial: None,
    };
    // An `$or` is planned under a SUBPLAN (measured 8.2.11, 2026-11-26):
    // `v < 100 or v > 3900` beside `{v: 1}` has a branch no index bounds, so
    // one scan of the buckets (63 after the delete, as with no index), and
    // `v < 100 or v < 50` is one index scan. One that is the whole read is
    // its SUBPLAN's `OR` of its branches' scans (`v < 100 or w < 100` beside
    // `{v: 1}` and `{w: 1}`, 112 after the delete); beside another clause
    // the `OR` is one candidate of several.
    let alone = bucket_filter.len() == 1 && bucket_filter.contains_key("$or");
    // Several candidates, the clustered scan among them where the filter
    // bounds the bucket `_id`, are a trial between them.
    if hint == Hint::None && plan::contested(&q, &catalog) {
        let vars = secantus_core::vars::Vars::new();
        let ask = order::Ask {
            db,
            coll: buckets,
            filter: bucket_filter,
            sort: None,
            hint: None,
            collation,
            vars: &vars,
            limit: 0,
            asked: crate::near::Asked {
                cached: true,
                ..Default::default()
            },
        };
        let Some((node, buffer)) =
            order::tried(storage, &ask, &q, &catalog, &canonical, true).map_err(command_error)?
        else {
            return Ok(unsure);
        };
        let access = match node {
            Node::Subplan(inner) => access_of(*inner, alone),
            node => access_of(node, true),
        };
        return Ok(BucketPlan {
            access,
            buffered: buffer.map_or(0, |b| b.results),
            contested: true,
        });
    }
    let access = match plan::plan(&q, &catalog) {
        Node::Subplan(inner) => access_of(*inner, alone),
        node => access_of(node, false),
    };
    Ok(BucketPlan {
        access,
        buffered: 0,
        contested: false,
    })
}

/// The children of an `OR` of index scans (under a FETCH that may recheck),
/// as a bucket read goes through them; `None` when a child is anything but
/// an ascending, bounded scan of a plain index whose keys are its values.
fn union_of(node: &Node) -> Option<Vec<crate::ts_buckets::UnionScan>> {
    let (top, or) = match node {
        Node::Fetch { filter, input } => (filter.as_deref(), &**input),
        other => (None, other),
    };
    let Node::Or(children) = or else { return None };
    children
        .iter()
        .map(|child| bounded_scan(child, top))
        .collect()
}

/// One ascending, bounded scan of a plain index whose keys are its values
/// (under a FETCH that may recheck), as a bucket read goes through it, with
/// `top` rechecked on what it returns too.
fn bounded_scan(child: &Node, top: Option<&Document>) -> Option<crate::ts_buckets::UnionScan> {
    use crate::ts_buckets::{EncodedInterval, UnionScan};
    let (own, scan) = match child {
        Node::Fetch { filter, input } => (filter.as_deref(), &**input),
        other => (None, other),
    };
    let Node::IxScan(ix) = scan else { return None };
    let index = &ix.index;
    if ix.backward
        || ix.no_bounds
        || !index.plain
        || index.collation.is_some()
        || index.is_multikey()
        || index.fields().iter().any(|(_, dir)| *dir < 0)
    {
        return None;
    }
    let bounds = ix
        .bounds
        .iter()
        .map(|list| {
            list.iter()
                .map(|i| EncodedInterval {
                    lo: bounds::sort_key(&i.lo),
                    lo_incl: i.lo_incl,
                    hi: bounds::sort_key(&i.hi),
                    hi_incl: i.hi_incl,
                })
                .collect()
        })
        .collect();
    Some(UnionScan {
        index: index.name.clone(),
        bounds,
        contiguous: exec::contiguous(&ix.bounds),
        seeks: seeked_apart(&ix.bounds),
        key_filter: ix.filter.clone(),
        filters: [own, top].into_iter().flatten().cloned().collect(),
    })
}

/// Whether mongod's slot-based engine seeks each interval of `bounds` on
/// its own, examining no key between them: points, then at most one range,
/// then fields with no bounds, at most [`MAX_SEEKS`] in all.
fn seeked_apart(bounds: &[Vec<bounds::Interval>]) -> bool {
    let points = bounds
        .iter()
        .take_while(|list| list.iter().all(bounds::Interval::is_point))
        .count();
    let ranged = bounds[points..].split_first().is_none_or(|(one, rest)| {
        one.len() == 1 && rest.iter().all(|l| matches!(&l[..], [i] if i.is_all()))
    });
    ranged
        && bounds[..points]
            .iter()
            .try_fold(1_usize, |n, list| n.checked_mul(list.len()))
            .is_some_and(|n| n <= MAX_SEEKS)
}

/// How a bucket read goes through the plan `node`.
fn access_of(node: Node, union: bool) -> BucketAccess {
    if union {
        if let Some(children) = union_of(&node) {
            return BucketAccess::Union(children);
        }
    }
    match node {
        Node::CollScan { .. } => BucketAccess::Scan,
        Node::Fetch { ref input, .. } => match &**input {
            Node::IxScan(scan) => {
                BucketAccess::Index(scan.index.name.clone(), bounded_scan(&node, None))
            }
            _ => BucketAccess::Unsure,
        },
        _ => BucketAccess::Unsure,
    }
}

/// `filter` with its `$_internalExpr` comparisons as the plain ones, and a
/// top-level `$and` of distinct fields flattened into one document, so the
/// implication test of the partial index reads either.
fn as_comparisons(filter: &Document) -> Document {
    fn rename(v: &Bson) -> Bson {
        match v {
            Bson::Document(d) => Bson::Document(
                d.iter()
                    .map(|(k, v)| {
                        let k = match k.as_str() {
                            "$_internalExprEq" => "$eq",
                            "$_internalExprGt" => "$gt",
                            "$_internalExprGte" => "$gte",
                            "$_internalExprLt" => "$lt",
                            "$_internalExprLte" => "$lte",
                            other => other,
                        };
                        (k.to_string(), rename(v))
                    })
                    .collect(),
            ),
            Bson::Array(a) => Bson::Array(a.iter().map(rename).collect()),
            other => other.clone(),
        }
    }
    let Bson::Document(renamed) = rename(&Bson::Document(filter.clone())) else {
        return filter.clone();
    };
    let mut out = Document::new();
    for (k, v) in renamed {
        match (k.as_str(), &v) {
            ("$and", Bson::Array(items))
                if items.iter().all(|i| {
                    i.as_document()
                        .is_some_and(|d| d.keys().all(|k| !k.starts_with('$')))
                }) =>
            {
                let mut merged = Document::new();
                let mut distinct = true;
                for item in items.iter().filter_map(Bson::as_document) {
                    for (ik, iv) in item {
                        distinct &= merged.insert(ik.clone(), iv.clone()).is_none();
                    }
                }
                if distinct {
                    out.extend(merged);
                } else {
                    out.insert(k, v);
                }
            }
            _ => {
                out.insert(k, v);
            }
        }
    }
    out
}

/// The filter and sort of the query an aggregate's leading stages make, as
/// `explain` reports it.
pub(crate) fn pipeline_query(coll: &str, pipeline: &[Bson]) -> (Document, Option<Document>) {
    let q = pipeline_canonical(coll, pipeline);
    (q.filter, q.sort)
}

/// The query an aggregate's leading stages make, as mongod's planner holds
/// it: the filter and sort it took in, the projection it adds for the
/// stages it did not, and the paging.
pub(crate) struct PipelineQuery {
    pub filter: Document,
    pub sort: Option<Document>,
    pub projection: Option<Document>,
    pub skip: i64,
    pub limit: i64,
    /// The stages it did not take, in the order they run.
    pub rest: Vec<Bson>,
    /// The `$project` (or `$unset`) stage it took as the projection, as
    /// written; `None` when the projection is the fields `rest` reads.
    pub projection_stage: Option<Bson>,
}

/// How many leading stages of `hoisted` (a pipeline over `db.coll`, its
/// `$match`es hoisted) mongod runs in its slot-based engine, read under `hint`
/// and `collation` (the command's, else the collection's default): what
/// [`secantus_core::sbe::pushdown`] decides, except that an `_id` point read
/// keeps the whole pipeline classic ([`id_hack_read`]).
pub(crate) fn sbe_pushdown(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    hoisted: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&Collation>,
) -> Option<usize> {
    // A query setting's `queryFramework: "classic"` keeps it all classic.
    if crate::query_settings::framework() == Some(crate::query_settings::Framework::Classic) {
        return None;
    }
    // mongod reads its oplog in its classic engine (measured 8.2.11).
    if crate::util::is_oplog(db, coll) {
        return None;
    }
    if id_hack_read(
        coll,
        hoisted,
        hint,
        same_collation(storage, db, coll, collation),
    ) {
        return None;
    }
    if hinted_group_stays_classic(storage, db, coll, hoisted, hint) {
        return None;
    }
    // A time-series collection is a view to mongod's `$lookup`: it resolves
    // to the unpacking of its buckets, so the slot-based engine takes no
    // `$lookup` of it (`DocumentSourceLookUp::determineSbeCompatibility`,
    // RM-1101).
    let is_view = |from: &str| {
        crate::views::is_view(storage, db, from)
            || storage
                .get_collection_options(db, from)
                .is_ok_and(|o| o.contains_key("timeseries"))
    };
    // One secondary namespace that is a view leaves no `$lookup` of the
    // pipeline to the slot-based engine, the others' included
    // (`MultipleCollectionAccessor::isAnySecondaryNamespaceAViewOrNotFullyLocal`;
    // measured 8.2.11, 2026-12-12, RM-1101: a plain `$lookup` ahead of one
    // over a view counts the checks of a classic one, one ahead of a
    // sub-pipeline lookup over a view the checks of an SBE one).
    let mut secondary = Vec::new();
    crate::views::foreign_execution_namespaces(hoisted, &mut secondary);
    let any_view = secondary.iter().any(|c| is_view(c));
    let is_view = |from: &str| any_view || is_view(from);
    // `queryFramework: "sbe"` (`trySbeEngine`) runs the find layer in SBE
    // with nothing pushed after it (RM-542).
    let try_sbe_engine =
        crate::query_settings::framework() == Some(crate::query_settings::Framework::Sbe);
    let stages: Vec<Document> = hoisted
        .iter()
        .filter_map(|s| s.as_document().cloned())
        .collect();
    let takes_exclusion = stages
        .iter()
        .position(shape::is_exclusion_stage)
        .is_some_and(|at| deps::takes_exclusion(&stages[at + 1..]) == Some(true));
    let end =
        secantus_core::sbe::pushdown_under(hoisted, &is_view, try_sbe_engine, takes_exclusion)?;
    // A pipeline over a time-series collection runs its `$lookup`s in the
    // classic engine, each row's join a read of its own, behind a `$group`
    // too (measured 8.2.11, 2027-01-01).
    let joins = stages.iter().position(|s| s.contains_key("$lookup"));
    match joins.filter(|at| *at < end) {
        Some(at) if crate::ts_store::layout_of(storage, db, coll).is_some() => {
            (at > 0).then_some(at)
        }
        _ => Some(end),
    }
}

/// Whether a hinted `$group` runs in the classic engine: one a DISTINCT_SCAN
/// of the hinted index would answer, were it not for a sort that index does
/// not give or a query on a field it does not hold (measured 8.2.11,
/// 2026-12-31: `{$sort: {b: 1, a: 1}}`, or `{$match: {a: 3}}`, and
/// `{$group: {_id: "$b"}}` hinted to `b_1`).
fn hinted_group_stays_classic(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    hoisted: &[Bson],
    hint: Option<&Bson>,
) -> bool {
    if hint.is_none()
        || !hoisted
            .iter()
            .any(|s| s.as_document().is_some_and(|d| d.contains_key("$group")))
    {
        return false;
    }
    let stages: Vec<Document> = hoisted
        .iter()
        .map_while(|s| s.as_document().cloned())
        .collect();
    let Ok(mut s) = shape::find(coll, &doc! { "find": coll }) else {
        return false;
    };
    shape::absorb(&mut s, &stages);
    let Some((field, ..)) = group_scan_of(&s) else {
        return false;
    };
    let Ok(catalog) = catalog(storage, db, coll, None) else {
        return false;
    };
    let Ok(Hint::Index(name)) = resolve_hint(hint, &catalog) else {
        return false;
    };
    catalog.iter().find(|ix| ix.name == name).is_some_and(|ix| {
        let fields = ix.fields();
        let leads = |i: usize, k: &str| fields.get(i).is_some_and(|(f, _)| *f == k);
        ix.plain
            && !ix.sparse
            && ix.partial.is_none()
            && leads(0, &field)
            && !(s
                .sort
                .iter()
                .flat_map(Document::keys)
                .enumerate()
                .all(|(i, k)| leads(i, k))
                && query_fields(&s.filter)
                    .iter()
                    .all(|f| ix.position(f).is_some()))
    })
}

/// Whether mongod runs `hoisted` over `db.coll` in its slot-based engine,
/// when `coll` is a time-series collection, whose unpacking stands in front
/// of the pipeline when mongod chooses ([`ts_engine`], RM-938); for any
/// other, `pushed`: whether [`sbe_pushdown`] pushes anything. A query
/// setting that names the engine is `sbe_pushdown`'s to follow.
pub(crate) fn time_series_in_sbe(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    hoisted: &[Bson],
    pushed: bool,
) -> bool {
    if crate::query_settings::framework().is_some() {
        return pushed;
    }
    let fields = storage
        .get_collection_options(db, coll)
        .ok()
        .and_then(|options| crate::timeseries::Fields::of(&options));
    let Some(fields) = fields else {
        return pushed;
    };
    let meta_indexed = storage.list_indexes(db, coll).is_ok_and(|indexes| {
        indexes.iter().any(|spec| {
            spec.get_document("key")
                .is_ok_and(|key| key.keys().next() == fields.meta.as_ref())
        })
    });
    // A `$skip` of 0 is erased by the optimizer, and the stages around it
    // are as if it were not written (measured 8.2.11, 2026-12-16: `[$set,
    // $skip 0, $limit 7, $group]` is classic as `[$set, $limit 7, $group]`).
    let stages: Vec<Bson> = hoisted
        .iter()
        .filter(|s| {
            s.as_document()
                .filter(|d| d.len() == 1)
                .and_then(|d| d.get("$skip"))
                .and_then(crate::util::as_i64)
                != Some(0)
        })
        .cloned()
        .collect();
    ts_engine::runs_in_sbe(&stages, &fields, meta_indexed)
}

/// Whether the read uses the collection's own collation.
fn same_collation(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    collation: Option<&Collation>,
) -> bool {
    let default = crate::util::default_collation(storage, db, coll);
    match (collation, default.as_ref()) {
        (None, None) => true,
        (Some(a), Some(b)) => a.same(b),
        _ => false,
    }
}

/// Whether mongod runs a `find` of `db.coll` in its slot-based engine: only
/// under a query setting's `queryFramework: "sbe"` (`trySbeEngine`; the
/// default `trySbeRestricted` runs a plain `find` classic), when SBE
/// compiles its filter and projection, and when it is not an `_id` point
/// read, which mongod's express path runs classic (RM-418).
#[allow(clippy::too_many_arguments)]
pub(crate) fn find_runs_in_sbe(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    projection: Option<&Document>,
    skip: i64,
    hint: Option<&Bson>,
    collation: Option<&Collation>,
) -> bool {
    if crate::query_settings::framework() != Some(crate::query_settings::Framework::Sbe)
        || !secantus_core::sbe::find_compatible(filter, projection)
    {
        return false;
    }
    let mut read = vec![Bson::Document(doc! { "$match": filter.clone() })];
    if skip > 0 {
        read.push(Bson::Document(doc! { "$skip": skip }));
    }
    !id_hack_read(
        coll,
        &read,
        hint,
        same_collation(storage, db, coll, collation),
    )
}

/// Whether mongod reads the front of `pipeline` as an `_id` point query
/// (`isIdHackEligibleQuery`): its filter, as the planner optimises it
/// (a one-value `$in`, a one-clause `$and` / `$or` and an always-true `$expr`
/// fall away), is exactly an `_id` equality to a value with exact bounds (not
/// null, an array or a regex), with no hint, no `$skip` and the collection's
/// own collation. mongod runs such a query in its classic engine, so nothing
/// after it is pushed down (measured 8.2.11, 2026-11-08: `$mod` by zero in
/// a `$group` behind `{$match: {_id: 1}}` is the classic 16610, RM-330).
fn id_hack_read(coll: &str, pipeline: &[Bson], hint: Option<&Bson>, same_collation: bool) -> bool {
    let hinted = hint.is_some_and(|h| !matches!(h, Bson::Document(d) if d.is_empty()));
    if hinted || !same_collation {
        return false;
    }
    let q = pipeline_canonical(coll, pipeline);
    let canonical = parsed_query(&q.filter);
    q.skip == 0 && matches!(plan::point_lookup(&canonical), Some(("_id", _)))
}

/// Whether mongod's query layer runs all of `pipeline` over `db.coll`, so
/// the aggregate has no cursor stage and its checks are a `find`'s
/// (RM-360): its planner takes every stage, or its slot-based engine takes
/// a pipeline of `$match` and `$group` stages. Other stages SBE takes can
/// leave one of theirs to the pipeline (measured 8.2.11, 2026-11-12: a
/// `$count`'s `$project`, a `$bucket`'s `$sort`, a `$sort` after a
/// `$group`), whose count is not modelled yet.
pub(crate) fn query_layer_takes_whole(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&Collation>,
) -> bool {
    if pipeline_canonical(coll, pipeline).rest.is_empty() {
        return true;
    }
    let hoisted = hoist::hoist_matches(pipeline);
    // A `$project` ahead of the first `$group` is run with it (measured
    // 8.2.11, 2027-01-01).
    let name = |s: &Bson| {
        s.as_document()
            .and_then(|d| d.keys().next().cloned())
            .unwrap_or_default()
    };
    let first_group = hoisted.iter().position(|s| name(s) == "$group");
    let grouped = hoisted.iter().enumerate().all(|(i, s)| match &*name(s) {
        "$match" | "$group" | "$sort" | "$skip" | "$limit" => true,
        "$project" => first_group.is_some_and(|g| i < g),
        _ => false,
    });
    grouped && sbe_pushdown(storage, db, coll, &hoisted, hint, collation) == Some(hoisted.len())
}

pub(crate) fn pipeline_canonical(coll: &str, pipeline: &[Bson]) -> PipelineQuery {
    let stages: Vec<Document> = pipeline
        .iter()
        .map_while(|s| s.as_document().cloned())
        .collect();
    let Ok(mut s) = shape::find(coll, &doc! { "find": coll }) else {
        return PipelineQuery {
            filter: Document::new(),
            sort: None,
            projection: None,
            skip: 0,
            limit: 0,
            rest: pipeline.to_vec(),
            projection_stage: None,
        };
    };
    shape::absorb(&mut s, &stages);
    // What reads the pipeline takes a limit of 0 for none, so a spent limit
    // is a skip past every document there is: the same documents, none, and
    // the same interrupt checks as mongod's `LIMIT` 0 over `SKIP` (RM-1101);
    // only `explain` prints the plan (RM-10022).
    let (skip, limit) = if s.spent {
        (shape::EVERY_DOCUMENT, 0)
    } else {
        (s.skip, s.limit)
    };
    PipelineQuery {
        filter: s.filter,
        sort: s.sort,
        projection: s.projection,
        skip,
        limit,
        rest: s.rest.into_iter().map(Bson::Document).collect(),
        projection_stage: s.projection_stage.map(Bson::Document),
    }
}

/// Everything read from storage to plan one collection. Its documents are
/// read only when something asks for them: a trial that reads what its
/// plans reach does not (RM-610).
struct Target {
    exists: bool,
    docs: std::cell::OnceCell<Vec<Document>>,
    /// The fields the request may read, when every one can be told: only
    /// they are held of a large collection's documents.
    reads: Option<std::collections::BTreeSet<String>>,
    /// Where each of the documents is, when only [`Self::reads`] is held.
    ids: std::cell::OnceCell<Vec<crate::storage::RecordId>>,
    catalog: Vec<Arc<IndexInfo>>,
    db: String,
    coll: String,
}

impl Target {
    /// The whole collection, read from `storage` the first time it is
    /// asked for.
    fn docs(&self, storage: &dyn crate::storage::Storage) -> Result<&[Document], CommandError> {
        if let Some(docs) = self.docs.get() {
            return Ok(docs);
        }
        let docs = if let Some(docs) = self.streamed(storage)? {
            docs
        } else if self.exists {
            let raw = storage
                .find_collated(
                    &self.db,
                    &self.coll,
                    &Document::new(),
                    None,
                    None,
                    None,
                    &secantus_core::vars::Vars::new(),
                )
                .map_err(command_error)?;
            decode_docs(raw)?
        } else {
            vec![]
        };
        Ok(self.docs.get_or_init(|| docs))
    }

    /// The documents of a large collection, each decoded as it is read, if
    /// the process has the memory for them; `None`: it is not one.
    fn streamed(
        &self,
        storage: &dyn crate::storage::Storage,
    ) -> Result<Option<Vec<Document>>, CommandError> {
        /// More than this is not held twice, as BSON and decoded.
        const LARGE: i64 = 16 << 20;
        /// How many are read at a time.
        const CHUNK: usize = 1_000;
        let (db, coll) = (&self.db, &self.coll);
        if !self.exists || !storage.can_stream(db, coll).map_err(command_error)? {
            return Ok(None);
        }
        let sizes = storage.collection_sizes(db, coll).map_err(command_error)?;
        if sizes.data_size < LARGE {
            return Ok(None);
        }
        if self.reads.is_none() {
            secantus_core::deadline::check_memory_for(sizes.data_size as usize)?;
        }
        let (mut docs, mut after, mut ids) = (Vec::new(), None, Vec::new());
        while let Some(read) = storage
            .records_after(db, coll, after.take(), CHUNK, false)
            .map_err(command_error)?
        {
            let Some((last, _)) = read.last() else {
                if self.reads.is_some() {
                    let _ = self.ids.set(ids);
                }
                return Ok(Some(docs));
            };
            secantus_core::deadline::check()?;
            after = Some(last.clone());
            let Some(reads) = &self.reads else {
                docs.extend(decode_docs(read.into_iter().map(|(_, doc)| doc).collect())?);
                continue;
            };
            ids.extend(read.iter().map(|(id, _)| id.clone()));
            for doc in decode_docs(read.into_iter().map(|(_, doc)| doc).collect())? {
                let kept = |name: &str| {
                    reads.contains(name) || name.contains('.') || name.starts_with('$')
                };
                docs.push(doc.into_iter().filter(|(name, _)| kept(name)).collect());
            }
        }
        Ok(None)
    }
}

/// Whether the process has the memory for a copy of `docs`. If not, the
/// command is refused for it, whatever it goes on to answer.
fn held_again(docs: &[Document]) -> bool {
    let bytes = docs.iter().map(secantus_core::memlimit::bson_len).sum();
    secantus_core::deadline::check_memory_for(bytes).is_ok()
}

fn target(ctx: &CommandContext, coll: &str) -> Result<Target, CommandError> {
    target_in(ctx.storage()?, &ctx.db_name, coll)
}

fn target_in(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
) -> Result<Target, CommandError> {
    let exists = crate::stats_admin::has_stats(storage, db, coll);
    // The multikey paths from the store's own record of them, as a find's
    // planner reads them.
    let catalog = if exists {
        catalog(storage, db, coll, None).map_err(command_error)?
    } else {
        vec![]
    };
    Ok(Target {
        exists,
        docs: std::cell::OnceCell::new(),
        reads: None,
        ids: std::cell::OnceCell::new(),
        catalog,
        db: db.to_string(),
        coll: coll.to_string(),
    })
}

/// The planner's view of a collection's indexes, read from the store.
pub(crate) fn catalog_of_collection(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
) -> Result<Vec<Arc<IndexInfo>>, crate::storage::StorageError> {
    catalog(storage, db, coll, None)
}

/// What the planner knows about each index of a collection. The multikey
/// paths are read from `docs` when the caller holds the whole collection,
/// and from the store's own record of them when it does not.
fn catalog(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    docs: Option<&[Document]>,
) -> Result<Vec<Arc<IndexInfo>>, crate::storage::StorageError> {
    let mut catalog = Vec::new();
    // Without the documents, the store's one read of specs and paths.
    let listed: Vec<(Document, Option<Vec<Vec<String>>>)> = match docs {
        None => storage.planner_indexes(db, coll)?,
        Some(_) => None,
    }
    .map(|list| list.into_iter().map(|(s, p)| (s, Some(p))).collect())
    .map_or_else(
        || {
            storage
                .list_indexes(db, coll)
                .map(|list| list.into_iter().map(|s| (s, None)).collect())
        },
        Ok,
    )?;
    for (spec, stored_paths) in listed {
        let spec = &spec;
        let Ok(key) = spec.get_document("key") else {
            continue;
        };
        // A hidden index is not there as far as the planner is concerned.
        if spec.get_bool("hidden").unwrap_or(false) {
            continue;
        }
        let name = spec.get_str("name").unwrap_or("").to_string();
        let plain = key.values().all(|v| matches!(as_i64(v), Some(1 | -1)))
            && !key.values().any(|v| matches!(v, Bson::String(_)));
        let two_d = key.values().any(|v| v.as_str() == Some("2d"));
        let several_points = two_d
            && storage
                .index_multikey_paths(db, coll, &name)?
                .iter()
                .any(|p| !p.is_empty());
        let multikey_paths = if two_d {
            vec![vec![]; key.len()]
        } else if let Some(mut paths) = stored_paths {
            paths.resize(key.len(), vec![]);
            paths
        } else if !storage.index_is_multikey(db, coll, &name) {
            vec![vec![]; key.len()]
        } else if let Some(docs) = docs {
            // What these documents hold, and what the catalog records: a
            // path outlives the array that made it (RM-055).
            let mut paths = exec::multikey_paths(docs, key);
            let recorded = storage.index_multikey_paths(db, coll, &name)?;
            for (have, more) in paths.iter_mut().zip(recorded) {
                for p in more {
                    if !have.contains(&p) {
                        have.push(p);
                    }
                }
                have.sort();
            }
            paths
        } else {
            let mut paths = storage.index_multikey_paths(db, coll, &name)?;
            paths.resize(key.len(), vec![]);
            paths
        };
        let wildcard = key
            .keys()
            .find(|f| *f == "$**" || f.ends_with(".$**"))
            .map(|field| {
                let projection = secantus_core::wildcard::Projection::new(
                    field,
                    spec.get_document("wildcardProjection").ok(),
                );
                // The arrays the documents hold under it: where its
                // multikey metadata keys are.
                let arrays = match docs {
                    Some(docs) => docs
                        .iter()
                        .flat_map(|d| secantus_core::wildcard::leaves(d, &projection).multikey)
                        .collect(),
                    // What the store records: the paths of its metadata keys.
                    None => multikey_paths.iter().flatten().cloned().collect(),
                };
                Arc::new(node::Wildcard {
                    projection,
                    arrays,
                    path: None,
                    expanded: false,
                    value_at: None,
                })
            });
        let is_wildcard = wildcard.is_some();
        // The `_id` index of a clustered collection is the table itself: a
        // hint names it as the collection was created with.
        let clustered = (name == "_id_")
            .then(|| storage.get_collection_options(db, coll).ok())
            .flatten()
            .and_then(|options| match options.get("clusteredIndex") {
                Some(Bson::Document(c)) => Some(c.get_str("name").unwrap_or("_id_").to_string()),
                Some(_) => Some("_id_".to_string()),
                None => None,
            });
        let text_multikey =
            secantus_core::fts::is_text_key(key) && storage.index_is_multikey(db, coll, &name);
        catalog.push(Arc::new(IndexInfo {
            text: None,
            text_multikey,
            whole_text: secantus_core::fts::TextSpec::parse(key, spec).map(Arc::new),
            clustered,
            wildcard,
            unique: name == "_id_" || spec.get_bool("unique").unwrap_or(false),
            sparse: secantus_core::index_keys::spec_flag(spec, "sparse"),
            partial: spec.get_document("partialFilterExpression").ok().cloned(),
            multikey_paths,
            several_points,
            version: spec.get("v").and_then(as_i64).unwrap_or(2) as i32,
            // The `_id` index of a collection with a default collation
            // carries it, as `listIndexes` shows (RM-376).
            collation: spec
                .get_document("collation")
                .ok()
                .and_then(secantus_core::collation::parse)
                .or_else(|| {
                    (name == "_id_")
                        .then(|| crate::util::default_collation(storage, db, coll))
                        .flatten()
                }),
            // A wildcard index is not read as a plain one: its keys have a
            // `$_path` slot its field does not name.
            plain: plain && !is_wildcard,
            geo: secantus_core::geoindex::GeoIndex::from_spec(spec),
            key: key.clone(),
            name,
        }));
    }
    Ok(catalog)
}

/// The collection `explain` reads whole, for the planner to count over;
/// an error reading it is kept for the caller to return.
struct Held<'a> {
    t: &'a Target,
    storage: &'a dyn crate::storage::Storage,
    collation: Option<&'a Collation>,
    failed: std::cell::RefCell<Option<CommandError>>,
}

impl<'a> Held<'a> {
    fn new(
        t: &'a Target,
        storage: &'a dyn crate::storage::Storage,
        collation: Option<&'a Collation>,
    ) -> Held<'a> {
        Held {
            t,
            storage,
            collation,
            failed: Default::default(),
        }
    }

    /// The error reading the collection, if one was met.
    fn check(&self) -> Result<(), CommandError> {
        match self.failed.borrow_mut().take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl exec::Unheld for Held<'_> {
    fn read(&self, rows: &[usize]) -> Option<Vec<Document>> {
        let ids = self.t.ids.get()?;
        let ids: Option<Vec<_>> = rows.iter().map(|&row| ids.get(row).cloned()).collect();
        let read = self
            .storage
            .records_by_id(&self.t.db, &self.t.coll, &ids?)
            .ok()??;
        decode_docs(read.into_iter().collect::<Option<Vec<_>>>()?).ok()
    }
}

impl plan::Whole for Held<'_> {
    fn docs(&self, _plans: &[&Node], _works: i64) -> Option<plan::Docs<'_>> {
        let docs = match self.t.docs(self.storage) {
            Ok(docs) => docs,
            Err(e) => {
                self.failed.borrow_mut().get_or_insert(e);
                return None;
            }
        };
        Some(plan::Docs {
            whole: Some(self),
            vars: None,
            docs: std::borrow::Cow::Borrowed(docs),
            known: None,
            collation: self.collation,
            reach: None,
            total: Some(docs.len()),
            clustered: exec::is_clustered(self.storage, &self.t.db, &self.t.coll),
        })
    }
}

/// The plan for one command over one collection; `sbe`: the query is a
/// pipeline's front mongod runs in SBE ([`front_runs_in_sbe`]);
/// `no_fields`: and its group reads no field ([`shape_counts_keys`]).
fn plan_for(
    s: &Shape,
    canonical: &Document,
    collation: Option<&Collation>,
    t: &Target,
    ctx: &CommandContext,
    sbe: bool,
    no_fields: bool,
) -> Result<(Node, Vec<plan::Ranked>), CommandError> {
    let ns = format!("{}.{}", ctx.db_name, s.coll);
    if !t.exists {
        let eof = Node::Eof("nonExistentNamespace");
        return Ok((
            match s.kind {
                Kind::Count => Node::Count(Box::new(eof)),
                _ => eof,
            },
            Vec::new(),
        ));
    }
    let storage = ctx.storage()?;
    // Refused before any plan, the express ones included, and before the
    // hint is looked up, as the `find` itself is (RM-823).
    if s.tailable
        && !storage
            .collection_is_capped(&ctx.db_name, &s.coll)
            .map_err(command_error)?
    {
        return Err(err(
            2,
            "BadValue",
            with_canonical(&ns, s, |query| {
                query.query_error("tailable cursor requested on non capped collection")
            }),
        ));
    }
    let implies =
        plan::answered_once(|partial: &Document| storage.query_implies_partial(&s.filter, partial));
    if let Some(refused) =
        crate::util::hint_refusal(storage, &ctx.db_name, &s.coll, s.hint.as_ref())
    {
        return Err(refused.error(|reason| planner_error(&ns, s, reason)));
    }
    let hint = resolve_hint(s.hint.as_ref(), &t.catalog).map_err(|e| {
        if e.code == 2 {
            crate::util::HintRefusal::Unknown.error(|reason| planner_error(&ns, s, reason))
        } else {
            e
        }
    })?;
    // A `$near` no geo index can plan is refused before any plan is made
    // (`explain` reports it as the read does).
    if s.min_max.is_none() {
        if let Ok(Some(found)) = crate::near::find_near(&s.filter) {
            let asked = crate::near::Asked {
                skip: s.skip,
                limit: s.limit,
                sort: s.sort.as_ref(),
                projection: s.projection.as_ref(),
                ..Default::default()
            };
            let hinted = geo::check_near_hint(
                storage,
                &ctx.db_name,
                &s.coll,
                s.hint.as_ref(),
                &found,
                |why| found.unplannable(&ctx.db_name, &s.coll, asked, why),
            )
            .map_err(crate::util::command_error)?;
            found
                .refuse_unplannable(
                    storage,
                    &ctx.db_name,
                    &s.coll,
                    asked,
                    hinted.is_some(),
                    collation,
                )
                .map_err(crate::util::command_error)?;
        }
    }
    // A hint to a wildcard index no predicate bounds is refused.
    if let (Hint::Index(name), None) = (&hint, s.min_max) {
        if let Some(why) = plan::wildcard_hint_refusal(canonical, name, &t.catalog, &implies) {
            return Err(err(
                291,
                "NoQueryExecutionPlans",
                planner_error(&ns, s, why.message()),
            ));
        }
    }
    if let Some(which) = s.min_max {
        let Hint::Index(name) = &hint else {
            return Err(err(
                291,
                "NoQueryExecutionPlans",
                format!(
                    "error processing query: ns={ns}Tree: $and\nSort: {{}}\nProj: {{}}\n planner \
                     returned error :: caused by :: When using min()/max() a hint of which index \
                     to use must be provided"
                ),
            ));
        };
        let index = t.catalog.iter().find(|ix| &ix.name == name);
        let given = s.options.get_document(which).ok();
        let fits = match (index, given) {
            (Some(ix), Some(g)) => ix.key.keys().eq(g.keys()),
            _ => true,
        };
        if !fits {
            return Err(err(
                51174,
                "Location51174",
                format!(
                    "error processing query: ns={ns}Tree: $and\nSort: {{}}\nProj: {{}}\n planner \
                     returned error :: caused by :: The index chosen is not compatible with min/max"
                ),
            ));
        }
    }
    let held = Held::new(t, ctx.storage()?, collation);
    let vars = crate::util::command_let_vars(s.options.get("let"), ctx);
    let ask = order::Ask {
        db: &ctx.db_name,
        coll: &s.coll,
        filter: &s.filter,
        sort: s.sort.as_ref(),
        hint: None,
        collation,
        vars: &vars,
        limit: 0,
        asked: Default::default(),
    };
    let mut q = Query {
        canonical,
        sort: s.sort.as_ref(),
        projection: s.projection.as_ref(),
        skip: s.skip,
        limit: s.limit,
        spent: s.spent,
        hint,
        collation,
        min_max: s.min_max.is_some(),
        // `min` / `max` of a hinted clustered key bound its scan by `_id`.
        clustered_ends: s.min_max.map(|_| {
            let end = |f: &str| s.options.get_document(f).ok().and_then(|d| d.get("_id"));
            (end("min"), end("max"))
        }),
        return_key: s.return_key,
        show_record_id: s.show_record_id,
        batch_size: s.batch_size.is_some(),
        keys_only: false,
        no_fields,
        projected: s.kind == Kind::Find && s.projection.as_ref().is_some_and(|p| !p.is_empty()),
        read_behind: s.metadata_read_behind(),
        wanted: None,
        sbe,
        implies: &implies,
        oplog: plan::OplogRead::of(&ctx.db_name, &s.coll, s.tailable),
        trial: None,
    };
    // A trial that runs the filters itself reads only what its plans reach,
    // as mongod's does (RM-610); otherwise the whole collection.
    let reaching = (s.hint.is_none() && s.min_max.is_none())
        .then(|| order::Reaching::new(storage, &ask, &q, &t.catalog, canonical, &held))
        .flatten();
    let trial = plan::Trial {
        total: None,
        matched: None,
        whole: match &reaching {
            Some(r) => r as &dyn plan::Whole,
            None => &held,
        },
        ranked: Default::default(),
        cache: None,
        cached_ran: Default::default(),
        failure: plan::Failure::watching(order::can_fail(&s.filter) && reaching.is_some()),
    };
    q.trial = Some(&trial);
    let node = match &s.kind {
        Kind::Find => plan::plan(&q, &t.catalog),
        Kind::Count => plan::count(&q, &t.catalog),
        Kind::Distinct(key) => plan::distinct(&q, &t.catalog, key, !s.filter.is_empty()),
        Kind::Update {
            upsert, returns, ..
        } => plan::write(
            &q,
            &t.catalog,
            false,
            false,
            *upsert,
            *returns,
            plan::id_in(&s.filter, canonical),
        ),
        Kind::Delete { multi, returns } => {
            let batched = *multi
                && ctx
                    .storage()?
                    .batches_deletes(&ctx.db_name, &s.coll)
                    .map_err(crate::util::command_error)?;
            plan::write(
                &q,
                &t.catalog,
                true,
                batched,
                false,
                *returns,
                plan::id_in(&s.filter, canonical),
            )
        }
    };
    held.check()?;
    trial.failure.check().map_err(command_error)?;
    if let Some(why) = plan::text_refusal(&q, &node) {
        return Err(err(
            291,
            "NoQueryExecutionPlans",
            planner_error(&ns, s, why),
        ));
    }
    let mut ranked = std::mem::take(&mut *trial.ranked.borrow_mut());
    // A later stage reading each document's sort key, with no sort of the
    // query's own to keep one, has the query compute it (RM-428).
    if matches!(s.kind, Kind::Find)
        && s.sort.as_ref().is_none_or(Document::is_empty)
        && deps::reads_sort_key(
            &s.rest
                .iter()
                .cloned()
                .map(Bson::Document)
                .collect::<Vec<_>>(),
        )
    {
        for r in &mut ranked {
            r.plan = sort_key_generator(
                std::mem::replace(&mut r.plan, Node::FastCount),
                Some(&mut r.stats),
            );
        }
        return Ok((sort_key_generator(node, None), ranked));
    }
    Ok((node, ranked))
}

/// `plan` with a SORT_KEY_GENERATOR under its paging and projection, as
/// `analyzeDataAccess` places one (measured 8.2.11: `SORT_KEY_GENERATOR <-
/// COLLSCAN`), and `stats` given the stage's level, which passes its
/// input's documents on.
pub(super) fn sort_key_generator(plan: Node, stats: Option<&mut Stats>) -> Node {
    match plan {
        Node::Limit(n, input) => Node::Limit(
            n,
            Box::new(sort_key_generator(
                *input,
                stats.and_then(|s| s.children.first_mut()),
            )),
        ),
        Node::Skip(n, input) => Node::Skip(
            n,
            Box::new(sort_key_generator(
                *input,
                stats.and_then(|s| s.children.first_mut()),
            )),
        ),
        Node::Subplan(input) => Node::Subplan(Box::new(sort_key_generator(
            *input,
            stats.and_then(|s| s.children.first_mut()),
        ))),
        Node::Projection { name, spec, input } => Node::Projection {
            name,
            spec,
            input: Box::new(sort_key_generator(
                *input,
                stats.and_then(|s| s.children.first_mut()),
            )),
        },
        other => {
            if let Some(st) = stats {
                let inner = std::mem::take(st);
                *st = Stats {
                    n_returned: inner.n_returned,
                    work: inner.work.map(|w| node::WorkCounts {
                        seeks: 0,
                        dups_tested: 0,
                        dups_dropped: 0,
                        ..w
                    }),
                    children: vec![inner],
                    ..Stats::default()
                };
            }
            Node::SortKeyGenerator(Box::new(other))
        }
    }
}

/// The plan cache as `explain` reports it for the query `s` plans: the
/// key's hashes, and the active entry's plan when there is one. mongod's
/// explain neither runs a cached plan nor writes the cache; it only says
/// which plan is the cached one (`isCached`).
struct CacheView {
    key: cache_key::CacheKey,
    /// The active entry's solution (`plan::solution`).
    active: Option<String>,
}

impl CacheView {
    fn cached(&self, node: &Node) -> bool {
        self.active.as_deref() == Some(plan::solution(node).as_str())
    }
}

fn cache_view(
    storage: &dyn crate::storage::Storage,
    db: &str,
    s: &Shape,
    canonical: &Document,
    collation: Option<&Collation>,
    pipeline: &[Document],
) -> Option<CacheView> {
    let key = cache_key_of(storage, db, s, canonical, collation, pipeline)?;
    let active = plan_cache::place_of(storage, db, &s.coll)
        .ok()
        .flatten()
        .and_then(|place| plan_cache::get(&place, &key))
        .filter(|e| e.active)
        .map(|e| e.solution);
    Some(CacheView { key, active })
}

/// The front of `pipeline` over `coll` is about to be planned without being
/// read (an `aggregate` with `batchSize: 0` whose `$group` mongod's
/// slot-based engine runs): its checks are those of the plan cache's active
/// entry when it has one, else of every candidate (measured 8.2.11,
/// 2027-01-01).
pub(crate) fn front_planned_unread(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&Collation>,
) {
    let stages: Vec<Document> = pipeline
        .iter()
        .map_while(|s| s.as_document().cloned())
        .collect();
    let Ok(mut s) = shape::find(coll, &doc! { "find": coll }) else {
        return;
    };
    shape::absorb(&mut s, &stages);
    if s.filter.is_empty() {
        return;
    }
    let canonical = parsed::parsed_query_under(&s.filter, collation);
    let unhinted = hint.is_none_or(|h| h.as_document().is_some_and(|d| d.is_empty()));
    let cached = unhinted
        && cache_view(storage, db, &s, &canonical, collation, &stages)
            .is_some_and(|v| v.active.is_some());
    if cached {
        plan_is_cached();
    } else {
        plan_untried();
    }
}

/// The plan cache key of the query `s` plans, made from the catalog alone:
/// nothing of the cache is read, and nothing written (a collection's cache
/// is reached through its UUID, which a read must not mint).
fn cache_key_of(
    storage: &dyn crate::storage::Storage,
    db: &str,
    s: &Shape,
    canonical: &Document,
    collation: Option<&Collation>,
    pipeline: &[Document],
) -> Option<cache_key::CacheKey> {
    let full = catalog(storage, db, &s.coll, None).ok()?;
    let implies =
        plan::answered_once(|partial: &Document| storage.query_implies_partial(&s.filter, partial));
    let sbe = front_runs_in_sbe(storage, db, s, collation, pipeline);
    let group = s.distinct_group.as_ref();
    let (projection, distinct) = match &s.kind {
        // A `$group` read by a DISTINCT_SCAN is keyed with the fields it
        // reads and its key (RM-697).
        Kind::Find if group.is_some() => (
            group.map(|g| &g.projection),
            group.map(|g| g.field.as_str()),
        ),
        Kind::Find => (s.projection.as_ref(), None),
        // A `distinct` SBE runs is keyed as the `find` of its query
        // (measured 8.2.11, 2026-11-14: `eqx||||fs`; RM-542).
        Kind::Distinct(_) if sbe => (None, None),
        Kind::Distinct(key) => (None, Some(key.as_str())),
        _ => (None, None),
    };
    let sort = match group {
        Some(g) => g.sort.as_ref(),
        None => s.sort.as_ref(),
    };
    let parts = cache_key::Parts {
        sort: sort.filter(|d| !d.is_empty()),
        projection,
        collation,
        distinct,
        distinct_backward: group.is_some_and(|g| g.last),
        sbe,
        subplanner: false,
    };
    let ix = cache_key::Indexability {
        catalog: &full,
        collation,
        implies: &implies,
    };
    cache_key::key_for(canonical, &parts, &ix)
}

/// Whether the query `s` plans is the front of a pipeline whose `$group` or
/// `$lookup` mongod pushes into its query: it runs in SBE, planned by the
/// classic planner and cached as such (`s`).
fn front_runs_in_sbe(
    storage: &dyn crate::storage::Storage,
    db: &str,
    s: &Shape,
    collation: Option<&Collation>,
    pipeline: &[Document],
) -> bool {
    // An `aggregate` (or a view's read) with no stages is still a pipeline.
    if pipeline.is_empty() && !s.pipeline {
        return (plain_find(s) || plain_distinct(s))
            && find_runs_in_sbe(
                storage,
                db,
                &s.coll,
                &s.filter,
                s.projection.as_ref(),
                s.skip,
                s.hint.as_ref(),
                collation,
            );
    }
    let stages: Vec<Bson> = pipeline.iter().cloned().map(Bson::Document).collect();
    let hoisted = hoist::hoist_matches(&stages);
    sbe_pushdown(storage, db, &s.coll, &hoisted, s.hint.as_ref(), collation).is_some()
}

/// A `find` command of a collection, not a view's pipeline.
fn plain_find(s: &Shape) -> bool {
    matches!(s.kind, Kind::Find) && !s.pipeline
}

/// A `distinct` command of a collection, not a view's pipeline: under
/// `queryFramework: "sbe"` mongod runs its query in SBE as a `find`'s
/// (RM-542).
fn plain_distinct(s: &Shape) -> bool {
    matches!(s.kind, Kind::Distinct(_)) && !s.pipeline
}

/// The plan cache key mongod builds for the query `s` plans, as a `Slow
/// query` line prints it: `(planCacheShapeHash, planCacheKey)` in hex.
pub(crate) fn cache_hashes(
    storage: &dyn crate::storage::Storage,
    db: &str,
    s: &Shape,
    collation: Option<&Collation>,
    pipeline: &[Document],
) -> Option<(String, String)> {
    let canonical = parsed::parsed_query_under(&s.filter, collation);
    let key = cache_key_of(storage, db, s, &canonical, collation, pipeline)?;
    Some((cache_key::hex(key.shape_hash), cache_key::hex(key.key_hash)))
}

fn query_planner(
    ns: &str,
    s: &Shape,
    canonical: &Document,
    collation: Option<&Collation>,
    plan: &Node,
    cache: Option<&CacheView>,
) -> Document {
    let mut out = doc! { "namespace": ns };
    // Plans made without parsing the query say nothing about it.
    let unparsed = |n: &Node| matches!(n, Node::Eof("nonExistentNamespace") | Node::IdHack(_));
    let fast_count = match plan {
        Node::FastCount | Node::ExpressWrite { .. } => true,
        Node::Count(input) => matches!(**input, Node::Eof("nonExistentNamespace")),
        Node::Update(input) => unparsed(input),
        Node::Eof("nonExistentNamespace") => {
            matches!(s.kind, Kind::Update { .. } | Kind::Delete { .. })
        }
        _ => false,
    };
    if !fast_count {
        out.insert("parsedQuery", crate::text::shown(canonical));
        if let Some(c) = collation {
            out.insert("collation", c.spec().clone());
        }
        if let Some(settings) = crate::query_settings::active() {
            out.insert("querySettings", (*settings).clone());
        }
        out.insert("indexFilterSet", false);
        // The plan cache key, wherever mongod built one: not for a
        // collection that does not exist.
        let missing = |n: &Node| matches!(n, Node::Eof("nonExistentNamespace"));
        let nothing = match plan {
            Node::Count(input) | Node::Update(input) => missing(input),
            Node::Delete { input, .. } => missing(input),
            other => missing(other),
        };
        if let (false, Some(c)) = (nothing, cache) {
            let shape = cache_key::hex(c.key.shape_hash);
            out.insert("queryHash", shape.clone());
            out.insert("planCacheShapeHash", shape);
            out.insert("planCacheKey", cache_key::hex(c.key.key_hash));
        }
    }
    // mongod 8.2.11 times the planning of every explained query here
    // (0 on a small collection), a fast count and a missing collection
    // included.
    out.insert("optimizationTimeMillis", 0_i32);
    if s.optimized_pipeline && !union::nested() {
        out.insert("optimizedPipeline", true);
    }
    out.insert("maxIndexedOrSolutionsReached", false);
    out.insert("maxIndexedAndSolutionsReached", false);
    out.insert("maxScansToExplodeReached", false);
    out.insert("prunedSimilarIndexes", false);
    let mut winning = doc! { "isCached": cache.is_some_and(|c| c.cached(plan)) };
    winning.extend(plan.to_doc(None));
    out.insert("winningPlan", winning);
    out.insert("rejectedPlans", Bson::Array(vec![]));
    out
}

/// A `$group` mongod answers from a DISTINCT_SCAN (`$groupByDistinctScan`),
/// planned over the documents `t` holds.
fn distinct_group(
    s: &Shape,
    canonical: &Document,
    collation: Option<&Collation>,
    t: &Target,
    ctx: &CommandContext,
) -> Result<Option<(Shape, Node, Vec<plan::Ranked>)>, CommandError> {
    let whole = Held::new(t, ctx.storage()?, collation);
    let trial = plan::Trial {
        total: None,
        matched: None,
        whole: &whole,
        ranked: Default::default(),
        cache: None,
        cached_ran: Default::default(),
        // Its candidates' filters were tried as they were planned.
        failure: Default::default(),
    };
    let grouped = distinct_group_with(s, collation, &t.catalog, Some(&trial), None, |asked| {
        plan_for(asked, canonical, collation, t, ctx, false, false)
    })?;
    whole.check()?;
    Ok(grouped)
}

/// The read of a pipeline that opens with a `$group` mongod answers from a
/// DISTINCT_SCAN.
pub(crate) struct DistinctGroupRead {
    /// The scan.
    pub plan: Node,
    /// The `$groupByDistinctScan` stage's `newRoot`.
    pub root: Document,
    /// The stages after the group.
    pub rest: Vec<Bson>,
    /// The query the scan reads.
    pub filter: Document,
}

/// mongod's plan cache as the read of a `$group` answered from a
/// DISTINCT_SCAN consults and writes it (RM-989): keyed as `explain`
/// reports it, the entry created from the query, the `$group`'s sort, the
/// fields it reads and its key.
struct GroupCache<'a> {
    hook: &'a dyn plan::CacheHook,
    lookup: plan::Lookup,
    query: &'a Query<'a>,
}

/// Whether mongod looks for a DISTINCT_SCAN to answer the `$group` that
/// follows the query of `pipeline`, as it does when the `$group` is one a
/// scan could answer and some index holds its key (measured 8.2.11,
/// 2026-12-31). It then looks for the query's own plan when none serves.
pub(crate) fn tries_distinct_group(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
) -> bool {
    let stages: Vec<Document> = pipeline
        .iter()
        .map_while(|s| s.as_document().cloned())
        .collect();
    if !stages.iter().any(|st| st.contains_key("$group")) {
        return false;
    }
    let Ok(mut s) = shape::find(coll, &doc! { "find": coll }) else {
        return false;
    };
    shape::absorb(&mut s, &stages);
    let Some((field, _, _, _)) = group_scan_of(&s) else {
        return false;
    };
    catalog(storage, db, coll, None)
        .is_ok_and(|all| all.iter().any(|ix| ix.key.contains_key(&field)))
}

/// [`DistinctGroupRead`] of `pipeline`, planned without its documents.
/// `None`: the pipeline opens with no such `$group`.
pub(crate) fn distinct_group_read(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&Collation>,
) -> Result<Option<DistinctGroupRead>, crate::storage::StorageError> {
    // A sub-pipeline's own entry serves it (`plan_cache::forced_run`).
    let served = plan::take_cache_served();
    let mut cached = false;
    let read = plan::without_checks(|| {
        plan_group_read(storage, db, coll, pipeline, hint, collation, &mut cached)
    })?;
    cached |= served && read.is_some();
    if read.is_none() && !tries_distinct_group(storage, db, coll, pipeline) {
        return Ok(read);
    }
    let stages: Vec<Document> = pipeline
        .iter()
        .map_while(|s| s.as_document().cloned())
        .collect();
    let Ok(mut s) = shape::find(coll, &doc! { "find": coll }) else {
        return Ok(read);
    };
    shape::absorb(&mut s, &stages);
    let catalog = catalog(storage, db, coll, None)?;
    let canonical = parsed::parsed_query_under(&s.filter, collation);
    let implied =
        plan::answered_once(|partial: &Document| storage.query_implies_partial(&s.filter, partial));
    let Ok(hint) = resolve_hint(hint, &catalog) else {
        return Ok(read);
    };
    let q = Query {
        canonical: &canonical,
        sort: None,
        projection: None,
        skip: 0,
        limit: 0,
        spent: false,
        hint,
        collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: false,
        projected: true,
        read_behind: false,
        wanted: None,
        sbe: false,
        implies: &implied,
        oplog: plan::OplogRead::No,
        trial: None,
    };
    let found = match &read {
        Some(r) if cached => plan::GroupScan::Cached(&r.plan),
        Some(_) => plan::GroupScan::Planned,
        None => plan::GroupScan::Refused,
    };
    plan::group_scan_checks(&q, &catalog, found);
    Ok(read)
}

/// [`distinct_group_read`] without its interrupt checks. `cached` is set
/// when the plan cache's active entry gives the plan.
fn plan_group_read(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&Collation>,
    cached: &mut bool,
) -> Result<Option<DistinctGroupRead>, crate::storage::StorageError> {
    let stages: Vec<Document> = pipeline
        .iter()
        .map_while(|s| s.as_document().cloned())
        .collect();
    let Ok(mut s) = shape::find(coll, &doc! { "find": coll }) else {
        return Ok(None);
    };
    s.hint = hint.cloned();
    shape::absorb(&mut s, &stages);
    if !s.rest.first().is_some_and(|st| st.contains_key("$group")) {
        return Ok(None);
    }
    let catalog = catalog(storage, db, coll, None)?;
    let canonical = parsed::parsed_query_under(&s.filter, collation);
    let implied =
        plan::answered_once(|partial: &Document| storage.query_implies_partial(&s.filter, partial));
    let planned = distinct_group_with(&s, collation, &catalog, None, None, |asked| {
        hinted_distinct(asked, &canonical, collation, &catalog, &implied)
    });
    let Ok(Some((mut shape, mut plan, _))) = planned else {
        return Ok(None);
    };
    // Sorted or filtered, the read tries the indexes that serve against
    // each other as `explain` does, through mongod's plan cache (RM-989).
    if let Some(group) = shape
        .distinct_group
        .clone()
        .filter(|_| s.sort.is_some() || !s.filter.is_empty())
    {
        let key = (!order::keeps_no_cache())
            .then(|| cache_key_of(storage, db, &shape, &canonical, collation, &stages))
            .flatten();
        let active = match (&key, plan_cache::place_of(storage, db, coll)?) {
            (Some(key), Some(place)) => plan_cache::get(&place, key)
                .filter(|e| e.active)
                .map(|e| (e.signature, e.works)),
            _ => None,
        };
        if active.is_some() {
            order::note_followed();
            // A hinted query's plan is never the cache's.
            *cached = hint.is_none_or(|h| h.as_document().is_some_and(|d| d.is_empty()));
        }
        let vars = secantus_core::vars::Vars::new();
        let ask = order::Ask {
            db,
            coll,
            filter: &s.filter,
            sort: group.sort.as_ref(),
            hint: None,
            collation,
            vars: &vars,
            limit: 0,
            asked: crate::near::Asked {
                cached: true,
                distinct: Some(&group.field),
                projection: Some(&group.projection),
                ..Default::default()
            },
        };
        let q = Query {
            canonical: &canonical,
            sort: None,
            projection: None,
            skip: 0,
            limit: 0,
            spent: false,
            hint: plan::Hint::None,
            collation,
            min_max: false,
            clustered_ends: None,
            return_key: false,
            show_record_id: false,
            batch_size: false,
            keys_only: false,
            no_fields: false,
            projected: false,
            read_behind: false,
            wanted: None,
            sbe: false,
            implies: &implied,
            oplog: plan::OplogRead::No,
            trial: None,
        };
        let tried = order::with_group_cache(storage, &ask, &canonical, |hook, trial| {
            let cache = key.map(|key| GroupCache {
                hook,
                lookup: plan::Lookup {
                    key,
                    active,
                    branch: false,
                    trusted: false,
                },
                query: &q,
            });
            distinct_group_with(
                &s,
                collation,
                &catalog,
                Some(trial),
                cache.as_ref(),
                |asked| hinted_distinct(asked, &canonical, collation, &catalog, &implied),
            )
        })?;
        match tried {
            Some(Ok(Some((tried_shape, tried_plan, _)))) => {
                shape = tried_shape;
                plan = tried_plan;
            }
            // The trial kept a plan that is no DISTINCT_SCAN.
            Some(Ok(None)) => return Ok(None),
            _ => {}
        }
    }
    let Some(Ok(root)) = shape
        .rest
        .first()
        .map(|st| st.get_document("$groupByDistinctScan"))
    else {
        return Ok(None);
    };
    let Ok(root) = root.get_document("newRoot").cloned() else {
        return Ok(None);
    };
    let rest = shape.rest[1..]
        .iter()
        .cloned()
        .map(Bson::Document)
        .collect();
    drop(implied);
    Ok(Some(DistinctGroupRead {
        plan,
        root,
        rest,
        filter: s.filter,
    }))
}

/// The DISTINCT_SCAN plan of `asked`, planned from the catalog alone, and
/// the plans a trial of it would run.
fn hinted_distinct(
    asked: &Shape,
    canonical: &Document,
    collation: Option<&Collation>,
    catalog: &[Arc<IndexInfo>],
    implied: &dyn Fn(&Document) -> bool,
) -> Result<(Node, Vec<plan::Ranked>), CommandError> {
    let Ok(hint) = resolve_hint(asked.hint.as_ref(), catalog) else {
        return Ok((Node::Eof(""), Vec::new()));
    };
    let q = Query {
        canonical,
        sort: None,
        projection: None,
        skip: 0,
        limit: 0,
        spent: false,
        hint,
        collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: false,
        projected: false,
        read_behind: false,
        wanted: None,
        sbe: false,
        implies: implied,
        oplog: plan::OplogRead::No,
        trial: None,
    };
    let Kind::Distinct(key) = &asked.kind else {
        // A plan the `$group`'s scans are tried against.
        let read = Query {
            sort: asked.sort.as_ref(),
            projection: asked.projection.as_ref(),
            projected: asked.projection.as_ref().is_some_and(|p| !p.is_empty()),
            ..q
        };
        return Ok((plan::plan(&read, catalog), Vec::new()));
    };
    // What a trial would have listed: `distinct_group_with` tries them.
    let choices = plan::distinct_choices(&q, catalog, key)
        .into_iter()
        .map(|plan| plan::Ranked {
            plan,
            score: 0.0,
            stats: Stats::default(),
        })
        .collect();
    Ok((
        plan::distinct(&q, catalog, key, !asked.filter.is_empty()),
        choices,
    ))
}

/// The key of the `$group` that follows `s`'s query, the `newRoot` of the
/// scan that would answer it, the fields it reads and whether it takes the
/// `$last` of each; `None` for a `$group` no DISTINCT_SCAN answers.
fn group_scan_of(s: &Shape) -> Option<(String, Document, Vec<String>, bool)> {
    let path = |v: &Bson| match v {
        Bson::String(p) if p.starts_with('$') && !p.starts_with("$$") => Some(p[1..].to_string()),
        _ => None,
    };
    // A `$project` in front of the `$group` leaves it a `GROUP` of the
    // projected documents, whether or not it keeps `_id` (measured 8.2.11,
    // RM-10084).
    if s.kind != Kind::Find
        || !s.pipeline
        || s.skip != 0
        || s.limit != 0
        || s.projection_stage.is_some()
    {
        return None;
    }
    let Some(Ok(spec)) = s.rest.first().map(|st| st.get_document("$group")) else {
        return None;
    };
    let id = spec.get("_id")?;
    let field = match id {
        Bson::Document(d) if d.len() == 1 => d.values().next().and_then(path),
        other => path(other),
    };
    let field = field?;
    let mut root = doc! { "_id": id.clone() };
    let mut reads = vec![field.clone()];
    let mut last: Option<bool> = None;
    for (name, acc) in spec.iter().filter(|(k, _)| *k != "_id") {
        let (op, arg) = acc.as_document().and_then(|d| d.iter().next())?;
        let is_last = match op.as_str() {
            "$first" => false,
            "$last" => true,
            _ => return None,
        };
        // `$first` beside `$last` is a `$group` of its own.
        if last.is_some_and(|l| l != is_last) {
            return None;
        }
        last = Some(is_last);
        let read = path(arg)?;
        if !reads.contains(&read) {
            reads.push(read);
        }
        root.insert(name.clone(), arg.clone());
    }
    Some((field, root, reads, last.unwrap_or(false)))
}

/// A `$group` mongod answers from a DISTINCT_SCAN (`$groupByDistinctScan`,
/// measured 8.2.11, 2026-10-25): its `_id` one field path (or a document of
/// one), its accumulators all `$first` or all `$last` of field paths, after
/// a query its planner reads from an index led by that field (or by fields
/// the query names before it) and a sort an index led by it gives. Of the indexes that serve, mongod takes the one
/// with the fewest fields that holds every field the `$group` reads, else
/// the one with the fewest fields. The scan goes the way the sort reads the
/// index (forward, unsorted), and the other way for `$last`; it fetches the
/// documents when its index does not hold a field the `$group` reads.
/// Sorted or filtered, mongod instead tries the indexes that serve against
/// each other, which `trial` (the collection, when it is to hand) runs.
/// `plan`: the plan of a shape. `None`: not such a `$group`, or no index
/// serves it.
fn distinct_group_with(
    s: &Shape,
    collation: Option<&Collation>,
    catalog: &[Arc<IndexInfo>],
    trial: Option<&plan::Trial>,
    cache: Option<&GroupCache>,
    plan: impl Fn(&Shape) -> Result<(Node, Vec<plan::Ranked>), CommandError>,
) -> Result<Option<(Shape, Node, Vec<plan::Ranked>)>, CommandError> {
    let Some((field, root, reads, last)) = group_scan_of(s) else {
        return Ok(None);
    };
    // A hint leaves the scan the index it names, and `$natural` leaves it
    // none (measured 8.2.11, 2026-12-31).
    let only = match resolve_hint(s.hint.as_ref(), catalog)? {
        Hint::None => None,
        Hint::Natural(_) => return Ok(None),
        Hint::Index(name) => Some(name),
    };
    let mut group_projection = Document::new();
    for f in &reads {
        group_projection.insert(f.clone(), 1_i32);
    }
    if !reads.iter().any(|r| r == "_id") {
        group_projection.insert("_id", 0_i32);
    }
    let group_key = shape::DistinctGroupKey {
        field: field.clone(),
        sort: s.sort.clone(),
        projection: group_projection,
        last,
    };
    let mut asked = s.clone();
    asked.kind = Kind::Distinct(field.clone());
    asked.sort = None;
    asked.projection = None;
    let planned = plan(&asked)?;
    let scan_of = |node: Node| match node {
        Node::Projection { input, .. } => *input,
        other => other,
    };
    // The query's planner must read it from an index led by the field.
    let Node::DistinctScan(first, _, _) = scan_of(planned.0.clone()) else {
        return Ok(None);
    };
    // Whether `ix` gives the sort: `Some(true)` read backward.
    let sorted_by = |ix: &IndexInfo| -> Option<bool> {
        let Some(sort) = &s.sort else {
            return Some(false);
        };
        let fields = ix.fields();
        let mut flipped = None;
        for (i, (k, v)) in sort.iter().enumerate() {
            let (name, dir) = fields.get(i)?;
            let asked_dir = as_i64(v)?;
            if name != k {
                return None;
            }
            let flip = asked_dir.signum() != dir.signum();
            if *flipped.get_or_insert(flip) != flip {
                return None;
            }
        }
        flipped
    };
    let filter_fields = query_fields(&s.filter);
    // The field leads the index, or follows fields the query names (an
    // equality on `a` and `a_1_b_1` for `b`).
    let serves = |ix: &&Arc<IndexInfo>| {
        let Some(at) = ix.position(&field) else {
            return false;
        };
        let fields = ix.fields();
        ix.plain
            && only.as_ref().is_none_or(|name| *name == ix.name)
            // A sparse index lacks the documents without the field, which are
            // a group (measured 8.2.11, 2026-12-31).
            && !ix.sparse
            && ix.partial.is_none()
            && fields[..at]
                .iter()
                .all(|(f, _)| filter_fields.iter().any(|q| q == f))
            && ix.collation.is_some() == collation.is_some()
            && ix.multikey_paths.get(at).is_none_or(Vec::is_empty)
            && filter_fields.iter().all(|f| ix.position(f).is_some())
            && (at == 0 || s.sort.is_none())
            && sorted_by(ix).is_some()
    };
    let holds = |ix: &IndexInfo| reads.iter().all(|f| ix.position(f).is_some());
    let candidates: Vec<&Arc<IndexInfo>> = catalog.iter().filter(serves).collect();
    fn fewest(list: Vec<&Arc<IndexInfo>>) -> Option<&Arc<IndexInfo>> {
        list.into_iter().fold(None, |best, ix| match best {
            Some(b) if b.key.len() <= ix.key.len() => Some(b),
            _ => Some(ix),
        })
    }
    let serving: Vec<String> = candidates.iter().map(|ix| ix.name.clone()).collect();
    let holding: Vec<&Arc<IndexInfo>> = candidates.iter().copied().filter(|ix| holds(ix)).collect();
    let Some(chosen) = fewest(holding).or_else(|| fewest(candidates)).cloned() else {
        return Ok(None);
    };
    // A scan as the `$group` reads it: through the projection of the
    // fields it needs when its index holds them all, else fetching.
    // `None`: its keys are an array's elements, where `$group` wants the
    // arrays (measured 8.2.11, 2026-10-16: a multikey field is grouped
    // without one).
    let grouped = |node: Node| -> Option<(Node, bool)> {
        let Node::DistinctScan(mut ix, width, scan_fetches) = scan_of(node) else {
            return None;
        };
        if ix
            .index
            .multikey_paths
            .get(width - 1)
            .is_some_and(|p| !p.is_empty())
        {
            return None;
        }
        // A `$group` wants each key once: the scan skips to the next value
        // of the field, which only a scan whose bounds on the fields before
        // it are one point each (an equality, `$in` of one value) can do;
        // over a range or the points of an `$in` the same value comes again
        // under the next prefix, so mongod reads the index as any query
        // and groups in SBE (measured 8.2.11, 2026-12-14).
        if !ix.bounds[..width - 1]
            .iter()
            .all(|b| matches!(b.as_slice(), [i] if i.is_point()))
        {
            return None;
        }
        let fetching = scan_fetches || !holds(&ix.index);
        ix.backward = sorted_by(&ix.index).unwrap_or(false) != last;
        let scan = Node::DistinctScan(ix.clone(), width, fetching);
        if fetching {
            return Some((scan, true));
        }
        let mut spec = Document::new();
        for (k, _) in ix.index.fields() {
            if reads.iter().any(|r| r == k) {
                spec.insert(k, 1_i32);
            }
        }
        if !reads.iter().any(|r| r == "_id") {
            spec.insert("_id", 0_i32);
        }
        Some((
            Node::Projection {
                name: if reads.iter().any(|r| r.contains('.')) {
                    "PROJECTION_DEFAULT"
                } else {
                    "PROJECTION_COVERED"
                },
                spec,
                input: Box::new(scan),
            },
            false,
        ))
    };
    // A plan that is no DISTINCT_SCAN reads through the projection of the
    // fields the `$group` needs.
    let projected = |plan: Node| match (&plan, &s.projection) {
        (Node::Projection { .. }, _) | (_, None) => plan,
        (_, Some(p)) => Node::Projection {
            name: "PROJECTION_SIMPLE",
            spec: p.clone(),
            input: Box::new(plan),
        },
    };
    // Sorted or filtered, mongod plans the read as any query and tries each
    // plan against the others (measured 8.2.11, 2026-11-08): every index
    // that serves the `$group` as a DISTINCT_SCAN in the form the `$group`
    // reads it, beside the plans the query's predicate gives that are none,
    // in the order its planner enumerates them; unsorted and unfiltered,
    // it takes the index above without a trial.
    if let Some(trial) = trial.filter(|_| s.sort.is_some() || !s.filter.is_empty()) {
        let mut plans: Option<Vec<Node>> = Some(Vec::new());
        if planned.1.len() > 1 {
            for r in &planned.1 {
                let tried = match scan_of(r.plan.clone()) {
                    Node::DistinctScan(ix, ..) if serving.contains(&ix.index.name) => {
                        grouped(r.plan.clone()).map(|(n, _)| n)
                    }
                    // An index that does not give the sort is read as any
                    // query reads it, and sorted (measured 8.2.11,
                    // 2027-01-01).
                    read if s.sort.is_some() => match index_read(&read) {
                        Some(name) => {
                            let mut hinted = s.clone();
                            hinted.hint = Some(Bson::String(name.to_string()));
                            Some(plan(&hinted)?.0)
                        }
                        None => None,
                    },
                    Node::DistinctScan(..) => None,
                    _ => Some(projected(r.plan.clone())),
                };
                plans = plans.zip(tried).map(|(mut v, n)| {
                    v.push(n);
                    v
                });
            }
        } else {
            for name in &serving {
                let mut hinted = asked.clone();
                hinted.hint = Some(Bson::String(name.clone()));
                let tried = grouped(plan(&hinted)?.0).map(|(n, _)| n);
                plans = plans.zip(tried).map(|(mut v, n)| {
                    v.push(n);
                    v
                });
            }
        }
        // In the catalog's order, not the query's (measured 8.2.11,
        // 2026-11-08: over `x_1_z_1`, `x_1`, `x_1_w_1`, `x_1_y_1`, `find`
        // tries `x_1` first and the `$group` `x_1_z_1`).
        if let Some(mut plans) = plans.filter(|p| p.len() > 1) {
            plans.sort_by_key(|p| {
                index_read(p)
                    .and_then(|name| catalog.iter().position(|ix| ix.name == name))
                    .unwrap_or(usize::MAX)
            });
            // Another of the query's plans may win: the `$group` then groups
            // what it reads (measured 8.2.11, 2026-12-31).
            let scans_once = |p: &Node| matches!(scan_of(p.clone()), Node::DistinctScan(..));
            let grouped_shape = || {
                let mut shape = s.clone();
                shape.sort = None;
                shape.projection = None;
                shape.rest[0] = doc! { "$groupByDistinctScan": { "newRoot": root.clone() } };
                shape.distinct_group = Some(group_key.clone());
                shape
            };
            // A read consults mongod's plan cache first: an active entry's
            // plan that does no worse than ten times the works it was
            // cached with runs in place of the trial (RM-989).
            if let Some(c) = cache {
                if let Some((sig, works)) = &c.lookup.active {
                    if let Some(at) = plans.iter().position(|p| plan::signature(p) == *sig) {
                        if plan::group_cached_fits(&plans[at], trial, *works) {
                            trial.cached_ran.set(true);
                            c.hook.chose(&c.lookup, sig.clone());
                            return Ok(scans_once(&plans[at])
                                .then(|| (grouped_shape(), plans[at].clone(), Vec::new())));
                        }
                        c.hook.deactivate(&c.lookup.key);
                    }
                }
            }
            if let Some((at, works)) = plan::pick_for_group(plans.clone(), trial) {
                // The trial's winner is cached, whatever happens.
                if let Some(c) = cache {
                    let held = trial.ranked.borrow();
                    let d = plan::Decision {
                        ranked: held.iter().map(|r| (&r.plan, r.score, &r.stats)).collect(),
                        works,
                    };
                    c.hook
                        .store(&c.lookup, c.query, &d, plan::CacheMode::Always);
                    c.hook.chose(&c.lookup, plan::signature(&plans[at]));
                }
                let mut ranked = std::mem::take(&mut *trial.ranked.borrow_mut());
                // The winner is saved once as the trial ends, as the plans
                // it beat are (measured 8.2.11: `saveState` 1 on each of its
                // stages, where a query's winner has 0).
                if let Some(winner) = ranked.first_mut() {
                    set_aside(&mut winner.stats);
                }
                return Ok(
                    scans_once(&plans[at]).then(|| (grouped_shape(), plans[at].clone(), ranked))
                );
            }
        }
    }
    let (node, ranked) = if chosen.name == first.index.name {
        planned
    } else {
        let mut hinted = asked.clone();
        hinted.hint = Some(Bson::String(chosen.name.clone()));
        plan(&hinted)?
    };
    let Some((plan, fetching)) = grouped(node) else {
        return Ok(None);
    };
    let mut ranked: Vec<plan::Ranked> = ranked
        .into_iter()
        .map(|mut r| {
            if !matches!(r.plan, Node::Projection { .. }) && s.projection.is_some() {
                r.plan = projected(r.plan);
                r.stats = Stats {
                    n_returned: r.stats.n_returned,
                    children: vec![r.stats],
                    ..Stats::default()
                };
            }
            r
        })
        .collect();
    if let Some(winner) = ranked.first_mut() {
        winner.plan = plan.clone();
        if fetching {
            if let Some(scan) = winner.stats.children.first().cloned() {
                winner.stats = scan;
            }
        }
    }
    let mut shape = s.clone();
    shape.sort = None;
    shape.projection = None;
    shape.rest[0] = doc! { "$groupByDistinctScan": { "newRoot": root } };
    shape.distinct_group = Some(group_key);
    Ok(Some((shape, plan, ranked)))
}

/// The index a plan of one index scan reads.
fn index_read(node: &Node) -> Option<&str> {
    match node {
        Node::IxScan(ix) | Node::DistinctScan(ix, ..) => Some(&ix.index.name),
        Node::Fetch { input, .. } | Node::Projection { input, .. } => index_read(input),
        _ => None,
    }
}

/// The fields a query's clauses name, under `$and` / `$or` / `$nor` too.
fn query_fields(filter: &Document) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (k, v) in filter {
        match (k.as_str(), v) {
            ("$and" | "$or" | "$nor", Bson::Array(items)) => {
                for f in items
                    .iter()
                    .filter_map(Bson::as_document)
                    .flat_map(query_fields)
                {
                    if !out.contains(&f) {
                        out.push(f);
                    }
                }
            }
            (k, _) if !k.starts_with('$') && !out.iter().any(|f| f == k) => out.push(k.to_string()),
            _ => {}
        }
    }
    out
}

/// A tailable scan is never at its end, as a document may yet follow the
/// last (`CollectionScan::isEOF`), nor is a stage above it but a LIMIT that
/// returned all it may. A plan of no scan (EOF) ends as any other does.
fn never_at_end(node: &Node, st: &mut Stats) {
    if !scans_collection(node) {
        return;
    }
    if let Some(w) = st.work.as_mut() {
        w.eof = matches!(node, Node::Limit(n, _) if st.n_returned >= *n);
    }
    if let (
        Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::Projection { input, .. }
        | Node::ReturnKey(input)
        | Node::SortKeyGenerator(input),
        Some(child),
    ) = (node, st.children.first_mut())
    {
        never_at_end(input, child);
    }
}

/// A rejected plan's stages, saved once more as the trial ends.
fn set_aside(st: &mut Stats) {
    if let Some(w) = st.work.as_mut() {
        w.saved += 1;
    }
    for c in st.children.iter_mut() {
        set_aside(c);
    }
}

/// Run `plan` over the oplog, through the stages a read of it runs, for
/// what each counted. Every other collection is read whole and its plan
/// replayed over it; the oplog may hold gigabytes, of which its plan may
/// read one entry (RM-1048). `in_cursor`: stages follow the plan's cursor,
/// and stopped pulling at `pulled`.
fn run_oplog(
    storage: &dyn crate::storage::Storage,
    db: &str,
    s: &Shape,
    plan: &Node,
    collation: Option<&Collation>,
    in_cursor: bool,
    pulled: Option<i64>,
) -> Result<Option<Stats>, CommandError> {
    if matches!(plan, Node::FastCount) {
        let total = storage
            .collection_sizes(db, &s.coll)
            .map_err(command_error)?
            .records;
        return Ok(Some(exec::fast_count_run(total, s.skip, s.limit)));
    }
    let _active = secantus_core::collation::activate(collation);
    let vars = crate::util::checked_let_vars(s.options.get("let"))?;
    let opts = stream::Options {
        collation,
        ..Default::default()
    };
    let read = match plan {
        Node::Count(input) => input.as_ref(),
        other => other,
    };
    let open = || stream::Stream::of_count(read, db, &s.coll, &s.filter, &vars, &opts);
    let failed = |e| crate::util::read_exec_error(e, "explain", &format!("{db}.{}", s.coll));
    let Some(mut run) = open().map_err(failed)? else {
        return Ok(None);
    };
    if let Node::Count(_) = plan {
        let (n, _, _) = run.count(storage, s.skip, s.limit).map_err(failed)?;
        return Ok(run.count_run(plan, n));
    }
    let returned = run.run(storage, None).map_err(failed)? as i64;
    let mut yields = stream::Yields::default();
    if in_cursor {
        // As `cursor_yields`: the cursor loaded only the batches that
        // reached where the stages after it stopped pulling.
        let demand = pulled.filter(|p| *p < returned);
        if let Some(p) = demand {
            let (loaded, _, short) = sbe::batches(returned, Some(p));
            if !short {
                if let Some(mut stopped) = open().map_err(failed)? {
                    stopped
                        .run(storage, Some(loaded.max(0) as usize))
                        .map_err(failed)?;
                    run = stopped;
                }
            }
        }
        let (_, loads, _) = sbe::batches(returned, demand);
        yields = stream::Yields {
            saved: loads + 1,
            restored: loads,
        };
    }
    let Some(report) = run.report_with(plan, yields) else {
        return Ok(None);
    };
    let mut stats = report.stats;
    if s.tailable && !run.passed_end() {
        never_at_end(plan, &mut stats);
    }
    Ok(Some(stats))
}

/// A `$cursor`'s plan, saved when the cursor is prepared and after each
/// batch it loads, restored before each (`DocumentSourceCursor::loadBatch`).
/// Where the stages after the cursor stopped pulling at `pulled`, the
/// cursor loaded only the batches that reached it, and its plan stopped
/// there: the run is replayed to that point (RM-692). Where the plan holds
/// a stage that replay does not step, its work counts are left out.
fn cursor_yields(
    run: &mut Stats,
    pulled: Option<i64>,
    plan: &Node,
    env: &exec::Env,
    tried_works: i64,
) {
    let demand = pulled.filter(|p| *p < run.n_returned);
    if let Some(p) = demand {
        // A batch that came back short ran the plan to its end, as `run` did.
        let (loaded, _, short) = sbe::batches(run.n_returned, Some(p));
        if !short {
            match trial::worked_until(plan, env, loaded, tried_works) {
                Some(stopped) => *run = stopped,
                None => {
                    strip_work(run);
                    return;
                }
            }
        }
    }
    let (_, loads, _) = sbe::batches(run.n_returned, demand);
    stream::yielded(
        run,
        stream::Yields {
            saved: loads + 1,
            restored: loads,
        },
    );
}

fn strip_work(stats: &mut Stats) {
    stats.work = None;
    for c in &mut stats.children {
        strip_work(c);
    }
}

/// Raise each counter of `run` to what `trial` counted in the same stage.
fn at_least(run: &mut Stats, trial: &Stats) {
    run.n_returned = run.n_returned.max(trial.n_returned);
    run.keys = run.keys.max(trial.keys);
    run.docs = run.docs.max(trial.docs);
    if run.children.len() == trial.children.len() {
        for (r, t) in run.children.iter_mut().zip(&trial.children) {
            at_least(r, t);
        }
    }
}

/// The plans mongod tried, as `explain` lists them (the winner first): each
/// under the stages the command puts on top, with its score and what its
/// stages counted during the trial, which never works the command's own.
fn tried_plans(s: &Shape, plan: &Node, ranked: &[plan::Ranked]) -> Vec<(Node, f64, Stats)> {
    ranked
        .iter()
        .map(|r| {
            let (node, stats) = under_command(s, plan, r);
            (node, r.score, stats)
        })
        .collect()
}

/// `r` under the command's stages in `plan`: a COUNT, UPDATE or DELETE, and
/// a findAndModify's projection over it. A plan without one is `r`'s alone.
///
/// No work has reached those stages, but each is asked whether it is at its
/// end, which it is where the trial ended its read and left it nothing to
/// hand over. An upsert still has its insert to do, and a BATCHED_DELETE
/// does not ask its input (measured 8.2.11, 2026-12-01).
fn under_command(s: &Shape, plan: &Node, r: &plan::Ranked) -> (Node, Stats) {
    let ended = r.stats.n_returned == 0
        && r.stats.work.is_some_and(|w| w.eof)
        && !matches!(s.kind, Kind::Update { upsert: true, .. })
        && !matches!(plan, Node::Delete { batched: true, .. });
    let on_top = |extra: Document, input: Stats| Stats {
        extra,
        children: vec![input],
        work: Some(node::WorkCounts {
            eof: ended,
            ..node::WorkCounts::default()
        }),
        ..Stats::default()
    };
    let read = || Box::new(r.plan.clone());
    match plan {
        Node::Projection { name, spec, input } if command_levels(plan) > 0 => {
            let (inner, stats) = under_command(s, input, r);
            let node = Node::Projection {
                name,
                spec: spec.clone(),
                input: Box::new(inner),
            };
            (node, on_top(Document::new(), stats))
        }
        Node::Count(_) => (
            Node::Count(read()),
            on_top(
                doc! { "nCounted": 0_i32, "nSkipped": 0_i32 },
                r.stats.clone(),
            ),
        ),
        Node::Update(_) => (
            Node::Update(read()),
            on_top(
                doc! { "nMatched": 0_i32, "nWouldModify": 0_i32, "nWouldUpsert": 0_i32 },
                r.stats.clone(),
            ),
        ),
        Node::Delete { batched, .. } => (
            Node::Delete {
                batched: *batched,
                input: read(),
            },
            on_top(doc! { "nWouldDelete": 0_i32 }, r.stats.clone()),
        ),
        _ => (r.plan.clone(), r.stats.clone()),
    }
}

/// How many stages at the top of `plan` are the command's own.
fn command_levels(plan: &Node) -> usize {
    match plan {
        Node::Count(_) | Node::Update(_) | Node::Delete { .. } => 1,
        Node::Projection { input, .. } => match command_levels(input) {
            0 => 0,
            n => n + 1,
        },
        _ => 0,
    }
}

/// What a plan the trial rejected reports, `st` being its trial's counts:
/// its top `levels` stages are the command's, one object every plan shares,
/// which show the counts of `run`; those below were saved once more when the
/// plan was set aside.
/// `saved`: whether the plan was set aside at all (see `all_plans_entries`).
fn rejected_stats(st: &mut Stats, run: &Stats, levels: usize, saved: bool) {
    if levels == 0 {
        if saved {
            set_aside(st);
        }
        return;
    }
    st.n_returned = run.n_returned;
    st.extra = run.extra.clone();
    st.work = run.work;
    if let (Some(s), Some(r)) = (st.children.first_mut(), run.children.first()) {
        rejected_stats(s, r, levels - 1, saved);
    }
}

/// mongod builds an executed explain's `winningPlan` from the stages that
/// ran, so a GEO_NEAR stage lists there the FETCH over IXSCAN of each ring
/// it searched (one ring as its `inputStage`), without their counts
/// (measured 8.2.11, RM-780); the
/// `queryPlanner` verbosity, which runs nothing, lists none.
fn near_stages_into_plan(planner: &mut Document, executed: &Document) {
    fn walk(plan: &mut Document, ran: &Document) {
        let near = matches!(
            plan.get_str("stage"),
            Ok("GEO_NEAR_2D" | "GEO_NEAR_2DSPHERE")
        );
        if near && ran.get_str("stage") == plan.get_str("stage") {
            if let Ok(rings) = ran.get_array("inputStages") {
                let listed: Vec<Bson> = rings
                    .iter()
                    .filter_map(Bson::as_document)
                    .map(|r| Bson::Document(without_counts(r)))
                    .collect();
                plan.insert("inputStages", listed);
            } else if let Ok(ring) = ran.get_document("inputStage") {
                plan.insert("inputStage", without_counts(ring));
            }
            return;
        }
        if let (Ok(p), Ok(r)) = (
            plan.get_document_mut("inputStage"),
            ran.get_document("inputStage"),
        ) {
            walk(p, r);
        }
        if let (Ok(ps), Ok(rs)) = (
            plan.get_array_mut("inputStages"),
            ran.get_array("inputStages"),
        ) {
            for (p, r) in ps.iter_mut().zip(rs) {
                if let (Bson::Document(p), Bson::Document(r)) = (p, r) {
                    walk(p, r);
                }
            }
        }
    }
    fn without_counts(stage: &Document) -> Document {
        const COUNTS: [&str; 15] = [
            "nReturned",
            "executionTimeMillisEstimate",
            "works",
            "advanced",
            "needTime",
            "needYield",
            "saveState",
            "restoreState",
            "isEOF",
            "keysExamined",
            "seeks",
            "dupsTested",
            "dupsDropped",
            "docsExamined",
            "alreadyHasObj",
        ];
        let mut out = Document::new();
        for (k, v) in stage {
            if COUNTS.contains(&k.as_str()) {
                continue;
            }
            let v = match v {
                Bson::Document(d) if k == "inputStage" => Bson::Document(without_counts(d)),
                other => other.clone(),
            };
            out.insert(k.clone(), v);
        }
        out
    }
    if let (Ok(plan), Ok(ran)) = (
        planner.get_document_mut("winningPlan"),
        executed.get_document("executionStages"),
    ) {
        walk(plan, ran);
    }
}

fn execution_stats(
    plan: &Node,
    stats: &Stats,
    verbosity: Verbosity,
    tried: &[(Node, f64, Stats)],
    cache: Option<&CacheView>,
    failure: Option<&(i32, String)>,
) -> Document {
    let cached = |n: &Node| cache.is_some_and(|c| c.cached(n));
    let (keys, docs) = stats.totals();
    let mut stages = doc! { "isCached": cached(plan) };
    stages.extend(plan.to_doc(Some(stats)));
    let mut out = doc! { "executionSuccess": failure.is_none() };
    // mongod 8.2.11 reports a run that failed with its error, and says so
    // again after its totals (RM-898).
    if let Some((code, message)) = failure {
        out.insert("errorMessage", message.as_str());
        out.insert("errorCode", *code);
    }
    out.insert("nReturned", num(stats.n_returned));
    out.insert("executionTimeMillis", 0_i32);
    out.insert("totalKeysExamined", num(keys));
    out.insert("totalDocsExamined", num(docs));
    if failure.is_some() {
        out.insert("failed", true);
    }
    out.insert("executionStages", stages);
    if verbosity == Verbosity::AllPlans {
        let entries = all_plans_entries(tried, stats, &cached);
        out.insert("allPlansExecution", entries);
    }
    out
}

/// `allPlansExecution`: each plan the trial ran, with the counts it had
/// during the trial (`stats`: the winner's run, for a command's stages).
fn all_plans_entries(
    tried: &[(Node, f64, Stats)],
    stats: &Stats,
    cached: &dyn Fn(&Node) -> bool,
) -> Vec<Bson> {
    // A blocking winner that returned nothing in its trial keeps the first
    // plan that does not block as a backup, and then mongod's
    // `MultiPlanStage` sets no plan aside: none is saved (measured 8.2.11,
    // RM-983: `{x: 99}` sorted by `{y: -1}` gives every stage `saveState` 0).
    let backup = tried.first().is_some_and(|(node, _, st)| {
        order::has_sort(node)
            && st.n_returned == 0
            && tried[1..].iter().any(|(n, _, _)| !order::has_sort(n))
    });
    tried
        .iter()
        .enumerate()
        .map(|(at, (node, score, st))| {
            // The winner shows the counts it had during the trial. A plan
            // the trial rejected is saved once more when it is set aside
            // (measured 8.2.11: `saveState` 1 on each of its stages, the
            // winner's 0), but not the command's stages over it.
            let mut st = st.clone();
            if at > 0 {
                rejected_stats(&mut st, stats, command_levels(node), !backup);
            }
            let (keys, docs) = st.totals();
            let mut stages = doc! { "isCached": cached(node) };
            stages.extend(node.to_doc(Some(&st)));
            Bson::Document(doc! {
                "nReturned": num(st.n_returned),
                "executionTimeMillisEstimate": 0_i32,
                "totalKeysExamined": num(keys),
                "totalDocsExamined": num(docs),
                "score": *score,
                "executionStages": stages,
            })
        })
        .collect()
}

fn server_info(ctx: &CommandContext) -> Document {
    let (host, port) = ctx
        .server_address
        .clone()
        .unwrap_or_else(|| ("secantus".to_string(), 0));
    doc! {
        "host": host,
        "port": i32::from(port),
        "version": SERVER_VERSION,
        "gitVersion": "0".repeat(40),
    }
}

/// `serverParameters`. The framework control is the one a query setting
/// chose (RM-418) where the reply is the query's own explain; one with
/// classic `stages` after its `$cursor` reports the server's
/// (`trySbeRestricted`) whatever the setting (`own`: false; measured
/// 8.2.11, 2026-11-10).
pub(crate) fn server_parameters(own: bool) -> Document {
    let control = crate::query_settings::framework().filter(|_| own).map_or(
        "trySbeRestricted",
        crate::query_settings::Framework::control,
    );
    // The memory budgets as `setParameter` left them (RM-211, RM-315).
    let b = secantus_core::memlimit::budgets();
    let int = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
    doc! {
        "internalQueryFacetBufferSizeBytes": 104_857_600_i32,
        "internalQueryFacetMaxOutputDocSizeBytes": int(b.facet),
        "internalLookupStageIntermediateDocumentMaxSizeBytes": int(b.lookup),
        "internalDocumentSourceGroupMaxMemoryBytes": int(b.group),
        "internalQueryMaxBlockingSortMemoryUsageBytes": int(b.sort),
        "internalQueryProhibitBlockingMergeOnMongoS": 0_i32,
        "internalQueryMaxAddToSetBytes": int(b.add_to_set),
        "internalDocumentSourceSetWindowFieldsMaxMemoryBytes": int(b.window_fields),
        "internalQueryFrameworkControl": control,
        "internalQueryPlannerIgnoreIndexWithCollationForRegex": 1_i32,
    }
}

/// `pipeline` as far as stage `i`, run to measure that stage: a `$sort`
/// takes the `$limit` behind it (`extractLimitForPushdown`) and keeps only
/// that many, as in the whole run, or its counters are those of a sort of
/// everything (mongod 8.2.11: 490 bytes for the top two of three
/// `$documents` documents, not 735; RM-516, RM-689).
pub(crate) fn run_through(pipeline: &[Document], i: usize) -> Vec<Document> {
    let mut prefix = pipeline[..=i].to_vec();
    if pipeline[i].contains_key("$sort") {
        let after: Vec<Bson> = pipeline[i + 1..]
            .iter()
            .cloned()
            .map(Bson::Document)
            .collect();
        if let Some(k) = secantus_core::aggregate::limit_for_pushdown(&after) {
            prefix.push(doc! { "$limit": i64::try_from(k).unwrap_or(i64::MAX) });
        }
    }
    prefix
}

/// A blocking stage's memory and spill counters in an explain, as mongod
/// 8.2.11 lists them: a `$sort`'s, a `$group`'s, and a
/// `$_internalSetWindowFields`'s (RM-328).
pub(super) fn spill_fields(stage: &mut Document, spilled: &secantus_core::memlimit::SpillReport) {
    match stage.keys().next().map(String::as_str) {
        Some("$sort") => {
            stage.insert(
                "totalDataSizeSortedBytesEstimate",
                spilled.sort_total_data_size,
            );
            stage.insert("usedDisk", spilled.sort_spills > 0);
            stage.insert("spills", spilled.sort_spills);
            stage.insert(
                "spilledDataStorageSize",
                spilled.sort_spilled_data_storage_size,
            );
        }
        Some("$group") => {
            if let Some(group) = spilled.groups.last() {
                let per: Document = group
                    .max_accumulator_memory
                    .iter()
                    .map(|(k, v)| (k.clone(), Bson::Int64(*v)))
                    .collect();
                stage.insert("maxAccumulatorMemoryUsageBytes", per);
                stage.insert("totalOutputDataSizeBytes", group.total_output_data_size);
            }
            stage.insert("usedDisk", spilled.group_spills > 0);
            stage.insert("spills", spilled.group_spills);
            stage.insert(
                "spilledDataStorageSize",
                spilled.group_spilled_data_storage_size,
            );
            stage.insert("spilledBytes", spilled.group_spilled_bytes);
            stage.insert("spilledRecords", spilled.group_spilled_records);
        }
        Some("$bucketAuto") => {
            stage.insert("usedDisk", spilled.bucket_spills > 0);
            stage.insert("spills", spilled.bucket_spills);
            stage.insert(
                "spilledDataStorageSize",
                spilled.bucket_spilled_data_storage_size,
            );
            stage.insert("spilledBytes", spilled.bucket_spilled_bytes);
            stage.insert("spilledRecords", spilled.bucket_spilled_records);
        }
        // How often mongod's search spills past its budget is not known here:
        // the counts are left out then, not given as none.
        Some("$graphLookup") if spilled.graph_over => {
            stage.insert("usedDisk", true);
        }
        Some("$graphLookup") => {
            stage.insert("usedDisk", false);
            for name in [
                "spills",
                "spilledDataStorageSize",
                "spilledBytes",
                "spilledRecords",
            ] {
                stage.insert(name, 0_i64);
            }
        }
        Some("$_internalSetWindowFields") => {
            let window = spilled.windows.last().cloned().unwrap_or_default();
            // In the order of the functions' names (mongod's map).
            let mut functions = window.max_function_memory.clone();
            functions.sort();
            let per: Document = functions
                .into_iter()
                .map(|(k, v)| (k, Bson::Int64(v)))
                .collect();
            stage.insert("maxFunctionMemoryUsageBytes", per);
            stage.insert("maxTotalMemoryUsageBytes", window.max_total_memory);
            stage.insert("usedDisk", window.spills > 0);
            stage.insert("spills", window.spills);
            stage.insert("spilledDataStorageSize", window.spilled_data_storage_size);
            stage.insert("spilledBytes", window.spilled_bytes);
            stage.insert("spilledRecords", window.spilled_records);
        }
        _ => {}
    }
}

/// A namespace that does not exist: a command is run against it for its
/// argument checks, so nothing in the real collection can fail the run.
pub(crate) const DRY: &str = "explain.dry.run";

thread_local! {
    /// A run of an explained pipeline's stages failed, so the command may.
    static RUN_FAILED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The checks of an explained pipeline are running, over no documents.
    static CHECKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether what runs is the check of an explained pipeline, which reads no
/// document of any collection.
pub(crate) fn checking() -> bool {
    CHECKING.with(std::cell::Cell::get)
}

/// How many documents come out of `pipeline` over `target` (the
/// `aggregate` argument: a collection's name, or `1`).
fn count_through(
    ctx: &mut CommandContext,
    target: &Bson,
    pipeline: &[Document],
    options: &Document,
) -> i64 {
    count_and_spills(ctx, target, pipeline, options).0
}

/// [`count_through`], and what the run spilled (RM-315).
pub(super) fn count_and_spills(
    ctx: &mut CommandContext,
    target: &Bson,
    pipeline: &[Document],
    options: &Document,
) -> (i64, secantus_core::memlimit::SpillReport) {
    let (n, report) =
        secantus_core::memlimit::captured(|| count_inline(ctx, target, pipeline, options));
    (n, report)
}

fn count_inline(
    ctx: &mut CommandContext,
    target: &Bson,
    pipeline: &[Document],
    options: &Document,
) -> i64 {
    let mut n = 0;
    each_through(ctx, target, pipeline, options, |batch| {
        n += batch.len() as i64
    });
    n
}

/// The documents that come out of `pipeline` over `target`, run as
/// [`count_through`] runs it (a `$lookup`'s outer documents, RM-682).
fn documents_through(
    ctx: &mut CommandContext,
    target: &Bson,
    pipeline: &[Document],
    options: &Document,
) -> Vec<Bson> {
    let mut all = Vec::new();
    each_through(ctx, target, pipeline, options, |batch| all.extend(batch));
    all
}

/// [`documents_through`], a batch at a time.
fn each_through(
    ctx: &mut CommandContext,
    target: &Bson,
    pipeline: &[Document],
    options: &Document,
    mut take: impl FnMut(Vec<Bson>),
) {
    // The window's `$sort` runs as the `$sort` it is, a `$match` moved
    // ahead of a `$replaceRoot` as the `$match` it is, and a `$count` as
    // the `$group` and `$project` mongod runs, whose `$group` reports its
    // memory (RM-539).
    let stages: Vec<Bson> = pipeline
        .iter()
        .flat_map(|stage| {
            match (
                stage.get(shape::WINDOW_SORT),
                stage
                    .get(hoist::PUSHED_MATCH)
                    .or_else(|| stage.get(hoist::REDACT_MATCH)),
                stage.get_str("$count"),
            ) {
                (Some(sort), _, _) => vec![Bson::Document(doc! { "$sort": sort.clone() })],
                (_, Some(filter), _) => vec![Bson::Document(doc! { "$match": filter.clone() })],
                // A name `$count` refuses runs as written, for its error.
                (_, _, Ok(field))
                    if stage.len() == 1
                        && !field.is_empty()
                        && !field.starts_with('$')
                        && !field.contains('.')
                        && field != "_id" =>
                {
                    vec![
                        Bson::Document(
                            doc! { "$group": { "_id": Bson::Null, field: { "$sum": 1 } } },
                        ),
                        Bson::Document(doc! { "$project": { field: true, "_id": false } }),
                    ]
                }
                _ => vec![Bson::Document(shape::runnable(stage))],
            }
        })
        .collect();
    let mut cmd = doc! {
        "aggregate": target.clone(),
        "pipeline": stages,
        "cursor": { "batchSize": i32::MAX },
        "allowDiskUse": secantus_core::memlimit::disk_allowed(),
    };
    if let Some(c) = options.get("collation") {
        cmd.insert("collation", c.clone());
    }
    // The window's `$sort` attaches each document's sort key (RM-408).
    let _window_sorts = secantus_core::aggregate::window_sorts(
        pipeline
            .iter()
            .filter_map(|stage| stage.get_document(shape::WINDOW_SORT).ok().cloned())
            .collect(),
    );
    // A prefix of a pipeline `hybrid::prepare` made runs as it did.
    let mut run = || order::uncounted(|| crate::aggregate::aggregate_inline(&cmd, ctx));
    let reply = if crate::hybrid::has_prepared_stage(pipeline) {
        crate::hybrid::as_prepared(run)
    } else {
        run()
    };
    let failed = || {
        if target.as_str() != Some(DRY) {
            RUN_FAILED.with(|failed| failed.set(true));
        }
    };
    let Ok(mut reply) = reply else {
        return failed();
    };
    let Ok(cursor) = reply.get_document_mut("cursor") else {
        return;
    };
    let batch = |cursor: &mut Document, name: &str| match cursor.remove(name) {
        Some(Bson::Array(docs)) => docs,
        _ => Vec::new(),
    };
    take(batch(cursor, "firstBatch"));
    // The batches after the first, which 16 MB ends.
    let mut open = cursor.get("id").and_then(as_i64).filter(|id| *id != 0);
    while let Some(id) = open {
        let Some(coll) = target.as_str().filter(|c| *c != DRY) else {
            if let Ok(cursors) = ctx.cursors() {
                cursors.kill(&[id]);
            }
            return;
        };
        let more = doc! { "getMore": id, "collection": coll, "batchSize": i32::MAX };
        // What its plan sorted and spilled is reported by the first batch's
        // run, and each `getMore` would report it again.
        let reply = secantus_core::memlimit::rehearsed_on(|| {
            order::uncounted(|| crate::cursors::get_more_inline(&more, ctx))
        });
        let Ok(mut reply) = reply else {
            return failed();
        };
        let Ok(cursor) = reply.get_document_mut("cursor") else {
            return failed();
        };
        take(batch(cursor, "nextBatch"));
        open = cursor.get("id").and_then(as_i64).filter(|id| *id != 0);
    }
}

/// Whether a stage hands each document on as it reads it.
fn streams(stage: &Document) -> bool {
    matches!(
        stage.keys().next().map(String::as_str),
        Some(
            "$match"
                | hoist::PUSHED_MATCH
                | hoist::REDACT_MATCH
                | "$unwind"
                | "$project"
                | "$addFields"
                | "$set"
                | "$unset"
                | "$replaceRoot"
                | "$replaceWith"
                | "$skip"
                | secantus_core::aggregate::INHIBIT_OPTIMIZATION
        )
    )
}

/// mongod's per-stage counts in front of a `$limit` (measured 8.2.11): a
/// stage that streams hands over only what the stage after it pulled, so
/// `[$match, $unwind: "$t", $limit: 3]` returns 2 documents from the
/// cursor and 3 from the `$unwind`; a `$skip` of n reads n more than it
/// hands over (RM-414). Rewrites `counts` (the stages after the cursor) and
/// returns what the cursor handed over, when it streams into the limit.
fn pulled_counts(
    ctx: &mut CommandContext,
    target: &Bson,
    pipeline: &[Document],
    taken: usize,
    options: &Document,
    counts: &mut [i64],
) -> Option<i64> {
    let rest = &pipeline[taken..];
    let at = rest.iter().position(|st| st.contains_key("$limit"))?;
    let limit = rest[at].get("$limit").and_then(as_i64)?;
    // The run of streaming stages that feeds the limit, after the last that
    // does not stream (or after the cursor).
    let from = rest[..at]
        .iter()
        .rposition(|st| !streams(st))
        .map_or(0, |b| b + 1);
    let full_before = |ctx: &mut CommandContext, j: usize, counts: &[i64]| -> i64 {
        if j == 0 {
            count_through(ctx, target, &pipeline[..taken], options)
        } else {
            counts[j - 1]
        }
    };
    let mut demand = limit;
    for j in (from..at).rev() {
        let before = full_before(ctx, j, counts);
        // Asked for more than it has: it reads everything, to the end. Asked
        // for as many, it stops at the last of them (measured 8.2.11,
        // 2026-12-29).
        if demand > counts[j] {
            demand = before;
            continue;
        }
        counts[j] = demand;
        if let Some(n) = rest[j].get("$skip").and_then(as_i64) {
            demand = (demand + n.max(0)).min(before);
            continue;
        }
        let wanted = demand;
        // The fewest documents stage `j` reads to hand over `wanted`.
        let (mut lo, mut hi) = (0_i64, before);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let mut probe: Vec<Document> = pipeline[..taken + j].to_vec();
            probe.push(doc! { "$limit": Bson::Int64(mid.max(1)) });
            probe.push(rest[j].clone());
            let got = if mid == 0 {
                0
            } else {
                count_through(ctx, target, &probe, options)
            };
            if got >= wanted {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        demand = lo;
    }
    if at == 0 {
        // The limit itself may ask for more than there is.
        demand = demand.min(full_before(ctx, 0, counts));
    }
    if from == 0 {
        Some(demand)
    } else {
        // A `$sortByCount` or `$bucket` ends in a `$sort`, which takes the
        // `$limit` and reads everything the group made: the group hands
        // over all of it (measured 8.2.11). So does a `$rankFusion` or
        // `$scoreFusion`, whose closing `$sort` takes the `$limit` and has
        // the stages before it count every document (RM-10031);
        // `fold_sort_limits` keeps only what the limit lets through from
        // the `$sort` on.
        if !shape::ends_in_sort(&rest[from - 1]) {
            counts[from - 1] = counts[from - 1].min(demand);
        }
        None
    }
}

/// One explained command, ready to plan.
#[derive(Clone)]
struct Request {
    shape: Shape,
    echo: Document,
    /// The whole pipeline when the command is one, for per-stage counts.
    pipeline: Vec<Document>,
    /// The `parsedQuery` of a leading `$geoNear`, which mongod lists as a
    /// `$geoNearCursor` stage planning the stage's query and near leaf
    /// (RM-787).
    geo_near: Option<Document>,
}

/// Plan and, above `queryPlanner`, run one request; assemble the reply.
fn reply_for(r: &Request, verbosity: Verbosity, ctx: &mut CommandContext) -> HandlerResult {
    let unbound = |filter: &Document| {
        crate::text::argument(filter).is_some_and(|arg| !crate::text::is_bound(arg))
    };
    if unbound(&r.shape.filter) {
        let s = &r.shape;
        let scored = s.reads_text_score()
            || deps::reads_text_score(
                &r.pipeline
                    .iter()
                    .cloned()
                    .map(Bson::Document)
                    .collect::<Vec<_>>(),
            );
        let filter = crate::text::bind(ctx.storage()?, &ctx.db_name, &s.coll, &s.filter, scored)
            .map_err(command_error)?;
        if !unbound(&filter) {
            let mut bound = r.clone();
            bound.shape.filter = filter;
            return reply_for(&bound, verbosity, ctx);
        }
    }
    let s = &r.shape;
    let db = ctx.db_name.clone();
    crate::timeseries::check_dates(ctx.storage()?, &db, &s.coll, &s.filter).map_err(|mut e| {
        // A delete's filter is no pipeline's.
        if matches!(s.kind, Kind::Delete { .. }) {
            if let Some((_, bare)) = e.errmsg.split_once(" :: caused by :: ") {
                e.errmsg = bare.to_string();
            }
        }
        e
    })?;
    for join in &r.pipeline {
        for name in ["$lookup", "$graphLookup"] {
            if let Ok(spec) = join.get_document(name) {
                crate::timeseries::check_join_dates(ctx.storage()?, &db, spec)?;
            }
        }
    }
    let ns = format!("{db}.{}", s.coll);
    let wanted = verbosity != Verbosity::QueryPlanner;
    let source = Bson::String(s.coll.clone());
    // What each stage after the cursor returns: the pipeline run that far.
    let taken = r.pipeline.len() - s.rest.len();
    // What each stage after the cursor spilled: the run through it less the
    // run through the stage before (RM-211, RM-315).
    let mut stage_spills: Vec<secantus_core::memlimit::SpillReport> = Vec::new();
    let mut stage_counts: Vec<i64> = if wanted {
        let mut before = secantus_core::memlimit::SpillReport::default();
        (0..s.rest.len())
            .map(|i| {
                // The stages after it decide what its documents keep, as
                // they do in the whole run: a `$project` of what they read.
                let mut prefix = r.pipeline[..taken + i + 1].to_vec();
                let after: Vec<Bson> = r.pipeline[taken + i + 1..]
                    .iter()
                    .cloned()
                    .map(Bson::Document)
                    .collect();
                // A `$sort` takes the `$limit` behind it in the whole run
                // (`extractLimitForPushdown`) and keeps only that many: so
                // does its run here, or its counters are those of a sort of
                // everything (measured 8.2.11, RM-516: 131400 bytes for the
                // top 200 of 300 documents, not 197100).
                // The sort a `$rankFusion` / `$scoreFusion` ends on is one.
                let mut sort_limit = None;
                if r.pipeline[taken + i].contains_key("$sort")
                    || r.pipeline[taken + i].contains_key("$_secantusFuse")
                {
                    if let Some(k) = secantus_core::aggregate::limit_for_pushdown(&after) {
                        sort_limit = Some(prefix.len());
                        prefix.push(doc! { "$limit": i64::try_from(k).unwrap_or(i64::MAX) });
                    }
                }
                let kept = secantus_core::downstream_fields(&after).filter(|_| !after.is_empty());
                // They read nothing of its documents, as a `$count` does.
                let counted = kept.as_ref().is_some_and(|fields| fields.is_empty());
                if counted {
                    prefix.push(doc! { "$count": "n" });
                } else if let Some(fields) = kept {
                    let mut keep: Document =
                        fields.iter().map(|f| (f.clone(), Bson::Int32(1))).collect();
                    if !fields.contains("_id") {
                        keep.insert("_id", 0);
                    }
                    if !keep.is_empty() {
                        prefix.push(doc! { "$project": keep });
                    }
                }
                // A stage after it that reads the sort key has the query
                // attach one to each document (RM-893).
                let _keyed = secantus_core::aggregate::sort_key_read_after(&after);
                let (mut n, report) = if counted {
                    let (docs, mut report) = secantus_core::memlimit::captured(|| {
                        documents_through(ctx, &source, &prefix, &s.options)
                    });
                    // Its `$group` is none of the pipeline's.
                    report.groups.pop();
                    let n = docs.first().and_then(Bson::as_document);
                    let n = n.and_then(|d| d.get("n")).and_then(as_i64);
                    (n.unwrap_or(0), report)
                } else {
                    count_and_spills(ctx, &source, &prefix, &s.options)
                };
                // The stages of a `$rankFusion` or `$scoreFusion` before its
                // `$sort` read and hand on every document, though the
                // `$sort` keeps only what the `$limit` behind it lets
                // through (measured 8.2.11, RM-10031): the count of the
                // stages is the run's without the limit, and
                // `fold_sort_limits` keeps the `$sort` and what follows it
                // to what the limit passes.
                if let (Some(at), true) = (
                    sort_limit,
                    r.pipeline[taken + i].contains_key("$_secantusFuse"),
                ) {
                    let mut whole = prefix.clone();
                    whole.remove(at);
                    n = count_through(ctx, &source, &whole, &s.options);
                }
                // A `$sortByCount` or `$bucket` is a `$group` and a `$sort`
                // to mongod, and its stage reports what they did: the run
                // is of the stages as mongod runs them.
                let desugared: Vec<Option<Vec<Document>>> =
                    prefix.iter().map(shape::runnable_desugar).collect();
                let report = if desugared.iter().any(Option::is_some) {
                    let mut run = Vec::new();
                    for (at, (stage, split)) in prefix.iter().zip(desugared).enumerate() {
                        match split {
                            Some(stages) => {
                                run.extend(stages);
                                // Its `$sort` takes the `$limit` behind it,
                                // as a `$sort` of the pipeline does.
                                if at == taken + i {
                                    if let Some(k) =
                                        secantus_core::aggregate::limit_for_pushdown(&after)
                                    {
                                        run.push(
                                            doc! { "$limit": i64::try_from(k).unwrap_or(i64::MAX) },
                                        );
                                    }
                                }
                            }
                            None => run.push(stage.clone()),
                        }
                    }
                    count_and_spills(ctx, &source, &run, &s.options).1
                } else {
                    report
                };
                stage_spills.push(report.less(&before));
                before = report;
                n
            })
            .collect()
    } else {
        vec![]
    };
    // Under a `$limit`, the stages that stream into it hand over only what
    // it pulls; `None`: the cursor's own count stands.
    let cursor_pulled = if wanted {
        pulled_counts(
            ctx,
            &source,
            &r.pipeline,
            taken,
            &s.options,
            &mut stage_counts,
        )
    } else {
        None
    };
    let storage = ctx.storage()?;
    let collation = crate::util::effective_collation(storage, &db, &s.coll, &s.options)?;
    let canonical = parsed::parsed_query_under(&s.filter, collation.as_ref());
    let mut t = target(ctx, &s.coll)?;
    // An index filter set for this shape leaves the planner its indexes.
    let (catalog, filtered) = crate::index_filters::apply(
        storage,
        &db,
        &s.coll,
        &s.filter,
        s.sort.as_ref(),
        s.projection.as_ref(),
        collation.as_ref(),
        std::mem::take(&mut t.catalog),
    );
    t.catalog = catalog;
    t.reads = reads::fields(r, &t.catalog);
    let grouped = distinct_group(s, &canonical, collation.as_ref(), &t, ctx)?;
    let pushed_down = match grouped {
        Some(_) => None,
        None => sbe_front(storage, &db, s, collation.as_ref(), &r.pipeline, t.exists),
    };
    // A `$project` in front of a `$group` and the join it feeds that only
    // keeps fields is not a stage of mongod's plan: the query is planned
    // with its projection (a fetch unless an index covers it), and the
    // group and the join are built over that (measured 8.2.11, RM-10084).
    let deprojected;
    let s = match &pushed_down {
        // One an index covers stays the plan's projection stage.
        Some(front)
            if (front.group_first || (front.lookups.is_empty() && front.pushed == 1))
                && kept_for_group(s, front)
                && !front_is_covered(
                    s,
                    &canonical,
                    collation.as_ref(),
                    &t,
                    ctx,
                    storage,
                    &db,
                    &r.pipeline,
                )? =>
        {
            deprojected = Shape {
                projection_stage: None,
                ..s.clone()
            };
            &deprojected
        }
        _ => s,
    };
    let regrouped;
    let (s, (plan, ranked)) = match grouped {
        Some((shape, plan, ranked)) => {
            regrouped = shape;
            (&regrouped, (plan, ranked))
        }
        None => {
            let sbe = front_runs_in_sbe(storage, &db, s, collation.as_ref(), &r.pipeline);
            let no_fields = shape_reads_no_field(storage, &db, s, collation.as_ref(), &r.pipeline);
            (
                s,
                plan_for(s, &canonical, collation.as_ref(), &t, ctx, sbe, no_fields)?,
            )
        }
    };
    if crate::notablescan::enabled(ctx) {
        let why = resolve_hint(s.hint.as_ref(), &t.catalog)
            .ok()
            .and_then(|hint| table_scan(&plan, &hint))
            .map(|why| if s.tailable { TableScan::Tailable } else { why });
        let read = crate::notablescan::Read {
            coll: &s.coll,
            filter: &s.filter,
            sort: s.sort.as_ref(),
            hint: s.hint.as_ref(),
            collation: collation.as_ref(),
            shown: Default::default(),
        };
        crate::notablescan::refuse_planned(ctx.storage()?, &db, &read, why)?;
    }
    let tried = tried_plans(s, &plan, &ranked);
    let cache = cache_view(storage, &db, s, &canonical, collation.as_ref(), &r.pipeline);
    let mut planner = query_planner(
        &ns,
        s,
        &canonical,
        collation.as_ref(),
        &plan,
        cache.as_ref(),
    );
    if filtered && planner.contains_key("indexFilterSet") {
        planner.insert("indexFilterSet", true);
    }
    if tried.len() > 1 {
        let rejected: Vec<Bson> = tried[1..]
            .iter()
            .map(|(node, _, _)| {
                let mut d = doc! { "isCached": cache.as_ref().is_some_and(|c| c.cached(node)) };
                d.extend(node.to_doc(None));
                Bson::Document(d)
            })
            .collect();
        planner.insert("rejectedPlans", rejected);
    }
    if let Some(front) = pushed_down {
        // The plan reads an index scan (RM-695).
        let mut sought = false;
        let built = if t.exists {
            // The plan the trial chose is a forward collection scan: the
            // query in front of the group is that scan's filter and paging.
            // One of a `{$natural: -1}` hint is the same plan, read backward.
            let backward = plan_scans_backward(&plan);
            let forward_scan = matches!(
                plan.without_paging(),
                Node::CollScan { backward: b, range: None, .. }
                    if !*b || (front.lookups.is_empty() && !front.group_first)
            );
            // A forward scan of a clustered collection between two `_id`s
            // (RM-820): the scan is bounded, and its filter is what the
            // range left of the query.
            let range = match plan.without_paging() {
                Node::CollScan {
                    backward: false,
                    range: Some(r),
                    filter,
                    ..
                } if front.lookups.is_empty() => Some((r.clone(), filter.as_deref().cloned())),
                _ => None,
            };
            let parsed = match &range {
                Some((_, left)) => left.clone().unwrap_or_default(),
                None => parsed::parsed_query_under(&s.filter, collation.as_ref()),
            };
            // The one plan is an index scan whose documents need no fetch:
            // a group that reads no field counts its keys (RM-072).
            // A fetch with a filter of its own is planned the same way
            // whether or not other plans were tried (RM-695).
            // Under a `$lookup` the query is fetched as a `find`'s is, its
            // paging with it (RM-827).
            // A blocking sort over a `FETCH` of an index scan the group reads
            // from (RM-10022): the fetch is a `find`'s.
            let group_sort_seek = front
                .group
                .as_ref()
                .filter(|_| front.lookups.is_empty() && !front.group_first)
                .and_then(|_| {
                    s.sort
                        .as_ref()
                        .filter(|d| !d.is_empty())
                        .and_then(sort_keys)?;
                    match plan.without_paging() {
                        Node::Sort {
                            on_keys: false,
                            keeps_metadata: false,
                            input,
                            ..
                        } => find_fetch_seek(input),
                        _ => None,
                    }
                });
            let seek = if front.group_first && s.filter.is_empty() {
                None
            } else if front.group_first {
                // The group over a query an index serves: the seek is the
                // group's own (RM-10084).
                let whole = front.group.as_ref().is_some_and(sbe::group_reads_document);
                (tried.len() <= 1 && !whole)
                    .then(|| count_seek(&plan).or_else(|| points_seek(&plan)))
                    .flatten()
                    .or_else(|| fetch_seek(&plan))
                    .or_else(|| {
                        (tried.len() <= 1)
                            .then(|| group_fetch_seek(&plan).or_else(|| group_covered_seek(&plan)))
                            .flatten()
                    })
            } else if group_sort_seek.is_some() {
                group_sort_seek.clone()
            } else if !front.lookups.is_empty() {
                // So is one an index sorts; a blocking sort is no `FETCH`.
                // A projection the index covers is the join's outer side
                // too (RM-827).
                find_fetch_seek(&plan)
                    .or_else(|| find_covered_seek(&plan))
                    .or_else(|| match plan.without_paging() {
                        // A blocking sort over a `FETCH` of an index scan:
                        // the fetch is a `find`'s under the sort (RM-827).
                        Node::Sort {
                            on_keys: false,
                            keeps_metadata: false,
                            input,
                            ..
                        } => find_fetch_seek(input),
                        _ => None,
                    })
            } else if s.skip == 0 && s.limit == 0 {
                // A group that reads each document whole is no count: its
                // `FETCH` stays one (measured 8.2.11, 2026-12-14).
                let whole = front.group.as_ref().is_some_and(sbe::group_reads_document);
                (!whole)
                    .then(|| count_seek(&plan).or_else(|| points_seek(&plan)))
                    .flatten()
                    .or_else(|| fetch_seek(&plan))
                    .or_else(|| group_fetch_seek(&plan))
                    .or_else(|| group_covered_seek(&plan))
            } else if s.sort.as_ref().is_none_or(Document::is_empty)
                || !matches!(plan.without_paging(), Node::Sort { .. })
            {
                // A paged scan, or one in the order of the sort the index
                // serves: the group's fields decide whether it fetches
                // (RM-10022).
                front.group.as_ref().and_then(|g| {
                    if sbe::group_reads_document(g) {
                        // Each document whole: the `FETCH` is the one a
                        // `find` has, with no projection over it.
                        let mut node = &plan;
                        if let Node::Limit(_, input) = node {
                            node = input;
                        }
                        matches!(node, Node::Fetch { filter: None, .. })
                            .then(|| find_fetch_seek(node))
                            .flatten()
                    } else {
                        let reads = sbe::group_reads(g)?;
                        paged_group_seek(&plan, reads.is_empty())
                    }
                })
            } else {
                None
            };
            // A fetch's filter is what the index left of the query (RM-695).
            // It is parsed already: parsing it again would reorder its clauses.
            let filter = match &seek {
                Some(sk) => sk
                    .fetch_filter
                    .as_ref()
                    .and_then(|f| sbe::Filter::parse_find(f, f, collation.as_ref())),
                None => match &range {
                    Some((_, None)) => None,
                    Some((_, Some(left))) => {
                        sbe::Filter::parse_find(&parsed, left, collation.as_ref())
                    }
                    None => sbe::Filter::parse_find(&parsed, &s.filter, collation.as_ref()),
                },
            };
            sought = seek.is_some();
            let left_empty = matches!(&range, Some((_, None)));
            // A blocking sort the group reads from (RM-10022).
            let sort_keys = if front.group_first || !front.lookups.is_empty() {
                None
            } else {
                sorted_scan_either(s, &plan, backward).or_else(|| {
                    group_sort_seek
                        .as_ref()
                        .and_then(|_| s.sort.as_ref().and_then(sort_keys))
                })
            };
            let on = sbe::Front {
                parsed,
                filter,
                // mongod's `LIMIT` 0 over a `SKIP`: the group's plan prints
                // the spent limit (RM-10022).
                skip: s.skip,
                limit: s.limit,
                spent: s.spent,
                seek,
                range: range.map(|(r, _)| r),
            };
            let filtered = s.filter.is_empty() || left_empty || on.filter.is_some();
            // `fetch_scan` declines a fetch's filter it has no program for.
            let uuid = crate::admin::collection_uuid_text(storage, &db, &s.coll);
            let last = front.tail.is_empty() && s.rest.len() == front.pushed;
            if front.group_first {
                // The groups are what the join reads: a plan of the group
                // alone, then the join over it.
                let mut group_stage = vec![];
                if !s.filter.is_empty() {
                    group_stage.push(Bson::Document(doc! { "$match": s.filter.clone() }));
                }
                if let Some(stage) = &s.projection_stage {
                    group_stage.push(Bson::Document(stage.clone()));
                }
                group_stage.push(Bson::Document(doc! {
                    "$group": front.group.clone().unwrap_or_default()
                }));
                let groups: Vec<Document> = t
                    .docs(storage)
                    .ok()
                    .filter(|docs| held_again(docs))
                    .and_then(|docs| {
                        secantus_core::aggregate::apply_pipeline(
                            docs.to_vec(),
                            &group_stage,
                            &secantus_core::vars::Vars::new(),
                            None,
                        )
                        .ok()
                    })
                    .unwrap_or_default();
                let disk = !matches!(r.echo.get("allowDiskUse"), Some(Bson::Boolean(false)));
                if (forward_scan && filtered && on.seek.is_none()) || on.seek.is_some() {
                    ctx.storage().ok().and_then(|st| {
                        lookup_joins(st, &db, &front.lookups, &groups, disk, None, None)
                    })
                } else {
                    None
                }
                .and_then(|joins| {
                    // A group behind the join that reads a field the first
                    // one's groups lack: the plan asks it of `Nothing`.
                    let nothing = match (&front.group_after, &front.group) {
                        (Some(after), Some(first)) => sbe::group_reads(after)?
                            .iter()
                            .any(|f| f != "_id" && !first.contains_key(f)),
                        _ => false,
                    };
                    let plan = sbe::lookup_plan(
                        &uuid,
                        &on,
                        &joins,
                        last && front.group_after.is_none(),
                        None,
                        None,
                        s.projection_stage.as_ref().and(s.projection.as_ref()),
                        None,
                        nothing,
                        front.group.as_ref(),
                    )?;
                    match &front.group_after {
                        Some(g) => sbe::group_after(plan, g, last),
                        None => Some(plan),
                    }
                })
            } else if front.lookups.is_empty() {
                front
                    .group
                    .as_ref()
                    .filter(|_| {
                        ((forward_scan || on.range.is_some() || sort_keys.is_some()) && filtered)
                            || on.seek.is_some()
                    })
                    .and_then(|g| sbe::group_plan(g, &uuid, last, &on, sort_keys.as_deref()))
                    .map(|mut built| {
                        if backward {
                            built.read_backward();
                        }
                        built
                    })
            } else if sought || ((forward_scan || sorted_scan(s, &plan).is_some()) && filtered) {
                // A blocking sort over a `FETCH` the join reads from is
                // built as a `find`'s is (RM-827), unless it pages with both
                // a skip and a limit: mongod's constants and spacing for that
                // are not reproduced, so the join stays classic.
                let sort = sorted_scan(s, &plan).or_else(|| {
                    (s.skip == 0 || s.limit == 0)
                        .then(|| {
                            matches!(
                                plan.without_paging(),
                                Node::Sort {
                                    on_keys: false,
                                    keeps_metadata: false,
                                    ..
                                }
                            )
                            .then(|| {
                                s.sort
                                    .as_ref()
                                    .filter(|d| !d.is_empty())
                                    .and_then(crate::explain::sort_keys)
                            })
                            .flatten()
                        })
                        .flatten()
                });
                // A `$project` in front, not the fields later stages read.
                let projection = s
                    .projection
                    .as_ref()
                    .filter(|p| !p.is_empty())
                    .map(dotted_projection)
                    .map(|mut p| {
                        // SBE names only the fields an exclusion drops.
                        if secantus_core::sbe::is_exclusion(&p) && p.get_bool("_id") == Ok(true) {
                            p.remove("_id");
                        }
                        p
                    });
                let projection = projection.as_ref();
                // mongod leaves one that computes a field to the pipeline
                // behind a skip or limit, and the `$lookup` with it.
                // The projection a `$group` after the joins makes of the
                // fields it reads is of numbers, not booleans: it keeps and
                // computes nothing.
                let computes = projection.is_some_and(|p| {
                    p.values().any(|v| {
                        !matches!(
                            v,
                            Bson::Boolean(_) | Bson::Int32(0 | 1) | Bson::Int64(0 | 1)
                        )
                    })
                });
                if computes && (s.skip > 0 || s.limit > 0) {
                    None
                } else {
                    t.docs(storage).ok().and_then(|local| {
                        let disk =
                            !matches!(r.echo.get("allowDiskUse"), Some(Bson::Boolean(false)));
                        lookup_joins(
                            ctx.storage().ok()?,
                            &db,
                            &front.lookups,
                            local,
                            disk,
                            collation.as_ref(),
                            projection,
                        )
                    })
                }
                .and_then(|joins| {
                    // A `$group` after the joins: the fields it reads, and
                    // the projection under the joins those and the local
                    // field (RM-827). One of the fields may be the `as` of
                    // the only join: the projection does not keep it and
                    // is asked for it all the same.
                    let (reads, nothing) = match &front.group {
                        Some(g) => {
                            let reads = sbe::group_reads(g)?;
                            let locals: Vec<&str> = front
                                .lookups
                                .iter()
                                .map(|l| {
                                    l.get_str("localField")
                                        .map(|f| f.split('.').next().unwrap_or(f))
                                })
                                .collect::<Result<_, _>>()
                                .ok()?;
                            let roots: Vec<&str> = front
                                .lookups
                                .iter()
                                .filter_map(|l| l.get_str("as").ok())
                                // A dotted `as` sets a path of the document
                                // the scan reads: its root is not a field
                                // the plan leaves to the join.
                                .filter(|a| !a.contains('.'))
                                .collect();
                            let asked = reads.iter().any(|r| roots.contains(&r.as_str()));
                            // A join that reads another's `as` is not
                            // measured.
                            if asked && locals.iter().any(|l| roots.contains(l)) {
                                return None;
                            }
                            let scanned: std::collections::BTreeSet<String> = reads
                                .iter()
                                .filter(|r| !roots.contains(&r.as_str()))
                                .cloned()
                                .collect();
                            let kept: std::collections::BTreeSet<&str> = locals
                                .into_iter()
                                .chain(scanned.iter().map(String::as_str))
                                .filter(|k| *k != "_id")
                                .collect();
                            let projected = s.projection.as_ref().is_some_and(|p| {
                                p.iter().filter(|(k, _)| *k != "_id").all(|(k, v)| {
                                    matches!(
                                        v,
                                        Bson::Boolean(true) | Bson::Int32(1) | Bson::Int64(1)
                                    ) && kept.contains(k.as_str())
                                }) && kept.iter().all(|k| p.contains_key(*k))
                            });
                            // A covered projection may drop a field the
                            // group reads: the plan asks it of the
                            // projection as a `Nothing` slot (measured
                            // 8.2.11, RM-10085). The joins' local fields
                            // are kept all the same, and a group that
                            // also reads an `as` is not measured.
                            let covered = on.seek.as_ref().is_some_and(|k| !k.fetched);
                            // (Over a covered projection a group that reads
                            // an `as` is the same unmeasured shape as before.)
                            if covered && asked {
                                return None;
                            }
                            let dropped = covered
                                && !asked
                                && !projected
                                && s.projection.as_ref().is_some_and(|p| {
                                    p.iter().filter(|(k, _)| *k != "_id").all(|(k, v)| {
                                        matches!(
                                            v,
                                            Bson::Boolean(true) | Bson::Int32(1) | Bson::Int64(1)
                                        ) && kept.contains(k.as_str())
                                    }) && front.lookups.iter().all(|l| {
                                        l.get_str("localField").is_ok_and(|f| {
                                            p.contains_key(f.split('.').next().unwrap_or(f))
                                                || f == "_id"
                                        })
                                    })
                                });
                            if !projected && !dropped {
                                return None;
                            }
                            // The joins read them all; the scan only
                            // the ones that are not an `as` (the build
                            // takes those out).
                            (Some(reads.clone()), asked || dropped)
                        }
                        None => (None, false),
                    };
                    let plan = sbe::lookup_plan(
                        &uuid,
                        &on,
                        &joins,
                        last && front.group.is_none(),
                        collation.as_ref(),
                        sort.as_deref(),
                        projection,
                        reads.as_ref(),
                        nothing,
                        None,
                    )?;
                    match &front.group {
                        Some(g) => sbe::group_after(plan, g, last),
                        None => Some(plan),
                    }
                })
            } else {
                None
            }
        } else {
            Some(sbe::eof_plan())
        };
        if let Some(built) = built {
            // An SBE plan chosen by the classic multi-planner is not in the
            // SBE plan cache, whatever the classic cache holds; the trial's
            // plans are listed as the classic ones ran (measured 8.2.11).
            let is_cached = !sought && cache.as_ref().is_some_and(|c| c.cached(&plan));
            let trials = (sought && tried.len() > 1)
                .then(|| all_plans_entries(&tried, &tried[0].2, &|_: &Node| false));
            let sbe = Pushed {
                plan: &built,
                pushed: front.pushed,
                tail: &front.tail,
                is_cached,
                docs: t.docs(storage)?,
                stage_counts: &stage_counts,
                cursor_pulled,
                stage_spills: &stage_spills,
                trials,
            };
            return sbe_reply(r, planner, &sbe, verbosity, ctx);
        }
    }
    // A `find` mongod runs in SBE (RM-418), and under `queryFramework:
    // "sbe"` a `distinct` and an `aggregate`'s query with what it takes
    // after it (RM-542): over a forward collection scan with no sort, hint
    // or collation, its scan, filter, skip, limit and a simple projection
    // (RM-543), or an `aggregate`'s `$addFields`; any other is still
    // explained in the classic shape.
    let own_read = r.pipeline.is_empty() && !s.pipeline;
    let layer = if own_read {
        front_runs_in_sbe(storage, &db, s, collation.as_ref(), &[]).then(Vec::new)
    } else {
        sbe_layer(storage, &db, s, collation.as_ref(), &r.pipeline)
    };
    if let Some(added) = layer {
        let built = if !t.exists {
            Some(sbe::eof_plan())
        } else {
            let scan = matches!(
                plan.without_paging(),
                Node::CollScan {
                    backward: false,
                    range: None,
                    ..
                }
            );
            // A `$natural: -1` hint reads the collection backward: the
            // same plan with the scan's direction flag off (RM-543,
            // measured 8.2.11).
            let backward = own_read
                && matches!(
                    plan.without_paging(),
                    Node::CollScan {
                        backward: true,
                        range: None,
                        ..
                    }
                );
            let scan = scan || backward;
            // A sort on top-level fields over a forward collection scan,
            // a simple projection under or over it (RM-543): `sort` over a
            // `project` of its keys.
            let sorted = s
                .sort
                .as_ref()
                .filter(|d| !d.is_empty() && own_read)
                .and_then(sort_keys);
            let sort_scan = sorted.is_some()
                && matches!(
                    plan.without_paging(),
                    Node::Sort {
                        on_keys: false,
                        keeps_metadata: false,
                        input,
                        ..
                    } if matches!(
                        input.without_paging(),
                        Node::CollScan { .. }
                    )
                );
            let backward = backward
                || (sort_scan
                    && matches!(
                        plan.without_paging(),
                        Node::Sort { input, .. }
                            if matches!(input.without_paging(), Node::CollScan { backward: true, .. })
                    ));
            let scan = scan || sort_scan;
            // An index-served `find` (RM-543): the `nlj` of a `FETCH` over
            // an `IXSCAN`, its filter what the index left of the query,
            // under its skip and limit, its projection, and its sort when
            // the index does not give one (a blocking `SORT`).
            let sort_seek = sorted.as_ref().and_then(|_| match plan.without_paging() {
                Node::Sort {
                    on_keys: false,
                    keeps_metadata: false,
                    input,
                    ..
                } => find_fetch_seek(input),
                _ => None,
            });
            // A blocking sort over a covered projection of an index scan,
            // which fetches nothing (RM-543): the projection under the
            // sort.
            let sort_covered = sorted.as_ref().and_then(|_| {
                // The projection under the sort, or over it (and over the
                // skip over it) when a limit or a dropped key puts it
                // there.
                let (top, over) = match &plan {
                    Node::Projection {
                        name: "PROJECTION_COVERED",
                        input,
                        ..
                    } => (&**input, true),
                    plan => (plan, false),
                };
                let top = match top {
                    Node::Skip(_, input) => &**input,
                    top => top,
                };
                let Node::Sort {
                    on_keys: true,
                    keeps_metadata: false,
                    input,
                    ..
                } = top
                else {
                    return None;
                };
                let ix = match (&**input, over) {
                    (
                        Node::Projection {
                            name: "PROJECTION_COVERED",
                            input,
                            ..
                        },
                        false,
                    ) => &**input,
                    (input, true) => input,
                    _ => return None,
                };
                match ix {
                    Node::IxScan(ix) => covered_ix_seek(ix),
                    _ => None,
                }
            });
            let is_sort_covered = sort_covered.is_some();
            // A blocking sort of index keys below the `FETCH` (RM-10074).
            let sort_below = sorted
                .as_ref()
                .filter(|_| own_read)
                .and_then(|_| sort_below_fetch_seek(&plan));
            let is_sort_below = sort_below.is_some();
            // A blocking sort the index gives over the points of an `$in`,
            // under a projection: an `smerge` of an `ixseek` per point.
            let merged = sorted
                .as_ref()
                .filter(|_| own_read && s.projection.is_some())
                .and_then(|keys| merge_of(&plan, keys, s.skip, s.limit));
            let is_merged = merged.is_some();
            let sort_scan =
                sort_scan || sort_seek.is_some() || is_sort_covered || is_merged || is_sort_below;
            // One whose projection the index covers fetches nothing.
            let covered = own_read.then(|| find_covered_seek(&plan)).flatten();
            let is_covered = covered.is_some();
            let seek = covered.or(sort_covered).or(sort_below).or_else(|| {
                own_read
                    .then(|| sort_seek.or_else(|| find_fetch_seek(&plan)))
                    .flatten()
            });
            let simple =
                (s.sort.as_ref().is_none_or(Document::is_empty) || sort_scan || seek.is_some())
                    && collation.is_none()
                    && s.min_max.is_none()
                    && !s.return_key
                    && !s.show_record_id;
            let scan = scan || seek.is_some() || is_merged;
            let parsed = parsed::parsed_query_under(&s.filter, collation.as_ref());
            // What the index left is parsed already: parsing it again would
            // reorder its clauses (measured 8.2.11, 2026-11-30).
            let left = match &seek {
                Some(sk) => sk.fetch_filter.clone(),
                None => Some(s.filter.clone()),
            };
            let filter = match &left {
                Some(f) if seek.is_some() => sbe::Filter::parse_find(f, f, collation.as_ref()),
                Some(f) => sbe::Filter::parse_find(&parsed, f, collation.as_ref()),
                None => None,
            };
            let filtered = s.filter.is_empty() || left.is_none() || filter.is_some() || is_merged;
            let on = sbe::Front {
                range: None,
                parsed,
                filter,
                skip: s.read_skip(),
                limit: s.limit,
                spent: false,
                seek,
            };
            let uuid = crate::admin::collection_uuid_text(storage, &db, &s.coll);
            // An `aggregate`'s projection is not built here.
            let projected = s.projection.as_ref().is_some_and(|p| !p.is_empty());
            let built = |()| match added.as_slice() {
                [] if is_merged => {
                    sbe::merged_plan(&uuid, merged.as_ref()?, s.projection.as_ref()?)
                }
                [] if is_sort_below => {
                    sbe::sorted_below_plan(&uuid, &on, sorted.as_ref()?, s.projection.as_ref())
                }
                [] if is_sort_covered => {
                    sbe::sorted_covered_plan(&uuid, &on, sorted.as_ref()?, s.projection.as_ref()?)
                }
                [] if sort_scan => {
                    sbe::sorted_plan(&uuid, &on, sorted.as_ref()?, s.projection.as_ref())
                }
                [] if is_covered => sbe::covered_plan(&uuid, &on, s.projection.as_ref()?),
                [] if own_read => sbe::find_plan(&uuid, &on, s.projection.as_ref()),
                _ if projected => None,
                [] => sbe::find_plan(&uuid, &on, None),
                adds => sbe::added_plan(&uuid, &on, adds),
            };
            (scan && simple && filtered && !s.sort.as_ref().is_some_and(sort_has_numeric_component))
                .then_some(())
                .and_then(built)
                .map(|mut plan| {
                    if backward {
                        plan.read_backward();
                    }
                    plan
                })
        };
        if let Some(built) = built {
            let is_cached = cache.as_ref().is_some_and(|c| c.cached(&plan));
            let sbe = Pushed {
                plan: &built,
                pushed: added.len(),
                tail: &[],
                is_cached,
                docs: t.docs(storage)?,
                stage_counts: &stage_counts,
                cursor_pulled,
                stage_spills: &stage_spills,
                trials: None,
            };
            return sbe_reply(r, planner, &sbe, verbosity, ctx);
        }
    }
    let oplog = wanted && t.exists && crate::util::is_oplog(&db, &s.coll);
    let ran = if oplog {
        let in_cursor = !s.rest.is_empty() || union::nested();
        run_oplog(
            storage,
            &db,
            s,
            &plan,
            collation.as_ref(),
            in_cursor,
            cursor_pulled,
        )?
    } else {
        None
    };
    let all = if wanted && ran.is_none() {
        Some(t.docs(storage)?)
    } else {
        None
    };
    let stats = all.map(|all| {
        let (multi, upsert, returns, new) = match &s.kind {
            Kind::Update {
                multi,
                upsert,
                returns,
                new,
            } => (*multi, *upsert, *returns, *new),
            Kind::Delete { multi, returns } => (*multi, false, *returns, false),
            _ => (true, false, false, false),
        };
        let held = Held::new(&t, storage, collation.as_ref());
        let env = exec::Env {
            whole: Some(&held),
            ends: match s.min_max {
                Some(_) => (
                    s.options.get_document("min").ok(),
                    s.options.get_document("max").ok(),
                ),
                None => (None, None),
            },
            rids: None,
            failed: None,
            vars: None,
            docs: all,
            collation: collation.as_ref(),
            skip: s.skip,
            limit: s.limit,
            multi,
            upsert,
            returns,
            upsert_returns: new,
            known: None,
            query: Some(&s.filter),
            clustered: exec::is_clustered(storage, &t.db, &t.coll),
        };
        let tried_works = ranked
            .first()
            .and_then(|r| r.stats.work)
            .map_or(0, |w| w.works);
        // A computed projection that fails on a document stops the run
        // there, and the explain reports the error (RM-898).
        let _disk_use = secantus_core::memlimit::allow_disk_use(
            r.echo.get_bool("allowDiskUse").unwrap_or(true),
        );
        let failing = (s.rest.is_empty() && !union::nested())
            .then(|| trial::failed_through(&plan, &env, tried_works))
            .flatten();
        if let Some((run, error)) = failing {
            return (run, Some(error));
        }
        let mut run = exec::run(&plan, &env, tried_works);
        // The winner's stages are the ones the trial worked: what they
        // counted then stands where the run read less (a delete of one
        // document after a trial that read them all).
        if let Some((_, _, trial)) = tried.first() {
            at_least(&mut run, trial);
        }
        if !s.rest.is_empty() || union::nested() {
            cursor_yields(&mut run, cursor_pulled, &plan, &env, tried_works);
        }
        if s.tailable {
            never_at_end(&plan, &mut run);
        }
        (run, None)
    });
    let (stats, failure) = match stats {
        Some((run, failure)) => (Some(run), failure),
        None => (ran, None),
    };
    let mut planner = planner;
    let executed = stats.as_ref().map(|st| {
        execution_stats(
            &plan,
            st,
            verbosity,
            &tried,
            cache.as_ref(),
            failure.as_ref(),
        )
    });
    if let Some(e) = &executed {
        near_stages_into_plan(&mut planner, e);
    }
    if failure.is_some() {
        // A run that failed is cached under no key (measured 8.2.11,
        // 2026-12-29).
        for key in ["queryHash", "planCacheShapeHash", "planCacheKey"] {
            planner.remove(key);
        }
    }
    let mut reply = doc! { "explainVersion": "1" };
    if s.rest.is_empty() && !union::nested() && r.geo_near.is_none() {
        reply.insert("queryPlanner", planner);
        if let Some(e) = executed {
            reply.insert("executionStats", e);
        }
        reply.insert("command", r.echo.clone());
        reply.insert("serverInfo", server_info(ctx));
        reply.insert("serverParameters", server_parameters(true));
    } else {
        let mut cursor = doc! { "queryPlanner": planner };
        if let Some(e) = executed {
            cursor.insert("executionStats", e);
        }
        let counted = |stage: &mut Document, n: i64| {
            stage.insert("nReturned", Bson::Int64(n));
            stage.insert("executionTimeMillisEstimate", Bson::Int64(0));
        };
        let name = match &r.geo_near {
            Some(parsed) => {
                if let Ok(qp) = cursor.get_document_mut("queryPlanner") {
                    qp.insert("parsedQuery", crate::text::shown(parsed));
                }
                "$geoNearCursor"
            }
            None => "$cursor",
        };
        let mut first = doc! { name: cursor };
        if let Some(st) = &stats {
            counted(&mut first, cursor_pulled.unwrap_or(st.n_returned));
        }
        let mut stages = vec![Bson::Document(first)];
        for (i, stage) in s.rest.iter().enumerate() {
            for mut listed in shape::listed_stage(stage, &db) {
                if let Some(spilled) = stage_spills.get(i) {
                    spill_fields(&mut listed, spilled);
                }
                if let Some(n) = stage_counts.get(i) {
                    let input = &r.pipeline[..taken + i];
                    let behind =
                        sub_stages::Behind::of(stage, &s.rest[i + 1..], &stage_counts[i + 1..]);
                    sub_stages::fill(
                        ctx,
                        &source,
                        input,
                        &s.options,
                        stage,
                        &mut listed,
                        behind.as_ref(),
                    )?;
                    counted(&mut listed, *n);
                }
                stages.push(Bson::Document(listed));
            }
        }
        shape::fold_sort_limits(&mut stages);
        reply.insert("stages", stages);
        reply.insert("serverInfo", server_info(ctx));
        reply.insert("serverParameters", server_parameters(false));
        reply.insert("command", r.echo.clone());
    }
    reply.insert("ok", 1.0);
    Ok(reply)
}

/// Whether mongod answers `pipeline`'s query on `db.coll` from index keys
/// alone where its plan allows: the one stage SBE takes after it is a
/// `$group` (or `$count`) that reads no field -- a `count_documents`
/// (RM-494) -- so no document is fetched, a skip or limit in front or not.
pub(crate) fn pipeline_reads_no_field(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&Collation>,
) -> bool {
    // The leading `$match`es -- a view's and the read's own -- are one
    // query to mongod.
    let stages: Vec<Document> = hoist::hoist_runnable(pipeline)
        .iter()
        .map_while(|s| s.as_document().cloned())
        .collect();
    let Ok(mut s) = shape::find(coll, &doc! { "find": coll }) else {
        return false;
    };
    shape::absorb(&mut s, &stages);
    s.hint = hint.cloned();
    shape_reads_no_field(storage, db, &s, collation, &stages)
}

/// Whether mongod runs the read as a count of index keys, a COUNT_SCAN,
/// where its plan is one run of them (`turnIxscanIntoCount`): it reads no
/// field ([`pipeline_reads_no_field`]) and nothing pages it.
pub(crate) fn shape_counts_keys(
    storage: &dyn crate::storage::Storage,
    db: &str,
    s: &Shape,
    collation: Option<&Collation>,
    pipeline: &[Document],
) -> bool {
    s.skip == 0 && s.limit == 0 && shape_reads_no_field(storage, db, s, collation, pipeline)
}

/// [`pipeline_reads_no_field`] for the shape `s` of `pipeline`.
fn shape_reads_no_field(
    storage: &dyn crate::storage::Storage,
    db: &str,
    s: &Shape,
    collation: Option<&Collation>,
    pipeline: &[Document],
) -> bool {
    fn reads(v: &Bson) -> bool {
        match v {
            Bson::String(p) => p.starts_with('$'),
            Bson::Document(d) => d.values().any(reads),
            Bson::Array(a) => a.iter().any(reads),
            _ => false,
        }
    }
    sbe_front(storage, db, s, collation, pipeline, true)
        .filter(|f| f.lookups.is_empty())
        .and_then(|f| f.group)
        .is_some_and(|g| !g.values().any(reads))
}

/// The `COUNT_SCAN` that counts the keys of `plan` for a read that needs
/// no field of its documents ([`count_seek`]); `None` where mongod keeps
/// the plan.
pub(crate) fn count_scan_of(plan: &Node) -> Option<Node> {
    count_seek(plan)?;
    match plan {
        Node::Fetch { input, .. } => match &**input {
            Node::IxScan(ix) => Some(Node::CountScan(forward(ix))),
            _ => None,
        },
        _ => None,
    }
}

/// `ix` read forward: a `COUNT_SCAN` has no direction, so a count over an
/// index read backward for a sort the count drops is the forward one
/// (`turnIxscanIntoCount` reads the bounds, not the direction; measured
/// 8.2.11, 2026-12-16, RM-10022).
fn forward(ix: &node::IxScan) -> node::IxScan {
    let mut ix = ix.clone();
    ix.backward = false;
    ix
}

/// The bare `IXSCAN` of several points mongod 8.2.11 runs in place of
/// `plan` for a group that reads no field ([`points_seek`]): it reads the
/// keys alone, no document (RM-1019). `None`: another plan.
pub(crate) fn points_scan_of(plan: &Node) -> Option<node::IxScan> {
    points_seek(plan)?;
    match plan {
        Node::Fetch { input, .. } => match &**input {
            Node::IxScan(ix) => Some(ix.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `plan` is a backward collection scan, sorted or not.
fn plan_scans_backward(plan: &Node) -> bool {
    match plan.without_paging() {
        Node::CollScan { backward, .. } => *backward,
        Node::Sort { input, .. } | Node::Projection { input, .. } => plan_scans_backward(input),
        _ => false,
    }
}

/// The `COUNT_SCAN` mongod plans in place of `plan` for a group that reads
/// no field (`QueryPlannerAnalysis::turnIxscanIntoCount`): a `FETCH` with
/// no filter over an `IXSCAN` with none, of one interval. Built here for
/// a forward scan of a plain single-field index on a top-level field that
/// is not multikey, sparse or partial and has no collation; `None` for
/// any other plan, which stays in the classic shape.
fn count_seek(plan: &Node) -> Option<sbe::Seek> {
    let Node::Fetch { filter, input } = plan else {
        return None;
    };
    let Node::IxScan(ix) = &**input else {
        return None;
    };
    let ix = &forward(ix);
    // A count plans with `IS_COUNT`, under which an equality to null over
    // an index that is not multikey is answered by its null keys: the
    // fetch that tells null from missing is not needed (measured 8.2.11:
    // `{a: null}` over `a_1` is a `COUNT_SCAN` of `[null, null]`).
    let null_only = filter.as_ref().is_none_or(|f| {
        let [(field, _)] = ix.index.fields()[..] else {
            return false;
        };
        f.len() == 1
            && f.get_document(field).is_ok_and(|e| {
                e.len() == 1
                    && ["$eq", "$gte", "$lte"]
                        .iter()
                        .any(|op| matches!(e.get(op), Some(Bson::Null)))
            })
    });
    if !null_only {
        return None;
    }
    // A null answered by the keys is measured over the indexes `seekable`
    // takes; with no filter the keys decide over any index `key_seekable`
    // takes (RM-1018).
    if !(if filter.is_some() {
        seekable(ix)
    } else {
        key_seekable(ix)
    }) {
        return None;
    }
    let mut described = Node::CountScan(ix.clone()).to_doc(None);
    described.remove("stage");
    index_seek(ix, described, None, false).filter(|s| s.intervals.len() == 1)
}

/// Whether SBE runs the index scan of `plan` as a seek for each of its
/// intervals ([`index_seek`]), which examines no key outside them.
pub(crate) fn seeks_intervals(plan: &Node) -> bool {
    let read = match plan.without_paging() {
        Node::Fetch { input, .. } => input.without_paging(),
        other => other,
    };
    matches!(read, Node::IxScan(ix) if index_seek(ix, Document::new(), None, true).is_some())
}

/// The bare `IXSCAN` mongod 8.2.11 plans for a group that reads no field
/// over an index scan of several intervals that decides the whole query
/// (RM-862): no `FETCH`, and no `COUNT_SCAN`, which reads one interval.
/// Built for the indexes [`count_seek`] serves.
pub(crate) fn points_seek(plan: &Node) -> Option<sbe::Seek> {
    let Node::Fetch {
        filter: None,
        input,
    } = plan
    else {
        return None;
    };
    let Node::IxScan(ix) = &**input else {
        return None;
    };
    if !keys_decide(ix) {
        return None;
    }
    let mut described = Node::IxScan(ix.clone()).to_doc(None);
    described.remove("stage");
    // Ranges on two fields are one `ixscan_generic` over the keys (measured
    // 8.2.11, 2026-12-31).
    match index_seek(ix, described.clone(), None, false) {
        Some(seek) => Some(seek).filter(|s| s.intervals.len() > 1),
        None => generic_seek(ix, described, None, false),
    }
}

/// A single-field index's eligibility for an `ixseek` that nothing is
/// fetched by or a group reads: [`fetchable`], a forward scan, and an
/// index that is not multikey.
fn seekable(ix: &node::IxScan) -> bool {
    fetchable(ix) && !ix.backward && !ix.index.is_multikey() && ix.index.fields().len() == 1
}

/// An index's eligibility for an `ixseek` whose keys alone decide a group
/// that reads no field, with no filter left over them: a forward scan of
/// a plain index that is not sparse or partial and has no collation or
/// index filter, compound, multikey (its record ids made unique) and
/// dotted included (measured 8.2.11, RM-1018).
fn key_seekable(ix: &node::IxScan) -> bool {
    !ix.backward && keys_decide(ix)
}

/// [`key_seekable`] in either direction: a paged scan of a group that
/// reads no field is a bare `IXSCAN` read backward as well (RM-10022).
fn keys_decide(ix: &node::IxScan) -> bool {
    let index = &ix.index;
    !(ix.filter.is_some()
        || ix.no_bounds
        || !index.plain
        || index.partial.is_some()
        || index.collation.is_some())
}

/// An index scan's eligibility for an `ixseek` under a `FETCH`: a scan by
/// bounds of a plain index on top-level fields that is not sparse or
/// partial and has no collation or index filter.
fn fetchable(ix: &node::IxScan) -> bool {
    fetchable_under(ix, false)
}

/// [`fetchable`], also an index with a collation when `collated`: a
/// `find`'s or `$lookup`'s `ixseek` over it takes its seek keys from the
/// collation's keys (RM-1087).
fn fetchable_under(ix: &node::IxScan, collated: bool) -> bool {
    fetchable_on(ix, collated, false)
}

/// [`fetchable_under`], also an index on a path when `dotted`: a `find`'s
/// `ixseek` reads a path's keys as a top-level field's (measured 8.2.11,
/// RM-543).
fn fetchable_on(ix: &node::IxScan, collated: bool, dotted: bool) -> bool {
    let index = &ix.index;
    !(ix.filter.is_some()
        || ix.no_bounds
        || !index.plain
        || index.partial.is_some()
        || (index.collation.is_some() && !collated)
        || (!dotted && index.fields().iter().any(|(f, _)| f.contains('.'))))
}

/// The most intervals mongod 8.2.11 seeks one by one; past it, the scan
/// is an `ixscan_generic` (measured: 1,000 points and 1,001).
const MAX_SEEKS: usize = 1000;

/// The `FETCH` over an `IXSCAN` mongod 8.2.11 builds for a group that
/// reads no field when the fetch has a filter of its own (RM-695): an
/// `nlj` of an `ixseek` and a `limit 1` `seek` of each document, under a
/// `filter` of what the index left. Built for the indexes
/// [`count_seek`] serves.
fn fetch_seek(plan: &Node) -> Option<sbe::Seek> {
    let Node::Fetch {
        filter: Some(filter),
        input,
    } = plan
    else {
        return None;
    };
    let Node::IxScan(ix) = &**input else {
        return None;
    };
    if !seekable(ix) {
        return None;
    }
    let mut described = Node::IxScan(ix.clone()).to_doc(None);
    described.remove("stage");
    index_seek(ix, described.clone(), Some(Document::clone(filter)), true)
        .or_else(|| generic_seek(ix, described, Some(Document::clone(filter)), true))
}

/// The `ixscan_generic` mongod 8.2.11 builds when the intervals are not
/// all seekable one by one (RM-861: `{b: {$ne: 1}}`, `$nin`; RM-543: a
/// range on two fields): one scan over the `IndexBounds` of every field,
/// which seeks past each gap between them as the `IndexBoundsChecker`
/// says (`sbe/bounds_checker.rs`). Built for the forward or backward
/// scans of plain indexes on top-level fields that [`fetchable`] and
/// [`fetch_seek`] serve.
fn generic_seek(
    ix: &node::IxScan,
    described: Document,
    fetch_filter: Option<Document>,
    fetched: bool,
) -> Option<sbe::Seek> {
    use sbe::bounds_checker::{GenericBounds, Interval};
    let fields = ix.index.fields();
    if fields.is_empty() || ix.bounds.len() != fields.len() || ix.bounds.iter().any(Vec::is_empty) {
        return None;
    }
    // One field with one interval is a seek, not this.
    if fields.len() == 1 && ix.bounds[0].len() < 2 {
        return None;
    }
    // The checker holds each field's intervals in the scan's order. The
    // plan's are ascending: a field the scan reads descending (a descending
    // index read forward, an ascending one read backward) reads them last
    // first, each from its high end.
    let mut per_field = Vec::with_capacity(fields.len());
    let mut descending = Vec::with_capacity(fields.len());
    for (list, (_, dir)) in ix.bounds.iter().zip(&fields) {
        let key_desc = *dir < 0;
        descending.push(key_desc);
        let against = key_desc != ix.backward;
        let one = |i: &bounds::Interval| {
            if against {
                Interval {
                    start: i.hi.clone(),
                    end: i.lo.clone(),
                    start_incl: i.hi_incl,
                    end_incl: i.lo_incl,
                }
            } else {
                Interval {
                    start: i.lo.clone(),
                    end: i.hi.clone(),
                    start_incl: i.lo_incl,
                    end_incl: i.hi_incl,
                }
            }
        };
        let intervals: Vec<Interval> = if against {
            list.iter().rev().map(one).collect()
        } else {
            list.iter().map(one).collect()
        };
        per_field.push(intervals);
    }
    let checker = GenericBounds {
        fields: per_field,
        descending,
        backward: ix.backward,
    };
    // `IndexBounds::toString`: each field's intervals as the plan's
    // `indexBounds` lists them.
    let shown_bounds = described.get_document("indexBounds").ok()?;
    let mut parts = Vec::with_capacity(fields.len());
    for (at, (field, dir)) in fields.iter().enumerate() {
        // A plain index's string bounds are their key bytes in this text,
        // not the quoted strings of the plan's `indexBounds` (measured
        // 8.2.11, RM-543).
        let keyed = if ix.index.collation.is_none() {
            Some(bounds::render_bounds_keyed(
                &ix.bounds[at],
                (*dir < 0) != ix.backward,
            ))
        } else {
            None
        };
        let shown = match &keyed {
            Some(list) => list,
            None => shown_bounds.get_array(field).ok()?,
        };
        let shown: Vec<&str> = shown.iter().filter_map(Bson::as_str).collect();
        parts.push(format!("field #{at}['{field}']: {}", shown.join(", ")));
    }
    let generic = parts.join(", ");
    let start = checker_start(&checker)?;
    let pattern: Vec<String> = fields
        .iter()
        .map(|(field, dir)| format!("\"{field}\" : {dir}"))
        .collect();
    Some(sbe::Seek {
        low: start.clone(),
        high: start.clone(),
        keys: sbe::IndexKeys {
            fields: fields
                .iter()
                .map(|(field, dir)| (field.to_string(), *dir < 0))
                .collect(),
            backward: ix.backward,
            multikey: false,
        },
        index: ix.index.name.clone(),
        key_pattern: format!("{{{}}}", pattern.join(", ")),
        described,
        fetch_filter,
        fetched,
        skip_under: None,
        intervals: vec![(start.clone(), start)],
        generic: Some((generic, checker)),
        collated: false,
    })
}

/// The KeyString the scan first seeks to, for the fields the plan prints.
fn checker_start(bounds: &sbe::bounds_checker::GenericBounds) -> Option<Vec<u8>> {
    let checker = sbe::bounds_checker::Checker::new(bounds);
    sbe::bounds_checker::seek_key(&checker.start_seek_point()?, bounds)
}

/// The `FETCH` with no filter of its own over an `IXSCAN` that a group
/// reading fields sits on (RM-071): the `nlj` of an index scan and a `seek`
/// of each document that reads the group's fields, built as a `find`'s
/// fetch is ([`find_fetch_seek`]) without its paging.
fn group_fetch_seek(plan: &Node) -> Option<sbe::Seek> {
    // The dependency projection the group's fields make is not a stage of
    // the slot-based plan (the scan reads only those fields).
    let plan = match plan {
        Node::Projection {
            name: "PROJECTION_SIMPLE" | "PROJECTION_DEFAULT",
            input,
            ..
        } => input,
        plan => plan,
    };
    let Node::Fetch { filter, input } = plan else {
        return None;
    };
    let Node::IxScan(ix) = &**input else {
        return None;
    };
    if !fetchable(ix) {
        return None;
    }
    let mut described = Node::IxScan(ix.clone()).to_doc(None);
    described.remove("stage");
    // What the index left of the query is a filter over the fetch, its
    // fields read after the group's (measured 8.2.11, 2026-12-31).
    let left = filter.as_ref().map(|f| Document::clone(f));
    let mut seek = index_seek(ix, described.clone(), left.clone(), true)
        .or_else(|| generic_seek(ix, described, left, true))?;
    seek.skip_under = Some(false);
    Some(seek)
}

/// The `IXSCAN` a group that reads only fields of its key sits on, under
/// the `PROJECTION_COVERED` the dependency pushdown makes of them (RM-071):
/// no fetch, the `ixseek` reading those key fields.
fn group_covered_seek(plan: &Node) -> Option<sbe::Seek> {
    let Node::Projection {
        name: "PROJECTION_COVERED",
        input,
        ..
    } = plan
    else {
        return None;
    };
    let Node::IxScan(ix) = &**input else {
        return None;
    };
    covered_ix_seek(ix)
}

/// The index scan of a paged `$group` (RM-10022): a `FETCH` with no filter
/// of its own over the `IXSCAN`, under the skip, the limit and, when the
/// group reads fields, the dependency projection; with no field read the
/// `FETCH` goes, and the `IXSCAN` is bare under its `SKIP` and `LIMIT`.
fn paged_group_seek(plan: &Node, no_field: bool) -> Option<sbe::Seek> {
    let mut node = plan;
    if let Node::Limit(_, input) = node {
        node = input;
    }
    if no_field {
        // The `FETCH` the classic plan has goes (the group reads nothing
        // of the documents), whichever side of the skip it is on.
        if let Node::Skip(_, input) = node {
            node = input;
        }
        if let Node::Fetch {
            filter: None,
            input,
        } = node
        {
            node = input;
        }
        if let Node::Skip(_, input) = node {
            node = input;
        }
        let Node::IxScan(ix) = node else {
            return None;
        };
        if !keys_decide(ix) {
            return None;
        }
        let mut described = Node::IxScan(ix.clone()).to_doc(None);
        described.remove("stage");
        return index_seek(ix, described.clone(), None, false)
            .or_else(|| generic_seek(ix, described, None, false));
    }
    // Fields the keys hold: a covered scan, its skip under the projection.
    if let Node::Projection {
        name: "PROJECTION_COVERED",
        input,
        ..
    } = node
    {
        node = input;
        if let Node::Skip(_, input) = node {
            node = input;
        }
        let Node::IxScan(ix) = node else {
            return None;
        };
        return covered_ix_seek(ix);
    }
    if let Node::Projection {
        name: "PROJECTION_SIMPLE",
        input,
        ..
    } = node
    {
        node = input;
    }
    if !matches!(node, Node::Fetch { filter: None, .. }) {
        return None;
    }
    find_fetch_seek(node)
}

/// The `FETCH` over an `IXSCAN` mongod 8.2.11 builds for a `find` under
/// `queryFramework: "sbe"` (RM-543), with or without a filter of its own:
/// the `nlj` of [`fetch_seek`]; also over a compound or multikey index,
/// and read backward (RM-827).
///
/// A skip with no filter over it is planned under the `FETCH`, over the
/// `IXSCAN` (`skip_under`); a limit, and a skip under a filtered `FETCH`,
/// stay over it.
fn find_fetch_seek(plan: &Node) -> Option<sbe::Seek> {
    let Node::Fetch { filter, input } = plan.without_paging() else {
        return None;
    };
    let (ix, skip_under) = match &**input {
        Node::IxScan(ix) => (ix, false),
        Node::Skip(_, inner) if filter.is_none() => match &**inner {
            Node::IxScan(ix) => (ix, true),
            _ => return None,
        },
        _ => return None,
    };
    if !fetchable_on(ix, true, true) {
        return None;
    }
    let mut described = Node::IxScan(ix.clone()).to_doc(None);
    described.remove("stage");
    // Bounds that cannot be seeked one by one (`$ne`, a range on two
    // fields) are an `ixscan_generic` under the `FETCH` too (RM-543).
    let mut seek = index_seek(ix, described.clone(), filter.as_deref().cloned(), true)
        .or_else(|| generic_seek(ix, described, filter.as_deref().cloned(), true))?;
    seek.skip_under = Some(skip_under);
    Some(seek)
}

/// The `IXSCAN` a blocking sort of its keys sits on, under a `FETCH` with no
/// filter of its own, a skip over the sort, and a projection over the
/// fetch (RM-10074): the keys the sort reads come from the entries and the
/// `nlj` fetches the documents after the sort.
fn sort_below_fetch_seek(plan: &Node) -> Option<sbe::Seek> {
    let plan = match plan {
        Node::Projection { input, .. } => input,
        plan => plan,
    };
    let Node::Fetch {
        filter: None,
        input,
    } = plan
    else {
        return None;
    };
    let (below, skipped) = match &**input {
        Node::Skip(_, below) => (&**below, true),
        below => (below, false),
    };
    let Node::Sort {
        on_keys: true,
        keeps_metadata: false,
        input,
        ..
    } = below
    else {
        return None;
    };
    let Node::IxScan(ix) = &**input else {
        return None;
    };
    if ix.filter.is_some() {
        return None;
    }
    let mut seek = covered_ix_seek(ix)?;
    seek.fetched = true;
    seek.skip_under = Some(skipped);
    Some(seek)
}

/// The `IXSCAN` of a `find` whose projection it covers (RM-543), with no
/// filter of its own: the projection directly over it, or over the skip
/// over it, under the limit. A blocking sort is not built here.
fn find_covered_seek(plan: &Node) -> Option<sbe::Seek> {
    let plan = match plan {
        Node::Limit(_, input) => input,
        plan => plan,
    };
    // A projection that computes from the key alone is a
    // `PROJECTION_DEFAULT` straight over the `IXSCAN` (RM-543).
    let Node::Projection {
        name: "PROJECTION_COVERED" | "PROJECTION_DEFAULT",
        input,
        ..
    } = plan
    else {
        return None;
    };
    let input = match &**input {
        Node::Skip(_, input) => input,
        _ => input,
    };
    let Node::IxScan(ix) = &**input else {
        return None;
    };
    covered_ix_seek(ix)
}

/// [`find_covered_seek`]'s scan of `ix`.
fn covered_ix_seek(ix: &node::IxScan) -> Option<sbe::Seek> {
    // A filter the index scan checks against its keys is a `filter` over
    // the `ixseek`, on the key fields' slots (measured 8.2.11, 2026-11-30).
    let key_filter = ix.filter.clone();
    let unfiltered = node::IxScan {
        filter: None,
        ..ix.clone()
    };
    if !fetchable_on(&unfiltered, false, true) || ix.index.is_multikey() {
        return None;
    }
    let mut described = Node::IxScan(ix.clone()).to_doc(None);
    described.remove("stage");
    // As under a fetch, the intervals may be several.
    let mut seek = match index_seek(ix, described.clone(), key_filter.clone(), true) {
        Some(seek) => seek,
        // Intervals that are not points, or a range on two fields: the
        // `ixscan_generic` over the bounds, under a covered projection too
        // (measured 8.2.11, RM-543: `{x: {$ne: 3}}`, `{_id: 0, x: 1}`).
        None => generic_seek(ix, described, key_filter, true)?,
    };
    seek.fetched = false;
    Some(seek)
}

/// A `SORT_MERGE` of one `IXSCAN` per point of an `$in` under a default
/// projection, its skip and limit over it, which a sort on one field the
/// index gives is: mongod's SBE builds it as an `smerge` of `ixseek`s.
fn merge_of(plan: &Node, keys: &[(String, bool)], skip: i64, limit: i64) -> Option<sbe::Merge> {
    let [(field, desc)] = keys else {
        return None;
    };
    let mut node = plan;
    if let Node::Limit(_, input) = node {
        node = input;
    }
    let Node::Projection {
        name: "PROJECTION_DEFAULT",
        input,
        ..
    } = node
    else {
        return None;
    };
    node = input;
    if let Node::Skip(_, input) = node {
        node = input;
    }
    let Node::SortMerge { inputs, .. } = node else {
        return None;
    };
    let seeks: Option<Vec<sbe::Seek>> = inputs
        .iter()
        .map(|input| match input {
            Node::IxScan(ix) => covered_ix_seek(ix),
            _ => None,
        })
        .collect();
    Some(sbe::Merge {
        seeks: seeks?,
        sort: (field.clone(), *desc),
        skip,
        limit,
    })
}

/// The seek keys of the intervals of `ix`, in the index's order: one for
/// a `COUNT_SCAN`, one or more under a `FETCH` (RM-831).
fn index_seek(
    ix: &node::IxScan,
    described: Document,
    fetch_filter: Option<Document>,
    fetched: bool,
) -> Option<sbe::Seek> {
    let index = &ix.index;
    let fields = index.fields();
    if fields.len() != ix.bounds.len() || ix.bounds.iter().any(Vec::is_empty) {
        return None;
    }
    // Several intervals are seeked one by one only when the bounds are
    // points, then at most one range, then fields with no bounds
    // (`{$in: [1, 2]}`, and `{a: 1, b: {$gt: 1}}`); any others (`$ne`,
    // `$nin`, a range on two fields) make mongod 8.2.11 build an
    // `ixscan_generic` over them, built by `generic_seek` under a
    // group's `FETCH` (RM-861) and not elsewhere.
    let points = ix
        .bounds
        .iter()
        .take_while(|list| list.iter().all(bounds::Interval::is_point))
        .count();
    let range = match ix.bounds[points..].split_first() {
        None => None,
        Some((list, rest)) => {
            let [one] = &list[..] else { return None };
            if !rest.iter().all(|l| matches!(&l[..], [i] if i.is_all())) {
                return None;
            }
            Some(one)
        }
    };
    let seeks = ix.bounds[..points]
        .iter()
        .try_fold(1_usize, |n, list| n.checked_mul(list.len()))?;
    if seeks > MAX_SEEKS {
        return None;
    }
    // The bounds are ascending whatever the direction: a descending field
    // reads them last first, each from its high end.
    let mut prefixes: Vec<Vec<&Bson>> = vec![vec![]];
    for (list, (_, dir)) in ix.bounds[..points].iter().zip(&fields) {
        let mut values: Vec<&Bson> = list.iter().map(|i| &i.lo).collect();
        if *dir < 0 {
            values.reverse();
        }
        prefixes = prefixes
            .iter()
            .flat_map(|p| {
                values.iter().map(move |v| {
                    let mut next = p.clone();
                    next.push(*v);
                    next
                })
            })
            .collect();
    }
    // A seek key is the index key of its values with an end byte that sorts
    // it before (1) or after (254) every entry with that key. A field with no
    // bounds takes its end on the same side (measured 8.2.11, RM-827:
    // `(1, inf]` over `{a: 1, b: 1}` starts at 1 and MaxKey).
    let seek_key = |values: &[&Bson], before: bool| -> Option<Vec<u8>> {
        let mut parts: Vec<(&Bson, bool)> = Vec::with_capacity(fields.len());
        for (at, (_, dir)) in fields.iter().enumerate() {
            let descending = *dir < 0;
            let value = match values.get(at) {
                Some(v) => *v,
                None if before != descending => &Bson::MinKey,
                None => &Bson::MaxKey,
            };
            parts.push((value, descending));
        }
        let edge = if before { Edge::Before } else { Edge::After };
        crate::index_bytes::key(&parts, edge, index.collation.as_ref()).ok()
    };
    let mut intervals = Vec::with_capacity(prefixes.len());
    for prefix in &prefixes {
        let (mut low, mut high) = (prefix.clone(), prefix.clone());
        let (mut low_incl, mut high_incl) = (true, true);
        if let Some(one) = range {
            if fields[points].1 < 0 {
                low.push(&one.hi);
                high.push(&one.lo);
                (low_incl, high_incl) = (one.hi_incl, one.lo_incl);
            } else {
                low.push(&one.lo);
                high.push(&one.hi);
                (low_incl, high_incl) = (one.lo_incl, one.hi_incl);
            }
        }
        intervals.push((seek_key(&low, low_incl)?, seek_key(&high, !high_incl)?));
    }
    // A backward scan reads the same intervals last first, each from its
    // far end.
    if ix.backward {
        intervals.reverse();
        for (low, high) in &mut intervals {
            std::mem::swap(low, high);
        }
    }
    let pattern: Vec<String> = fields
        .iter()
        .map(|(field, dir)| format!("\"{field}\" : {dir}"))
        .collect();
    let (low, high) = intervals[0].clone();
    Some(sbe::Seek {
        low,
        high,
        keys: sbe::IndexKeys {
            fields: fields
                .iter()
                .map(|(field, dir)| (field.to_string(), *dir < 0))
                .collect(),
            backward: ix.backward,
            multikey: index.is_multikey(),
        },
        index: index.name.clone(),
        // The key pattern as the environment prints it.
        key_pattern: format!("{{{}}}", pattern.join(", ")),
        described,
        fetch_filter,
        fetched,
        skip_under: None,
        intervals,
        generic: None,
        collated: false,
    })
}

/// Whether the query `s` makes is planned as a projection an index covers.
#[allow(clippy::too_many_arguments)]
fn front_is_covered(
    s: &Shape,
    canonical: &Document,
    collation: Option<&Collation>,
    t: &Target,
    ctx: &CommandContext,
    storage: &dyn crate::storage::Storage,
    db: &str,
    pipeline: &[Document],
) -> Result<bool, CommandError> {
    let sbe = front_runs_in_sbe(storage, db, s, collation, pipeline);
    let no_fields = shape_reads_no_field(storage, db, s, collation, pipeline);
    let (plan, _) = plan_for(s, canonical, collation, t, ctx, sbe, no_fields)?;
    let plan = match &plan {
        Node::Limit(_, input) => input,
        plan => plan,
    };
    Ok(matches!(
        plan,
        Node::Projection {
            name: "PROJECTION_COVERED",
            ..
        }
    ))
}

/// Whether the `$project` in front of a `group_first` front only keeps
/// fields, among them every field its `$group` reads.
fn kept_for_group(s: &Shape, front: &SbeFront) -> bool {
    match (s.projection_stage.as_ref(), front.group.as_ref()) {
        (Some(stage), Some(group)) => project_keeps_for_group(stage, group),
        _ => false,
    }
}

/// Whether `stage`, a `$project`, only keeps fields, among them every field
/// `group` reads (RM-10084, RM-071).
fn project_keeps_for_group(stage: &Document, group: &Document) -> bool {
    let Some(spec) = stage.get_document("$project").ok() else {
        return false;
    };
    let Some(reads) = sbe::group_reads(group) else {
        return false;
    };
    let keeps = |v: &Bson| matches!(v, Bson::Boolean(true) | Bson::Int32(1) | Bson::Int64(1));
    let drops = |v: &Bson| matches!(v, Bson::Boolean(false) | Bson::Int32(0) | Bson::Int64(0));
    spec.iter()
        .all(|(k, v)| keeps(v) || (k == "_id" && drops(v)))
        && reads.iter().all(|r| {
            if r == "_id" {
                !spec.get("_id").is_some_and(drops)
            } else {
                spec.get(r).is_some_and(keeps)
            }
        })
}

/// What mongod runs in SBE after the query a pipeline's leading stages
/// make.
struct SbeFront {
    /// How many of the stages after the query it runs.
    pushed: usize,
    /// The `$group` among them that is built here (RM-071), the one a
    /// `$count` is included (RM-072).
    group: Option<Document>,
    /// The `$lookup` specs among them, when every stage pushed is one that
    /// is built here (RM-683).
    lookups: Vec<Document>,
    /// The classic stages a pushed stage leaves after the plan: a
    /// `$count`'s `$project`.
    tail: Vec<Document>,
    /// The `$group` comes first and the one `$lookup` joins its groups
    /// (RM-827).
    group_first: bool,
    /// A `$group` behind the join of a `group_first` front (RM-10084).
    group_after: Option<Document>,
}

/// How many of the stages after the query mongod runs in SBE with it, and
/// the `$group` among them that is built here (RM-071): only where the
/// `$group`, or a `$count`, is the one stage pushed, and the query has no
/// sort, projection, hint or collation (its filter and paging are checked
/// against the plan, [`sbe::group_plan`]). Over a collection that does not
/// exist any pushed pipeline is the same EOF plan. `$lookup`, a sorted
/// front and a collation are still explained in the classic shape.
fn sbe_front(
    storage: &dyn crate::storage::Storage,
    db: &str,
    s: &Shape,
    collation: Option<&Collation>,
    pipeline: &[Document],
    exists: bool,
) -> Option<SbeFront> {
    let stages: Vec<Bson> = pipeline.iter().cloned().map(Bson::Document).collect();
    let hoisted = hoist::hoist_matches(&stages);
    let n = sbe_pushdown(storage, db, &s.coll, &hoisted, s.hint.as_ref(), collation)?;
    let taken = pipeline.len().checked_sub(s.rest.len())?;
    let pushed = n.checked_sub(taken)?;
    if pushed == 0 {
        return None;
    }
    // A `$group` and the one `$lookup` after it, alone: mongod runs the
    // group in SBE and joins its groups (measured 8.2.11, RM-827).
    // A `$count` behind the join is a `$group` of one group there, and its
    // `$project` stays classic after the plan (measured 8.2.11, RM-10084).
    let behind = match (&s.rest[..], pushed) {
        ([first, second, third, ..], 3) => {
            match (third.get_document("$group"), third.get_str("$count")) {
                (Ok(g), _) => Some((first, second, Some(g.clone()), vec![])),
                (_, Ok(name)) => Some((
                    first,
                    second,
                    Some(doc! { "_id": Bson::Null, name: { "$sum": 1 } }),
                    shape::listed_stage(third, db).into_iter().skip(1).collect(),
                )),
                _ => None,
            }
        }
        ([first, second, ..], 2) => Some((first, second, None, vec![])),
        _ => None,
    };
    if let (Some((first, second, group_after, tail)), true) = (behind, exists) {
        if let (Ok(g), Ok(l)) = (first.get_document("$group"), second.get_document("$lookup")) {
            if collation.is_none() && s.sort.is_none() && s.skip == 0 && s.limit == 0 {
                return Some(SbeFront {
                    pushed,
                    group: Some(g.clone()),
                    lookups: vec![l.clone()],
                    tail,
                    group_first: true,
                    group_after,
                });
            }
        }
    }
    // A `$lookup` on join fields, or several in a row, over a plain query.
    let lookups: Vec<Document> = s.rest[..pushed]
        .iter()
        .map_while(|st| st.get_document("$lookup").ok().cloned())
        .collect();
    // The `$group` pushed first, or behind the `$lookup`s as the last
    // stage pushed (RM-827).
    let first = match lookups.len() {
        0 => s.rest.first()?,
        n if n + 1 == pushed => &s.rest[n],
        _ => &s.rest[0],
    };
    // `$count: name` is `$group: {_id: null, name: {$sum: 1}}` and then
    // `$project: {name: true, _id: false}`, which stays classic.
    let (group, tail) = match (first.get_document("$group"), first.get_str("$count")) {
        (Ok(g), _) => (Some(g.clone()), vec![]),
        (_, Ok(name)) => (
            Some(doc! { "_id": Bson::Null, name: { "$sum": 1 } }),
            shape::listed_stage(first, db).into_iter().skip(1).collect(),
        ),
        // `$sortByCount: e` is `$group: {_id: e, count: {$sum: 1}}` and
        // then `$sort: {count: -1}`, which stays classic (measured 8.2.11,
        // 2026-12-09).
        _ => match first.get("$sortByCount") {
            Some(e) => (
                Some(doc! { "_id": e.clone(), "count": { "$sum": 1 } }),
                shape::listed_stage(first, db).into_iter().skip(1).collect(),
            ),
            // `$bucket` is a `$group` on a `$switch` of its boundaries
            // and then a `$sort` on `_id`, which stays classic (RM-071).
            None => match first.get_document("$bucket") {
                Ok(spec) => (
                    shape::listed_bucket(spec).map(|mut g| {
                        g.remove("$willBeMerged");
                        g
                    }),
                    shape::listed_stage(first, db).into_iter().skip(1).collect(),
                ),
                Err(_) => (None, vec![]),
            },
        },
    };
    // What follows must hand on whole documents: mongod puts a projection
    // of the fields a later stage reads under the pushed stages otherwise,
    // and moves a `$match` that does not read a joined array ahead of the
    // `$lookup` into the query; neither is built here.
    let joined: Vec<&str> = lookups
        .iter()
        .filter_map(|l| l.get_str("as").ok())
        .collect();
    let reads_joined = |filter: &Document| {
        !filter.is_empty()
            && filter.keys().all(|k| {
                joined
                    .iter()
                    .any(|j| k == j || k.strip_prefix(j).is_some_and(|r| r.starts_with('.')))
            })
    };
    let after = &s.rest[pushed..];
    let unwinds_unjoined = |st: &Document| {
        let path = match st.get("$unwind") {
            Some(Bson::String(p)) => Some(p.as_str()),
            Some(Bson::Document(d)) => d.get_str("path").ok(),
            _ => None,
        };
        path.and_then(|p| p.strip_prefix('$')).is_some_and(|p| {
            !joined.iter().any(|j| {
                p == *j || p.starts_with(&format!("{j}.")) || j.starts_with(&format!("{p}."))
            })
        })
    };
    // A `$sort` on a joined array that a `$limit` makes a top-k sort
    // counts its bytes after the comparisons have grown the cache of each
    // key document (measured 8.2.11: 128 bytes more for each document kept,
    // descending), which is not modelled: it stays classic.
    let sorts_joined_whole = after.iter().any(|st| {
        st.get_document("$sort")
            .is_ok_and(|keys| keys.keys().any(|k| joined.contains(&k.as_str())))
    }) && after.iter().any(|st| st.contains_key("$limit"));
    // The classic `$sort` counts the bytes of documents the slot-based
    // `$lookup` just built (`totalDataSizeSortedBytesEstimate`): only as the
    // first stage after it, behind a query that sorts nothing, is the count
    // modelled (the documents of a streaming stage between, or of a query
    // sort in front, are sized differently: measured 8.2.11, RM-827).
    let sort_modelled = after
        .iter()
        .position(|st| st.contains_key("$sort"))
        .is_none_or(|at| at == 0 && s.sort.is_none());
    // A projection in front that keeps or computes fields is the query's
    // whole projection, whatever the stages after the join read: they stay
    // classic behind the `$cursor` (measured 8.2.11, RM-827).
    let front_keeps = s
        .projection_stage
        .as_ref()
        .is_some_and(|st| !shape::is_exclusion_stage(st));
    let takes = deps::takes_exclusion(after);
    let whole = (takes == Some(true) || (front_keeps && takes.is_some()))
        && !sorts_joined_whole
        && sort_modelled
        && after
            .iter()
            .all(|st| match st.keys().next().map(String::as_str) {
                Some(
                    "$addFields" | "$set" | "$facet" | "$redact" | "$unionWith" | "$sort" | "$skip"
                    | "$limit",
                ) => true,
                Some("$project" | "$unset") => front_keeps || shape::is_exclusion_stage(st),
                Some("$match") => st.get_document("$match").is_ok_and(reads_joined),
                // An `$unwind` of a path no join wrote stays a classic
                // stage behind the `$cursor`; one of a joined array is
                // absorbed into the `$lookup` (RM-827).
                Some("$unwind") => unwinds_unjoined(st),
                _ => false,
            });
    // A `$project` after that keeps or computes fields: mongod puts a
    // projection of the fields it reads, and the local field, under the
    // join (`s.projection`, with no `$project` in front), and the `$project`
    // stays classic behind the `$cursor` (measured 8.2.11, RM-827).
    let read_fields = s.projection_stage.is_none()
        && s.projection.as_ref().is_some_and(|p| !p.is_empty())
        && !sorts_joined_whole
        && sort_modelled
        && matches!(after, [.., st] if (st.contains_key("$project") && !shape::is_exclusion_stage(st))
            || st.contains_key("$replaceRoot")
            || st.contains_key("$replaceWith")
            || (st.contains_key("$group") && after.len() > 1))
        && after[..after.len() - 1].iter().all(|st| {
            matches!(
                st.keys().next().map(String::as_str),
                Some("$sort" | "$skip" | "$limit")
            )
        });
    // A `$group` or `$count` behind them, the last stage: mongod puts a
    // projection of the fields it reads, and the local field, under the
    // join and the group over the joined object (measured 8.2.11, RM-827).
    let grouped = group.is_some()
        && !lookups.is_empty()
        && lookups.len() + 1 == pushed
        && matches!(after, [] | [_])
        && after
            .iter()
            .all(|st| st.contains_key("$limit") || st.contains_key("$sort"))
        && (s.projection_stage.is_none() || front_keeps)
        && s.sort.is_none()
        && collation.is_none()
        && s.projection.as_ref().is_some_and(|p| !p.is_empty());
    let lookups = if (lookups.len() == pushed && (whole || read_fields)) || grouped {
        lookups
    } else {
        vec![]
    };
    let group = group.filter(|_| lookups.is_empty() || grouped);
    // A `$lookup` is built under a collation (RM-839); a `$group` is not.
    // A `$lookup` sorts under it as a `find` does (RM-827).
    // It is built over a `$project` too (RM-827).
    let plain =
        // A `$project` in front that only keeps fields is the query's
        // projection, no stage of the plan (measured 8.2.11, RM-071).
        (group.is_some()
            && pushed == 1
            && collation.is_none()
            && s.projection_stage
                .as_ref()
                .is_none_or(|st| group.as_ref().is_some_and(|g| project_keeps_for_group(st, g))))
            || !lookups.is_empty();
    (plain || !exists).then_some(SbeFront {
        pushed,
        group,
        lookups,
        tail,
        group_first: false,
        group_after: None,
    })
}

/// The `$lookup` stages as mongod joins them, each with the foreign
/// collection it reads (RM-683): by an indexed loop join when an index
/// qualifies, else by hash, else by a nested loop (a collection past
/// 10,000 documents or 100 MiB, `internalQueryCollectionMaxNoOfDocumentsToChooseHashJoin`
/// and `...MaxDataSizeBytesToChooseHashJoin`, or a command with
/// `allowDiskUse: false`), or by a dynamic indexed loop join when the only
/// index is collated otherwise than the query (RM-840); `None` for one this
/// server has not built, such as a spec whose names are not plain strings.
/// `collation` is the query's: an index is seeked only when its collation
/// is the query's (RM-839). `projection` is the `$project` in front.
fn lookup_joins(
    storage: &dyn crate::storage::Storage,
    db: &str,
    specs: &[Document],
    local_docs: &[Document],
    allow_disk_use: bool,
    collation: Option<&Collation>,
    projection: Option<&Document>,
) -> Option<Vec<sbe::Join>> {
    let mut joins = Vec::new();
    for spec in specs {
        let from = spec.get_str("from").ok()?;
        let local = spec.get_str("localField").ok()?;
        let foreign = spec.get_str("foreignField").ok()?;
        let as_field = spec.get_str("as").ok()?;
        if spec.len() != 4 + usize::from(spec.contains_key("let")) {
            return None;
        }
        let namespace = format!("{db}.{from}");
        if !storage.collection_exists(db, from).unwrap_or(false) {
            joins.push(sbe::Join {
                namespace,
                local_field: local.to_string(),
                foreign_field: foreign.to_string(),
                as_field: as_field.to_string(),
                foreign: None,
                index: None,
                nested: false,
                dynamic: false,
            });
            continue;
        }
        // A foreign collection's default collation is its indexes': the
        // query's collation decides which of them can be seeked.
        let t = target_in(storage, db, from).ok()?;
        // An index whose first field is a path above or below the foreign
        // field is not one mongod's rules (`determineLookupStrategy`) were
        // measured against here.
        let related = t.catalog.iter().any(|ix| {
            ix.key.keys().next().is_some_and(|first| {
                first
                    .strip_prefix(foreign)
                    .is_some_and(|r| r.starts_with('.'))
                    || foreign
                        .strip_prefix(first.as_str())
                        .is_some_and(|r| r.starts_with('.'))
            })
        }) || foreign.starts_with("_id.");
        if related {
            return None;
        }
        let index = lookup_index(&t.catalog, foreign, collation);
        // The seeks are made of KeyStrings: a local key the encoder cannot
        // write (a regex that is not UTF-8) is out of what is built here, as is a local
        // field an earlier join's `as` has written.
        // A field the `$project` renames is read from the one it names.
        let (root, below) = match local.split_once('.') {
            Some((root, below)) => (root, Some(below)),
            None => (local, None),
        };
        let source = match projection.and_then(|p| p.get_str(root).ok()) {
            Some(from) => {
                let from = from.trim_start_matches('$');
                below.map_or(from.to_string(), |b| format!("{from}.{b}"))
            }
            None => local.to_string(),
        };
        let hashed = index
            .as_ref()
            .is_some_and(|ix| ix.key.values().next().and_then(Bson::as_str) == Some("hashed"));
        if index.as_ref().is_some_and(|ix| ix.seekable)
            && (!hashed && !sbe::seekable_keys(local_docs, &source)
                || specs.iter().take_while(|s| *s != spec).any(|s| {
                    s.get_str("as").is_ok_and(|a| {
                        local == a || local.strip_prefix(a).is_some_and(|r| r.starts_with('.'))
                    })
                }))
        {
            return None;
        }
        let docs = t.docs(storage).ok().filter(|docs| held_again(docs))?;
        // Without an index to seek, mongod joins by hash when the command
        // allows disk and the collection is small (10,000 documents,
        // 100 MiB), else by a nested loop over a scan, or by a dynamic
        // indexed loop when a collated index qualifies (not built here).
        let mut nested = false;
        let mut dynamic = false;
        if !index.as_ref().is_some_and(|ix| ix.seekable) {
            let bytes: usize = docs
                .iter()
                .map(|d| secantus_core::bsondoc::to_vec(d).map_or(usize::MAX / 2, |v| v.len()))
                .sum();
            if !allow_disk_use || docs.len() > 10_000 || bytes >= 100 * 1024 * 1024 {
                // The dynamic join's seeks are uncollated KeyStrings, under
                // a query collation too: its branch seeks only a key set no
                // collation changes. A hashed index's are of its hash, so
                // any local key can be written.
                match &index {
                    Some(_) if hashed => dynamic = true,
                    Some(_) if !sbe::seekable_keys(local_docs, &source) => return None,
                    Some(_) => dynamic = true,
                    None => nested = true,
                }
            }
        }
        joins.push(sbe::Join {
            index,
            nested,
            dynamic,
            namespace,
            local_field: local.to_string(),
            foreign_field: foreign.to_string(),
            as_field: as_field.to_string(),
            foreign: Some((
                crate::admin::collection_uuid_text(storage, db, from),
                docs.to_vec(),
            )),
        });
    }
    Some(joins)
}

/// The `getNext` calls of the stages that check for interrupt on their own
/// ([`sbe::Plan::interrupt_calls`]) in the slot-based plan mongod builds for
/// `[{$lookup: spec}]` over a plain scan of `coll` (the whole pipeline in the
/// query layer), pulled for `demand` rows (RM-1101). `None` for a spec this
/// server has not built a plan for. `rows`: the rows a find layer in front
/// handed over, in place of the collection's.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lookup_interrupt_calls(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    spec: &[Document],
    allow_disk_use: bool,
    collation: Option<&Collation>,
    demand: Option<usize>,
    rows: Option<&[Document]>,
) -> Option<Vec<i64>> {
    let t = target_in(storage, db, coll).ok()?;
    if !t.exists {
        return None;
    }
    let local = t.docs(storage).ok()?;
    let joins = lookup_joins(storage, db, spec, local, allow_disk_use, collation, None)?;
    let uuid = crate::admin::collection_uuid_text(storage, db, coll);
    let on = sbe::Front {
        parsed: parsed::parsed_query(&Document::new()),
        filter: None,
        skip: 0,
        limit: 0,
        spent: false,
        seek: None,
        range: None,
    };
    let plan = sbe::lookup_plan(
        &uuid, &on, &joins, true, collation, None, None, None, false, None,
    )?;
    // Behind a find layer, the rows it handed over are the plan's.
    Some(plan.interrupt_calls(rows.unwrap_or(local), demand))
}

/// [`lookup_interrupt_calls`] for the pings of the plan's joins
/// ([`sbe::Plan::hash_join_pings`]): `None` for a spec this server has not
/// built a plan for, or one with a join whose pings are not counted.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lookup_hash_pings(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    spec: &[Document],
    allow_disk_use: bool,
    collation: Option<&Collation>,
    demand: Option<usize>,
    rows: Option<&[Document]>,
) -> Option<i64> {
    let t = target_in(storage, db, coll).ok()?;
    if !t.exists {
        return None;
    }
    let local = t.docs(storage).ok()?;
    let joins = lookup_joins(storage, db, spec, local, allow_disk_use, collation, None)?;
    let uuid = crate::admin::collection_uuid_text(storage, db, coll);
    let on = sbe::Front {
        parsed: parsed::parsed_query(&Document::new()),
        filter: None,
        skip: 0,
        limit: 0,
        spent: false,
        seek: None,
        range: None,
    };
    let plan = sbe::lookup_plan(
        &uuid, &on, &joins, true, collation, None, None, None, false, None,
    )?;
    plan.hash_join_pings(rows.unwrap_or(local), demand)
}

/// How the slot-based engine joins a `$lookup` on a foreign field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JoinStrategy {
    /// The collection is not there: nothing is read.
    Missing,
    /// Each local document seeks an index.
    Seek,
    /// Each seeks an index whose collation is not the query's, or scans for
    /// a key the collation changes.
    Dynamic,
    Hash,
    Nested,
}

/// How mongod 8.2.11 joins `db.from` on `foreign` ([`lookup_joins`]).
pub(crate) fn join_strategy(
    storage: &dyn crate::storage::Storage,
    db: &str,
    from: &str,
    foreign: &str,
    allow_disk_use: bool,
    collation: Option<&Collation>,
) -> JoinStrategy {
    if !storage.collection_exists(db, from).unwrap_or(false) {
        return JoinStrategy::Missing;
    }
    let index = catalog_of_collection(storage, db, from)
        .ok()
        .and_then(|catalog| lookup_index(&catalog, foreign, collation));
    if index.as_ref().is_some_and(|ix| ix.seekable) {
        return JoinStrategy::Seek;
    }
    let small = storage
        .collection_sizes(db, from)
        .is_ok_and(|s| s.records <= 10_000 && s.data_size < 100 * 1024 * 1024);
    match index {
        _ if allow_disk_use && small => JoinStrategy::Hash,
        Some(_) => JoinStrategy::Dynamic,
        None => JoinStrategy::Nested,
    }
}

/// The index an indexed loop join of a `$lookup` on `foreign` seeks, as
/// mongod picks it (`determineForeignIndexForRightSideOfLookupPushdown`):
/// of the indexes that lead with the field and are btree or hashed, not
/// sparse and not partial (a hidden one is not in the catalog), those
/// whose collation is the query's first, then with the fewest fields, a
/// btree before a hashed one, then the lesser key pattern. One whose
/// collation is not the query's is named by the plan but not seeked: a hash
/// join. `None` when no index qualifies.
fn lookup_index(
    catalog: &[Arc<IndexInfo>],
    foreign: &str,
    collation: Option<&Collation>,
) -> Option<sbe::ForeignIndex> {
    let mut eligible: Vec<&Arc<IndexInfo>> = catalog
        .iter()
        .filter(|ix| {
            ix.key.keys().next().is_some_and(|first| first == foreign)
                && !ix.sparse
                && ix.partial.is_none()
                && ix.wildcard.is_none()
                && ix.geo.is_none()
                && ix.clustered.is_none()
                && ix.key.values().all(|v| {
                    crate::util::as_i64(v).is_some()
                        || matches!(v, Bson::Double(_))
                        || v.as_str() == Some("hashed")
                })
        })
        .collect();
    let hashed = |ix: &IndexInfo| ix.key.values().any(|v| v.as_str() == Some("hashed"));
    let matches = |ix: &IndexInfo| match (ix.collation.as_ref(), collation) {
        (None, None) => true,
        (Some(a), Some(b)) => a.same(b),
        _ => false,
    };
    eligible.sort_by(|a, b| {
        // An index whose collation is the query's comes first.
        matches(b)
            .cmp(&matches(a))
            .then(a.key.len().cmp(&b.key.len()))
            .then(hashed(a).cmp(&hashed(b)))
            .then_with(|| key_pattern_order(&a.key, &b.key))
    });
    let ix = eligible.first()?;
    Some(sbe::ForeignIndex {
        name: ix.name.clone(),
        key: ix.key.clone(),
        multikey: ix.is_multikey(),
        unique: ix.unique,
        seekable: matches(ix),
    })
}

/// `BSONObj::woCompare` of two key patterns, by value and then field name.
fn key_pattern_order(a: &Document, b: &Document) -> std::cmp::Ordering {
    for ((ka, va), (kb, vb)) in a.iter().zip(b.iter()) {
        let o = secantus_core::order::cmp(va, vb).then_with(|| ka.cmp(kb));
        if o != std::cmp::Ordering::Equal {
            return o;
        }
    }
    a.len().cmp(&b.len())
}

/// Under `queryFramework: "sbe"`, the `$addFields` / `$set` specs of a
/// pipeline whose query mongod runs in SBE with no stage pushed after it
/// but those (RM-542); `None` when its query is not run in SBE that way.
fn sbe_layer(
    storage: &dyn crate::storage::Storage,
    db: &str,
    s: &Shape,
    collation: Option<&Collation>,
    pipeline: &[Document],
) -> Option<Vec<Document>> {
    if crate::query_settings::framework() != Some(crate::query_settings::Framework::Sbe) {
        return None;
    }
    let stages: Vec<Bson> = pipeline.iter().cloned().map(Bson::Document).collect();
    let hoisted = hoist::hoist_matches(&stages);
    let n = sbe_pushdown(storage, db, &s.coll, &hoisted, s.hint.as_ref(), collation)?;
    let taken = pipeline.len().checked_sub(s.rest.len())?;
    let pushed = n.checked_sub(taken)?;
    s.rest[..pushed]
        .iter()
        .map(|st| {
            st.get_document("$addFields")
                .or_else(|_| st.get_document("$set"))
                .ok()
                .cloned()
        })
        .collect()
}

/// A slot-based plan ready to report, with the per-stage counts of the
/// classic stages after it.
struct Pushed<'a> {
    plan: &'a sbe::Plan,
    /// How many of the stages after the query the plan runs.
    pushed: usize,
    /// The classic stages the last of them leaves after the plan.
    tail: &'a [Document],
    is_cached: bool,
    docs: &'a [Document],
    stage_counts: &'a [i64],
    /// What the stages after the `$cursor` pulled from it, under a
    /// `$limit`; read only when no stage is pushed after the query.
    cursor_pulled: Option<i64>,
    stage_spills: &'a [secantus_core::memlimit::SpillReport],
    /// `allPlansExecution`, when a trial of more than one plan chose it.
    trials: Option<Vec<Bson>>,
}

/// What the sort and the `$group`s of a slot-based plan spilled in the
/// pipeline's own run, put on the stages they are, the last `$group`
/// outermost.
fn sbe_spills(stats: &mut Document, s: &Shape, p: &Pushed<'_>) {
    let mut spilled = s.rest[..p.pushed]
        .iter()
        .zip(p.stage_spills)
        .filter(|(stage, _)| {
            ["$group", "$count", "$sortByCount", "$bucket"]
                .iter()
                .any(|name| stage.contains_key(name))
        })
        .map(|(_, report)| report)
        .rev();
    // The query's own sort ran in the run of the first stage.
    let mut sorted = p.stage_spills.first().filter(|r| r.sort_spills > 0);
    let mut at = stats.get_document_mut("executionStages").ok();
    while let Some(stage) = at {
        if stage.get_str("stage") == Ok("sort") {
            if let Some(report) = sorted.take() {
                stage.insert("totalDataSizeSorted", num(report.sort_total_data_size));
                stage.insert("usedDisk", true);
                stage.insert("spills", num(report.sort_spills));
                stage.insert(
                    "spilledDataStorageSize",
                    num(report.sort_spilled_data_storage_size),
                );
                stage.insert("spilledBytes", num(report.sort_spilled_bytes));
                stage.insert("spilledRecords", num(report.sort_spilled_records));
            }
        }
        if stage.get_str("stage") == Ok("group") {
            let Some(report) = spilled.next() else {
                return;
            };
            if report.group_spills > 0 {
                stage.insert("usedDisk", true);
                stage.insert("spills", num(report.group_spills));
                stage.insert("spilledBytes", num(report.group_spilled_bytes));
                stage.insert("spilledRecords", num(report.group_spilled_records));
                stage.insert(
                    "spilledDataStorageSize",
                    num(report.group_spilled_data_storage_size),
                );
            }
        }
        let input = ["inputStage", "outerStage"]
            .into_iter()
            .find(|name| stage.contains_key(name));
        at = input.and_then(|name| stage.get_document_mut(name).ok());
    }
}

/// The slot-based plan's own `executionStats` and how many documents it
/// returned, with what it spilled in the pipeline's own run.
fn sbe_stats(s: &Shape, p: &Pushed<'_>, pull: sbe::Pull, all_plans: bool) -> (Document, i64) {
    let refused = p.stage_spills.first().and_then(|r| r.sort_refused_at);
    let refused = refused
        .filter(|_| s.sort.is_some())
        .and_then(|at| usize::try_from(at).ok());
    let (mut stats, n) =
        sbe::refusing_sort(refused, || p.plan.execution_stats(p.docs, pull, all_plans));
    sbe_spills(&mut stats, s, p);
    (stats, n)
}

/// The reply for a pipeline mongod runs in SBE: `explainVersion` "2", the
/// slot-based `winningPlan`, and the plan's own `executionStats`; under a
/// `$cursor` when classic stages follow it.
fn sbe_reply(
    r: &Request,
    planner: Document,
    p: &Pushed<'_>,
    verbosity: Verbosity,
    ctx: &mut CommandContext,
) -> HandlerResult {
    let s = &r.shape;
    let db = ctx.db_name.clone();
    let whole = s.rest.len() == p.pushed && p.tail.is_empty() && !union::nested();
    let mut qp = Document::new();
    for (k, v) in planner {
        if k == "maxIndexedOrSolutionsReached" && whole && !r.pipeline.is_empty() {
            qp.insert("optimizedPipeline", true);
        }
        if k == "winningPlan" {
            qp.insert(k, p.plan.winning_plan(p.is_cached));
        } else {
            qp.insert(k, v);
        }
    }
    let wanted = verbosity != Verbosity::QueryPlanner;
    let all_plans = verbosity == Verbosity::AllPlans;
    let mut reply = doc! { "explainVersion": "2" };
    if whole {
        reply.insert("queryPlanner", qp);
        if wanted {
            let pull = if r.pipeline.is_empty() {
                sbe::Pull::Find
            } else {
                sbe::Pull::Whole
            };
            let (mut stats, _) = sbe_stats(s, p, pull, all_plans);
            if let Some(trials) = p.trials.as_ref().filter(|_| all_plans) {
                stats.insert("allPlansExecution", trials.clone());
            }
            reply.insert("executionStats", stats);
        }
        reply.insert("command", r.echo.clone());
        reply.insert("serverInfo", server_info(ctx));
        reply.insert("serverParameters", server_parameters(true));
        reply.insert("ok", 1.0);
        return Ok(reply);
    }
    let mut cursor = doc! { "queryPlanner": qp };
    let mut pulled = None;
    if wanted {
        // What the `$cursor` handed over: the count of the last stage it
        // runs, as the stages after it pulled it.
        // With no stage pushed after the query (`queryFramework: "sbe"`,
        // RM-542), what the query itself produced.
        let handed = match p.pushed.checked_sub(1) {
            Some(last) => p.stage_counts.get(last).copied().unwrap_or(0),
            None => p.cursor_pulled.unwrap_or_else(|| {
                let (_, n) = p.plan.execution_stats(p.docs, sbe::Pull::Whole, false);
                n
            }),
        };
        let limit = s
            .rest
            .get(p.pushed)
            .filter(|_| p.tail.is_empty())
            .and_then(|st| st.get("$limit"))
            .and_then(as_i64);
        let (mut stats, produced) =
            sbe_stats(s, p, sbe::Pull::Batches { limit, handed }, all_plans);
        // A stage after the `$cursor` pulls its documents inside the
        // pipeline's own run, so an error in the pushed plan fails the
        // command; it is the plan's own `executionSuccess: false` only when
        // nothing follows (measured 8.2.11, 2026-12-13: `$group` on a
        // `$mod` of a string, then `$sort`).
        if stats.get_bool("executionSuccess") == Ok(false) {
            if let (Ok(code), Ok(message)) =
                (stats.get_i32("errorCode"), stats.get_str("errorMessage"))
            {
                return Err(err(code, &crate::util::error_code_name(code), message));
            }
        }
        if let Some(trials) = p.trials.as_ref().filter(|_| all_plans) {
            stats.insert("allPlansExecution", trials.clone());
        }
        // A plan that ran to the end handed over everything it produced.
        pulled = Some(handed.min(produced));
        cursor.insert("executionStats", stats);
    }
    let counted = |stage: &mut Document, n: i64| {
        stage.insert("nReturned", Bson::Int64(n));
        stage.insert("executionTimeMillisEstimate", Bson::Int64(0));
    };
    let mut first = doc! { "$cursor": cursor };
    if let Some(n) = pulled {
        counted(&mut first, n);
    }
    let mut stages = vec![Bson::Document(first)];
    for listed in p.tail {
        let mut listed = listed.clone();
        // The sort a `$sortByCount` or `$bucket` ends with sorted what the
        // stage ran in the pipeline's own run: its memory is that run's.
        if let Some(spilled) = p.pushed.checked_sub(1).and_then(|i| p.stage_spills.get(i)) {
            if listed.contains_key("$sort") {
                spill_fields(&mut listed, spilled);
            }
        }
        if let Some(n) = p.pushed.checked_sub(1).and_then(|i| p.stage_counts.get(i)) {
            counted(&mut listed, *n);
        }
        stages.push(Bson::Document(listed));
    }
    let taken = r.pipeline.len() - s.rest.len();
    let source = Bson::String(s.coll.clone());
    for (i, stage) in s.rest.iter().enumerate().skip(p.pushed) {
        for mut listed in shape::listed_stage(stage, &db) {
            if let Some(spilled) = p.stage_spills.get(i) {
                spill_fields(&mut listed, spilled);
            }
            if let Some(n) = p.stage_counts.get(i) {
                let input = &r.pipeline[..taken + i];
                let behind =
                    sub_stages::Behind::of(stage, &s.rest[i + 1..], &p.stage_counts[i + 1..]);
                sub_stages::fill(
                    ctx,
                    &source,
                    input,
                    &s.options,
                    stage,
                    &mut listed,
                    behind.as_ref(),
                )?;
                counted(&mut listed, *n);
            }
            stages.push(Bson::Document(listed));
        }
    }
    shape::fold_sort_limits(&mut stages);
    reply.insert("stages", stages);
    reply.insert("serverInfo", server_info(ctx));
    reply.insert("serverParameters", server_parameters(false));
    reply.insert("command", r.echo.clone());
    reply.insert("ok", 1.0);
    Ok(reply)
}

/// The stages a `count` or `distinct` on a view adds after its `$match`.
fn view_tail(kind: &Kind) -> Vec<Document> {
    match kind {
        Kind::Count => vec![doc! { "$count": "count" }],
        Kind::Distinct(key) => vec![
            doc! { "$replaceRoot": { "newRoot": {
                "_internalUnwoundArray": { "$_internalFindAllValuesAtPath": key.clone() }
            } } },
            doc! { "$unwind": {
                "path": "$_internalUnwoundArray",
                "preserveNullAndEmptyArrays": true,
            } },
            doc! { "$group": {
                "_id": Bson::Null,
                "distinct": { "$addToSet": "$_internalUnwoundArray" },
            } },
        ],
        _ => vec![],
    }
}

/// A read on a view is an aggregate on what the view reads: the view's
/// pipeline, then the read's own stages. mongod plans, and echoes, that.
fn through_view(
    s: &Shape,
    own: Vec<Document>,
    settings: bool,
    ctx: &CommandContext,
) -> Result<Request, CommandError> {
    let storage = ctx.storage()?;
    let mut base = s.coll.clone();
    let written = own.len();
    let mut pipeline = own;
    let mut collation = doc! { "locale": "simple" };
    for _ in 0..20 {
        let options = storage
            .get_collection_options(&ctx.db_name, &base)
            .unwrap_or_default();
        let Ok(on) = options.get_str("viewOn") else {
            break;
        };
        if let Ok(c) = options.get_document("collation") {
            collation = c.clone();
        }
        let mut whole: Vec<Document> = options
            .get_array("viewPipeline")
            .map(|p| p.iter().filter_map(Bson::as_document).cloned().collect())
            .unwrap_or_default();
        whole.extend(pipeline);
        pipeline = whole;
        base = on.to_string();
    }
    let mut shape = shape::find(&base, &doc! { "find": base.clone() })?;
    shape.hint = s.hint.clone();
    shape.options = s.options.clone();
    let stages: Vec<Bson> = pipeline.iter().cloned().map(Bson::Document).collect();
    crate::pipeline_limits::check_written(stages.len() - written)?;
    crate::pipeline_limits::check_views(storage, &ctx.db_name, &stages)?;
    crate::pipeline_limits::check_parsed(&stages)?;
    let pipeline: Vec<Document> = hoist::hoist_matches(&shape::desugared(&stages))
        .into_iter()
        .filter_map(|b| match b {
            Bson::Document(d) => Some(d),
            _ => None,
        })
        .collect();
    shape::absorb(&mut shape, &pipeline);
    let mut echo = doc! {
        "aggregate": base,
        "pipeline": stages,
        "cursor": {},
        "collation": collation,
    };
    if settings {
        echo.insert("querySettings", Document::new());
    }
    Ok(Request {
        shape,
        echo,
        pipeline,
        geo_near: None,
    })
}

fn refuse_view(coll: &str, ctx: &CommandContext) -> Result<(), CommandError> {
    let storage = ctx.storage()?;
    if crate::views::is_view(storage, &ctx.db_name, coll) {
        return Err(err(
            166,
            "CommandNotSupportedOnView",
            format!(
                "Namespace {}.{coll} is a view, not a collection",
                ctx.db_name
            ),
        ));
    }
    Ok(())
}

/// The command with its collection swapped for one that does not exist.
/// What depends on the real collection's indexes is checked by the planner.
fn dry(inner: &Document, name: &str) -> Document {
    let mut out = inner.clone();
    out.insert(name, DRY);
    for field in ["hint", "min", "max"] {
        out.remove(field);
    }
    // Looked at as the command runs, which an explained `distinct` does not.
    if name == "distinct" {
        out.remove("sampleId");
    }
    out
}

/// The outcome of a dry run (`run`) of a query whose `$text` is refused with
/// `problem` in the namespace the command reads: the refusal, where the run
/// was refused naming [`DRY`] (RM-951). Where it is not refused the dry
/// namespace has a text index too.
fn naming_the_namespace(
    problem: Option<(i32, String)>,
    run: impl FnOnce() -> Result<(), CommandError>,
) -> Result<(), CommandError> {
    let _index = crate::text::dry_index(problem.is_none().then_some(DRY));
    match (run(), problem) {
        (Err(e), Some(problem)) if e.code == 27 && e.errmsg.ends_with(&format!(".{DRY}')")) => {
            Err(text_error(problem))
        }
        (outcome, _) => outcome,
    }
}

fn text_error((code, message): (i32, String)) -> CommandError {
    err(code, &crate::util::error_code_name(code), message)
}

/// `explain`.
/// `explain`, with the explained query's `queryShapeHash` after its plan
/// (`queryPlanner`, `executionStats` or `stages`), where mongod 8.2.1 puts
/// it (RM-358).
pub fn explain(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    // What an explained read takes, for `top` and `latencyStats`: an
    // aggregate's namespaces, and a view's as an aggregate of it. (An
    // aggregate's own `explain: true` has counted its already.)
    let _accesses = ctx
        .storage()
        .ok()
        .filter(|_| !doc.contains_key("$inline"))
        .zip(doc.get_document("explain").ok())
        .and_then(|(storage, inner)| {
            let (name, coll) = inner.iter().next()?;
            let coll = coll.as_str()?;
            let pipeline = match name.as_str() {
                "aggregate" => inner.get_array("pipeline").ok()?.as_slice(),
                "find" | "count" | "distinct"
                    if crate::views::is_view(storage, &ctx.db_name, coll) =>
                {
                    &[]
                }
                _ => return None,
            };
            Some(crate::topstats::reads(|| {
                crate::opdebug::read_namespaces(storage, &ctx.db_name, Some(coll), pipeline)
            }))
        });
    let reply = explain_reply(doc, ctx)?;
    if let (Ok(storage), Ok(inner)) = (ctx.storage(), doc.get_document("explain")) {
        looks::note(storage, &ctx.db_name, inner);
    }
    let Some(shape) = doc
        .get_document("explain")
        .ok()
        .and_then(|inner| crate::query_shape::hash(&ctx.db_name, inner))
    else {
        return Ok(reply);
    };
    let after = ["executionStats", "queryPlanner", "stages"]
        .into_iter()
        .find(|k| reply.contains_key(*k));
    let mut out = Document::new();
    for (k, v) in reply {
        let here = after == Some(k.as_str());
        out.insert(k, v);
        if here {
            out.insert("queryShapeHash", shape.clone());
        }
    }
    Ok(out)
}

/// An `explain` request, parsed.
pub(crate) struct Parsed {
    inner: Document,
    verbosity: Verbosity,
    inline: bool,
    name: String,
}

/// Parse an `explain` as mongod's parser does before the command runs --
/// and so before it takes a lock (RM-185): its own fields, then the
/// explained command's name and namespace. Every error here is one mongod
/// answers having taken no lock.
pub(crate) fn parse(doc: &Document, db: &str) -> Result<Parsed, CommandError> {
    let verbosity = verbosity_of(doc)?;
    let inner = match doc.get("explain") {
        None | Some(Bson::Null) => {
            return Err(err(
                40414,
                "IDLFailedToParse",
                "BSON field 'explain.explain' is missing but a required field",
            ))
        }
        Some(Bson::Document(d)) => d.clone(),
        Some(other) => {
            return Err(err(
                14,
                "TypeMismatch",
                format!(
                    "BSON field 'explain.explain' is the wrong type '{}', expected type 'object'",
                    bson_type_name(other)
                ),
            ))
        }
    };
    // An aggregate's own `explain: true` arrives here marked.
    let inline = doc.contains_key("$inline");
    let name = inner.keys().next().cloned().unwrap_or_default();
    if let Ok(other) = inner.get_str("$db") {
        if other != db {
            return Err(err(
                73,
                "InvalidNamespace",
                format!("Mismatched $db in explain command. Expected {db} but got {other}"),
            ));
        }
    }
    if name == "find" && inner.contains_key("$db") {
        return Err(err(
            40413,
            "IDLDuplicateField",
            "BSON field 'FindCommandRequest.$db' is a duplicate field",
        ));
    }
    let lowered = name.to_ascii_lowercase();
    // The explained command's options are parsed as its own are, and what
    // they mean together is not looked at: it does not run.
    if matches!(
        lowered.as_str(),
        "aggregate"
            | "count"
            | "delete"
            | "distinct"
            | "find"
            | "findandmodify"
            | "insert"
            | "mapreduce"
            | "update"
    ) {
        if let Err(refused) = crate::generic::check_explained(&inner, &name) {
            return Err(crate::generic::first_refusal(
                &inner,
                &name,
                refused,
                |sent| crate::parse_explained(&name, sent, db),
            ));
        }
        if lowered == "mapreduce" {
            crate::generic::refuse_raw_data(&inner, &name)?;
        }
    }
    match name.as_str() {
        "find" | "count" | "distinct" => {
            collection(&inner, &name, db)?;
        }
        // mongod parses an explained write in full before it explains it:
        // its fields first, then the namespace, then the batch's size, and
        // an `insert` it then refuses to explain (RM-432, measured 8.2.11).
        "insert" | "update" | "delete" => {
            if let Some(problem) = crate::crud::write_parse_problem(&name, &inner, None) {
                if problem.code == 16 {
                    collection(&inner, &name, db)?;
                }
                return Err(problem);
            }
            collection(&inner, &name, db)?;
            if name == "insert" {
                return Err(unexplainable(&name));
            }
        }
        "aggregate" => {}
        _ if lowered == "findandmodify" || lowered == "mapreduce" => {
            collection(&inner, &name, db)?;
        }
        other => return Err(unexplainable(other)),
    }
    Ok(Parsed {
        inner,
        verbosity,
        inline,
        name,
    })
}

/// mongod's refusal of an explained command it does not explain.
/// [`parse`], as the dispatcher runs it ahead of the command: the explained
/// command's name and body, which the dispatcher parses next, or `None` for
/// a command mongod knows and cannot explain, which it refuses as the
/// `explain` runs (`{explain: {insert: ...}}` is logged and counts as a
/// connection's first command, measured 8.2.11, RM-386). An `explain` of an
/// `explain` is refused as it parses, taking no lock (RM-185).
pub(crate) fn parse_ahead(
    doc: &Document,
    db: &str,
) -> Result<Option<(String, Document)>, CommandError> {
    match parse(doc, db) {
        Ok(parsed) => Ok(Some((parsed.name, parsed.inner))),
        Err(e) if e.code == 20 && !explains_an_explain(doc) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `metrics.operatorCounters` counts what an explained command mentions, as
/// when it runs.
fn count_operators(storage: &dyn crate::Storage, db: &str, inner: &Document, shape: &Shape) {
    use crate::operator_counters as counters;
    let statement = |list: &str| inner.get_array(list).ok()?.first()?.as_document();
    let plain = |s: &Document| !s.contains_key("hint") && !s.contains_key("collation");
    if let Some(s) = statement("updates") {
        return counters::write(&shape.filter, s.get("u"), plain(s));
    }
    if let Some(s) = statement("deletes") {
        return counters::write(&shape.filter, None, plain(s));
    }
    if matches!(shape.kind, Kind::Update { .. } | Kind::Delete { .. }) {
        return counters::write(&shape.filter, inner.get("update"), plain(inner));
    }
    let find = matches!(shape.kind, Kind::Find);
    if find {
        counters::filter(&shape.filter);
    }
    if crate::views::is_view(storage, db, &shape.coll) {
        let mut own = shape::find_as_pipeline(shape);
        own.extend(view_tail(&shape.kind));
        let own: Vec<Bson> = own.into_iter().map(Bson::Document).collect();
        counters::aggregation(Some(storage), db, Some(&shape.coll), &own);
    } else if find && crate::ts_store::layout_of(storage, db, &shape.coll).is_some() {
        let own: Vec<Bson> = shape::find_as_pipeline(shape)
            .into_iter()
            .map(Bson::Document)
            .collect();
        counters::aggregation(Some(storage), db, Some(&shape.coll), &own);
    }
}

fn explains_an_explain(doc: &Document) -> bool {
    doc.get_document("explain")
        .ok()
        .and_then(|inner| inner.keys().next())
        .is_some_and(|name| name == "explain")
}

fn unexplainable(name: &str) -> CommandError {
    if name == "explain" {
        err(20, "IllegalOperation", "Explain cannot explain itself.")
    } else if known_command(name) {
        err(
            20,
            "IllegalOperation",
            format!("Cannot explain cmd: {name}"),
        )
    } else {
        err(
            59,
            "CommandNotFound",
            format!("Explain failed due to unknown command: {name}"),
        )
    }
}

fn explain_reply(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    // The explained command's `let` (and `$$NOW`), which mongod folds into
    // its `$expr` before it plans (RM-813).
    let let_field = doc.get_document("explain").ok().and_then(|i| i.get("let"));
    let vars = crate::util::command_let_vars(let_field, ctx);
    let _constant_vars = secantus_core::expr_rewrite::constant_vars(&vars);
    let _budgets = secantus_core::memlimit::with_budgets(crate::aggregate::budgets_of(ctx));
    let _spill =
        secantus_core::spill_table::with_tables(ctx.storage().ok().and_then(|s| s.spill_tables()));
    let Parsed {
        inner,
        verbosity,
        inline,
        name,
    } = parse(doc, &ctx.db_name)?;
    let db = ctx.db_name.clone();
    let echo = shape::echo(&inner, &db);
    // The views the explained read resolves are on the explain's line
    // (RM-362, measured 8.2.1). mongod resolves them for a `count` or an
    // `aggregate` before it parses the command, and for a `find` or a
    // `distinct` after: one of those that does not parse is refused naming
    // the view, with no `resolvedViews` (measured 8.2.11, RM-483).
    let note_views = |ctx: &CommandContext| {
        if let (Ok(storage), Some(Bson::String(coll))) = (ctx.storage(), inner.get(&name)) {
            let pipeline = inner
                .get_array("pipeline")
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            crate::opdebug::note_resolved_views(storage, &db, Some(coll), pipeline);
        }
    };
    if matches!(name.as_str(), "count" | "aggregate") {
        note_views(ctx);
    }
    if let (Ok(storage), Ok(pipeline)) = (ctx.storage(), inner.get_array("pipeline")) {
        crate::pipeline_limits::check_views(storage, &db, pipeline)?;
    }

    let lowered = name.to_ascii_lowercase();
    let shape = match name.as_str() {
        "find" => {
            let coll = collection(&inner, "find", &db)?;
            let filter = crate::util::doc_field(&inner, "filter");
            let problem = crate::crud::parsed_text_problem(ctx.storage()?, &db, &coll, &filter);
            let outcome = naming_the_namespace(problem, || {
                validate(crate::find::find, &dry(&inner, "find"), ctx)
            });
            // `dry` left these out, and no plan need look at them. A find is
            // parsed (`find::parse`) and its `$natural` hint checked ahead of
            // what else its run refuses.
            crate::find::parse(&inner, &db)?;
            crate::find::require_same_bounds(&inner)?;
            crate::argtypes::require_natural_hint(crate::argtypes::given_hint(&inner))?;
            outcome?;
            let beside = crate::text::read_problem(
                &filter,
                crate::argtypes::given_hint(&inner),
                inner.get_document("sort").ok(),
                false,
            );
            if let Some(refused) = beside {
                return Err(text_error(refused));
            }
            let mut s = shape::find(&coll, &inner)?;
            s.plan_tailable(ctx.storage()?, &db)
                .map_err(command_error)?;
            note_views(ctx);
            s
        }
        "count" => {
            let coll = collection(&inner, "count", &db)?;
            // `dry` left the hint out, and its collection is not there, so
            // it counted 0. mongod checks a `$natural` hint first; of a
            // view or a time-series collection it explains the count
            // whatever the hint's value, but refuses the hint ahead of a
            // `$text`'s 27 (measured 8.2.11, 2026-12-01).
            let natural =
                || crate::argtypes::require_natural_hint(crate::argtypes::given_hint(&inner));
            let resolved = ctx
                .storage()?
                .get_collection_options(&db, &coll)
                .is_ok_and(|o| o.contains_key("viewOn") || o.contains_key("timeseries"));
            if !resolved {
                natural()?;
            }
            validate(crate::crud::count, &dry(&inner, "count"), ctx)?;
            let s = shape::count(&coll, &inner)?;
            let refused = crate::crud::count_text_problem(
                ctx.storage()?,
                &db,
                &coll,
                &s.filter,
                crate::argtypes::given_hint(&inner).is_some_and(|h| !matches!(h, Bson::Null)),
                true,
            )?;
            if let Some(refused) = refused {
                if refused.0 == 27 {
                    natural()?;
                }
                return Err(text_error(refused));
            }
            s
        }
        "distinct" => {
            let coll = collection(&inner, "distinct", &db)?;
            let s = shape::distinct(&coll, &inner)?;
            let problem = crate::crud::parsed_text_problem(ctx.storage()?, &db, &coll, &s.filter);
            naming_the_namespace(problem, || {
                validate(crate::distinct::distinct, &dry(&inner, "distinct"), ctx)
            })?;
            note_views(ctx);
            s
        }
        "aggregate" => {
            let reply = aggregate(&inner, echo, inline, verbosity, ctx)?;
            return Ok(union::explain_unions(reply, &inner, verbosity, ctx));
        }
        "update" | "delete" => {
            let coll = collection(&inner, &name, &db)?;
            let s = if name == "update" {
                shape::update(&coll, &inner)?
            } else {
                shape::delete(&coll, &inner)?
            };
            refuse_view(&coll, ctx)?;
            // mongod refuses an explained update of a time-series collection
            // as it refuses the update, ahead of its filter (RM-1017,
            // measured 8.2.11).
            if name == "update" {
                let fields = ctx
                    .storage()?
                    .get_collection_options(&db, &coll)
                    .ok()
                    .and_then(|o| crate::timeseries::Fields::of(&o));
                let statement = inner
                    .get_array("updates")
                    .ok()
                    .and_then(|u| u.first()?.as_document());
                if let (Some(fields), Some(statement)) = (fields, statement) {
                    if let Some(problem) = crate::timeseries::update_problem(statement, &fields) {
                        return Err(err(72, "InvalidOptions", problem));
                    }
                }
            }
            s
        }
        _ if lowered == "findandmodify" => {
            crate::generic::refuse_buckets_flag(&inner)?;
            let coll = collection(&inner, &name, &db)?;
            let s = shape::find_and_modify(&coll, &inner)?;
            refuse_view(&coll, ctx)?;
            s
        }
        // mongod explains a map/reduce by running its JavaScript; with no
        // engine it refuses as it refuses the command (`--noscripting`
        // 8.2.11, 2026-10-20).
        _ if lowered == "mapreduce" => {
            let coll = collection(&inner, &name, &db)?;
            return Err(err(
                31264,
                "Location31264",
                format!(
                    "Executor error during MapReduce command on namespace: {db}.{coll} :: \
                     caused by :: Cannot run server-side javascript without the javascript \
                     engine enabled"
                ),
            ));
        }
        other => return Err(unexplainable(other)),
    };
    let storage = ctx.storage()?;
    // A write has no dry run to refuse its filter, or its `$text`.
    if matches!(shape.kind, Kind::Update { .. } | Kind::Delete { .. }) {
        let constants = inner
            .get_array("updates")
            .ok()
            .and_then(|u| u.first()?.as_document()?.get_document("c").ok());
        let bound: Vec<String> = [inner.get_document("let").ok(), constants]
            .into_iter()
            .flatten()
            .flat_map(|d| d.keys().cloned())
            .collect();
        // The `let` (and an update's `c`) is folded in, as when it runs
        // (RM-1055).
        let mut stmt_vars = vars.clone();
        for (name, value) in constants.into_iter().flatten() {
            stmt_vars.insert(name.clone(), value.clone());
        }
        let found =
            crate::argtypes::expression_problem_in_filter_with(&shape.filter, &bound, &stmt_vars);
        if let Some((code, message)) = found {
            return Err(err(code, &crate::util::error_code_name(code), message));
        }
        if let Some(refused) =
            crate::crud::text_query_problem(storage, &db, &shape.coll, &shape.filter)
        {
            return Err(text_error(refused));
        }
    }
    // A `find` of a view or a time-series collection becomes an aggregation,
    // and what that does not take is refused as the `find` itself is.
    if matches!(shape.kind, Kind::Find)
        && storage
            .get_collection_options(&db, &shape.coll)
            .is_ok_and(|o| o.contains_key("viewOn") || o.contains_key("timeseries"))
    {
        if let Some(refused) = crate::find::aggregation_refusal(&inner) {
            return Err(refused);
        }
    }
    count_operators(storage, &db, &inner, &shape);
    let request = if crate::views::is_view(storage, &db, &shape.coll) {
        // A view's read is an aggregation whose leading `$match` holds the
        // filter, where a near operator cannot sort: refused as the
        // aggregation would refuse it (5626500, 8.2.11, RM-1053).
        if matches!(shape.kind, Kind::Find) {
            if let Some((code, message)) = crate::near::misplaced_near(&shape.filter) {
                return Err(err(code, &crate::util::error_code_name(code), message));
            }
        }
        let mut own = shape::find_as_pipeline(&shape);
        own.extend(view_tail(&shape.kind));
        let settings = !matches!(shape.kind, Kind::Count);
        through_view(&shape, own, settings, ctx)?
    } else {
        Request {
            shape,
            echo,
            pipeline: vec![],
            geo_near: None,
        }
    };
    reply_for(&request, verbosity, ctx)
}

/// mongod runs the pipeline for `executionStats`, and a stage's error on a
/// document is then the command's, not an explain document, unless the
/// slot-based engine ran all of it (measured 8.2.11, 2026-12-29).
fn aggregate(
    inner: &Document,
    echo: Document,
    inline: bool,
    verbosity: Verbosity,
    ctx: &mut CommandContext,
) -> HandlerResult {
    let outer = RUN_FAILED.with(|failed| failed.replace(false));
    let _disk_use =
        secantus_core::memlimit::allow_disk_use(inner.get_bool("allowDiskUse").unwrap_or(true));
    let listed = listed_aggregate(inner, echo, inline, verbosity, ctx);
    let failed = RUN_FAILED.with(|failed| failed.replace(outer));
    // A plan that ran the whole pipeline in the slot-based engine says so
    // itself.
    let told = listed.as_ref().is_ok_and(|reply| {
        reply
            .get_document("executionStats")
            .is_ok_and(|stats| stats.get_bool("executionSuccess") == Ok(false))
    });
    if failed && !told && verbosity != Verbosity::QueryPlanner && listed.is_ok() {
        let mut run = inner.clone();
        run.remove("explain");
        if let Some(Bson::Array(stages)) = run.get_mut("pipeline") {
            stages.retain(|s| {
                s.as_document()
                    .is_some_and(|s| !s.contains_key("$out") && !s.contains_key("$merge"))
            });
        }
        run_for_its_error(run, ctx)?;
    }
    listed
}

/// Runs `command`, an `aggregate`, for the error it ends with: the
/// executor's own, without the "Executor error during aggregate command" a
/// run of it says (measured 8.2.11).
fn run_for_its_error(mut command: Document, ctx: &mut CommandContext) -> Result<(), CommandError> {
    command.insert("cursor", doc! { "batchSize": i32::MAX });
    let reply = order::uncounted(|| crate::aggregate::aggregate_inline(&command, ctx)).map_err(
        |mut e| {
            if let Some((_, cause)) = e
                .errmsg
                .strip_prefix("Executor error during aggregate command on namespace: ")
                .and_then(|rest| rest.split_once(" :: caused by :: "))
            {
                e.errmsg = cause.to_string();
            }
            e
        },
    )?;
    let cursor = reply.get_document("cursor").ok();
    if let Some(id) = cursor
        .and_then(|c| c.get("id"))
        .and_then(as_i64)
        .filter(|id| *id != 0)
    {
        if let Ok(cursors) = ctx.cursors() {
            cursors.kill(&[id]);
        }
    }
    Ok(())
}

fn listed_aggregate(
    inner: &Document,
    mut echo: Document,
    inline: bool,
    verbosity: Verbosity,
    ctx: &mut CommandContext,
) -> HandlerResult {
    if inner.contains_key("explain") && !inline {
        return Err(err(
            9,
            "FailedToParse",
            "The 'explain' option is illegal when a explain verbosity is also provided",
        ));
    }
    // An explained aggregate takes no write concern, whatever it says and
    // however the explain was asked for (mongod's wording, space and all).
    if !matches!(inner.get("writeConcern"), None | Some(Bson::Null)) {
        return Err(err(
            9,
            "FailedToParse",
            "Aggregation explain does not support the'writeConcern' option",
        ));
    }
    let storage = ctx.storage()?;
    crate::collection_uuid::aggregate_problem(inner, &ctx.db_name, storage)?;
    let pipeline: Vec<Document> = match inner.get("pipeline") {
        None => {
            return Err(err(
                40414,
                "IDLFailedToParse",
                "BSON field 'aggregate.pipeline' is missing but a required field",
            ))
        }
        Some(Bson::Array(a)) if a.iter().all(|s| matches!(s, Bson::Document(_))) => {
            a.iter().filter_map(Bson::as_document).cloned().collect()
        }
        Some(_) => {
            return Err(err(
                14,
                "TypeMismatch",
                "A pipeline must be an array of objects",
            ))
        }
    };
    // The command's own checks: over no documents, and without the stage
    // that would write.
    let mut checked = inner.clone();
    checked.remove("explain");
    let reads: Vec<Bson> = pipeline
        .iter()
        .filter(|s| !s.contains_key("$out") && !s.contains_key("$merge"))
        .cloned()
        .map(Bson::Document)
        .collect();
    checked.insert("pipeline", reads);
    if !checked.contains_key("cursor") {
        checked.insert("cursor", Document::new());
    }
    let target_coll = match inner.get("aggregate") {
        Some(Bson::String(coll)) => Some(coll.clone()),
        _ => None,
    };
    if let Some(coll) = &target_coll {
        checked.insert("aggregate", DRY);
        // As in the `aggregate`, a view and a time-series collection read on
        // without the option.
        if crate::views::is_view(ctx.storage()?, &ctx.db_name, coll)
            || crate::ts_store::layout_of(ctx.storage()?, &ctx.db_name, coll).is_some()
        {
            checked.remove("sampleId");
        }
    }
    let plan_cache_stats = pipeline
        .first()
        .is_some_and(|s| s.contains_key("$planCacheStats"));
    // mongod refuses a `$sampleRate` it cannot parse when it parses the
    // pipeline; the dry run reads no document for the matcher to meet it
    // with (measured 8.2.11, RM-663).
    for filter in pipeline
        .iter()
        .filter_map(|s| s.get_document("$match").ok())
    {
        secantus_core::query::check_sample_rates(filter).map_err(crate::ts_store::match_error)?;
    }
    let problem = match &target_coll {
        Some(coll) => {
            let whole: Vec<Bson> = pipeline.iter().cloned().map(Bson::Document).collect();
            crate::aggregate::text_match_problem(ctx.storage()?, &ctx.db_name, coll, &whole)?
        }
        None => None,
    };
    let outcome = naming_the_namespace(problem, || {
        let outer = CHECKING.with(|c| c.replace(true));
        let checked = validate(crate::aggregate::aggregate, &checked, ctx);
        CHECKING.with(|c| c.set(outer));
        checked
    });
    match outcome {
        // The dry run's namespace is not there, which is all a `$collStats`
        // stage is saying when it cannot read its count or its sizes.
        Err(e) if e.code == 26 && e.errmsg.contains("in $collStats stage") => {}
        // Nor a plan cache for `$planCacheStats` to read, which `explain`
        // lists without reading it (RM-466).
        Err(e) if e.code == 50933 && plan_cache_stats => {}
        // Nor a geo index for `$geoNear` to find there: the stage's own
        // arguments were checked before it looked (RM-552).
        Err(e)
            if e.code == 26
                && e.errmsg.starts_with("$geoNear requires a geo index")
                && e.errmsg.ends_with(&format!(".{DRY} does not exist")) => {}
        other => other?,
    }
    // The stage that would write is parsed too.
    for stage in pipeline
        .iter()
        .filter(|s| s.contains_key("$out") || s.contains_key("$merge"))
    {
        let source = crate::stage_parse::Source {
            db: &ctx.db_name,
            coll: target_coll.as_deref(),
            view: false,
        };
        crate::stage_parse::stage(&Bson::Document(stage.clone()), source)?;
    }
    // A leading `$geoNear` no index can plan is refused as the aggregate
    // refuses it (a hint plans the index it names).
    if let (Some(coll), Some(spec)) = (
        &target_coll,
        pipeline.first().and_then(|s| s.get("$geoNear")),
    ) {
        let storage = ctx.storage()?;
        let collation = crate::util::effective_collation(storage, &ctx.db_name, coll, inner)?;
        let _active = secantus_core::collation::activate(collation.as_ref());
        match crate::argtypes::given_hint(inner) {
            None => crate::aggregate::check_geo_near_plan(spec, &ctx.db_name, coll, storage)?,
            Some(hint)
                if storage
                    .collection_exists(&ctx.db_name, coll)
                    .unwrap_or(true) =>
            {
                crate::aggregate::check_geo_near_hint(spec, hint, &ctx.db_name, coll, storage)?;
            }
            Some(_) => {}
        }
    }
    // mongod runs the pipeline for `executionStats`, and a window
    // function's run-time error is the executor's, not an explain
    // document (measured 8.2.11: codes 2, 5423900, 5624903; RM-617), as is
    // a new root that is not a document (40228, RM-659).
    if verbosity != Verbosity::QueryPlanner
        && target_coll.is_some()
        && pipeline.iter().any(|s| {
            s.contains_key("$setWindowFields")
                || s.contains_key("$replaceRoot")
                || s.contains_key("$replaceWith")
        })
    {
        let mut run = checked.clone();
        run.insert(
            "aggregate",
            inner.get("aggregate").cloned().unwrap_or(Bson::Null),
        );
        run_for_its_error(run, ctx)?;
    }
    let written: Vec<Bson> = pipeline.iter().cloned().map(Bson::Document).collect();
    crate::operator_counters::aggregation(
        ctx.storage().ok(),
        &ctx.db_name,
        target_coll.as_deref(),
        &written,
    );
    let db = ctx.db_name.clone();
    if inline {
        echo = inner.clone();
        echo.insert("$db", db.clone());
    }
    // A change stream reads the oplog, through the stages it expands into.
    if pipeline
        .first()
        .is_some_and(|s| s.contains_key("$changeStream"))
    {
        return change_stream::reply(inner, &pipeline, echo, verbosity, ctx);
    }
    let storage = ctx.storage()?;
    // `$score`, `$rankFusion` and `$scoreFusion` as the stages that run
    // them, which `explain` lists as the stages mongod desugars them into
    // (RM-200).
    let mut pipeline = pipeline;
    if let Some(coll) = &target_coll {
        let staged: Vec<Bson> = pipeline.iter().cloned().map(Bson::Document).collect();
        if crate::hybrid::mentions_hybrid(&staged) && !crate::views::is_view(storage, &db, coll) {
            let vars = inner
                .get_document("let")
                .map(|d| d.keys().cloned().collect());
            let vars: Vec<String> = vars.unwrap_or_default();
            pipeline = crate::hybrid::prepare_for_explain(staged, Some(coll), Some(&vars))?
                .into_iter()
                .filter_map(|s| match s {
                    Bson::Document(d) => Some(d),
                    _ => None,
                })
                .collect();
        }
    }
    // `$planCacheStats` reads the collection's plan cache, not its
    // documents, through no view (measured 8.2.11).
    let own_source = plan_cache_stats || pipeline.first().is_some_and(shape::own_source);
    let Some(coll) = target_coll.filter(|_| !own_source) else {
        let target = inner.get("aggregate").cloned().unwrap_or(Bson::Int32(1));
        return own_source_reply(&target, &pipeline, echo, verbosity, ctx);
    };
    let mut s = shape::find(&coll, &doc! { "find": coll.clone() })?;
    s.hint = crate::argtypes::given_hint(inner).cloned();
    if let Some(c) = inner.get("collation") {
        s.options.insert("collation", c.clone());
    }
    if let Some(vars) = inner.get("let") {
        s.options.insert("let", vars.clone());
    }
    let request = if crate::views::is_view(storage, &db, &coll) {
        let request = through_view(&s, pipeline, false, ctx)?;
        // A view a search defines.
        if request.pipeline.first().is_some_and(shape::own_source) {
            let target = Bson::String(request.shape.coll);
            return own_source_reply(&target, &request.pipeline, request.echo, verbosity, ctx);
        }
        request
    } else {
        // The pipeline as mongod reorders it, which the per-stage counts
        // run a prefix of.
        let staged: Vec<Bson> = pipeline.into_iter().map(Bson::Document).collect();
        let pipeline: Vec<Document> = hoist::hoist_matches(&shape::desugared(&staged))
            .into_iter()
            .filter_map(|b| match b {
                Bson::Document(d) => Some(d),
                _ => None,
            })
            .collect();
        // A leading `$geoNear` is the query layer's: mongod plans its
        // query and near leaf as a `$geoNearCursor`, and the stages after
        // it run in the pipeline (measured 8.2.11, RM-787).
        let geo_near = pipeline
            .first()
            .and_then(|st| st.get_document("$geoNear").ok())
            .and_then(|spec| crate::aggregate::geo_near_cursor_query(spec, &db, &coll, storage));
        let geo_near = match geo_near {
            Some((filter, parsed)) => {
                s.filter = filter;
                s.rest = pipeline[1..].to_vec();
                Some(parsed)
            }
            None => {
                shape::absorb(&mut s, &pipeline);
                None
            }
        };
        Request {
            shape: s,
            echo,
            pipeline,
            geo_near,
        }
    };
    let whole: Vec<Bson> = (request.pipeline.iter().cloned())
        .map(Bson::Document)
        .collect();
    let storage = ctx.storage()?;
    crate::aggregate::nested_meta_sort_problem(storage, &db, &request.shape.coll, &whole, None)?;
    if let Err(e) = crate::aggregate::union_meta_sort_problem(storage, &db, &whole) {
        if verbosity == Verbosity::QueryPlanner {
            return Err(e);
        }
        // Run, a `$unionWith` a `$limit` never reaches is not opened.
        let mut run = checked.clone();
        run.insert("aggregate", coll.clone());
        run_for_its_error(run, ctx)?;
    }
    reply_for(&request, verbosity, ctx)
}

/// The field `$documents` unwinds its documents from (mongod's
/// `_tempDocumentsField`).
const DOCUMENTS_FIELD: &str = "_tempDocumentsField";

/// The reply for a pipeline that makes its own documents rather than read a
/// collection through a query (`$documents`, `$queryStats`,
/// `$listLocalSessions`, ...): its stages as mongod reorders and lists them,
/// and above `queryPlanner` what each returned (measured 8.2.11, RM-414).
/// `$documents` is the stages mongod runs it as -- a `$queue` of one empty
/// document, which the run has taken by the time it is listed, a
/// `$project` of the documents, an `$unwind` of them and a `$replaceRoot`
/// that a `$match` behind it moves ahead of.
fn own_source_reply(
    target: &Bson,
    pipeline: &[Document],
    echo: Document,
    verbosity: Verbosity,
    ctx: &mut CommandContext,
) -> HandlerResult {
    let db = ctx.db_name.clone();
    let wanted = verbosity != Verbosity::QueryPlanner;
    let plan_cache_stats = pipeline
        .first()
        .is_some_and(|s| s.contains_key("$planCacheStats"));
    // Run, `$planCacheStats` needs its collection; listed, it does not
    // (measured 8.2.11: `executionStats` of a missing one fails, with no
    // executor's prefix on the message).
    if let (true, true, Bson::String(coll)) = (wanted, plan_cache_stats, target) {
        let storage = ctx.storage()?;
        if plan_cache::place_of(storage, &db, coll)
            .map_err(crate::util::command_error)?
            .is_none()
        {
            return Err(err(
                50933,
                "Location50933",
                format!("collection '{db}.{coll}' does not exist"),
            ));
        }
    }
    // The `$match` that `$planCacheStats` absorbed runs as the stage's own.
    let mut absorbed = false;
    let (head, run_head, after) = match pipeline.split_first() {
        None => (Vec::new(), Vec::new(), Vec::new()),
        Some((source, rest)) => {
            let staged: Vec<Bson> = rest.iter().cloned().map(Bson::Document).collect();
            let mut after = shape::desugared(&staged);
            let mut head = shape::listed_stage(source, &db);
            let mut run_head = match source.get("$documents") {
                Some(docs) => {
                    // The `$replaceRoot` is one of the stages after it.
                    head.truncate(3);
                    after.insert(
                        0,
                        Bson::Document(doc! {
                            "$replaceRoot": { "newRoot": format!("${DOCUMENTS_FIELD}") }
                        }),
                    );
                    vec![
                        doc! { "$documents": [{}] },
                        doc! { "$addFields": { DOCUMENTS_FIELD: docs.clone() } },
                        doc! { "$unwind": { "path": format!("${DOCUMENTS_FIELD}") } },
                    ]
                }
                None => vec![source.clone()],
            };
            if plan_cache_stats {
                let taken = plan_cache::absorb_matches(after);
                head = vec![taken.listed];
                if let Some(m) = taken.run {
                    run_head.push(m);
                    absorbed = true;
                }
                after = taken.rest;
            }
            if let (Ok(spec), Bson::String(coll)) =
                (source.get_document(crate::vector_pipeline::STAGE), target)
            {
                // The pipeline a `$unionWith` has run is listed as it was
                // given (measured 8.2.11, 2026-12-29).
                let given = wanted && union::nested();
                if !given {
                    after = crate::vector_pipeline::without_own_sorts(&after).to_vec();
                }
                after = hybrid::rank_sorts(&after);
                let behind = if given { &[][..] } else { &after };
                head = crate::vector_pipeline::explained(ctx.storage()?, &db, coll, spec, behind)?;
            }
            let clustered = source.get(crate::cluster_catalog::STAGE);
            if let Some(spec) = clustered {
                let mut whole = crate::cluster_catalog::listed(spec);
                whole.append(&mut after);
                after = whole;
            }
            if source.contains_key("$listLocalSessions") {
                let caller = crate::session::authenticated(ctx);
                for stage in &mut head {
                    if let Some(Bson::Document(spec)) = stage.get("$listLocalSessions") {
                        let listed = listed_local_sessions(spec, &caller);
                        stage.insert("$listLocalSessions", listed);
                    }
                }
            }
            let mut after: Vec<Document> = hoist::hoist_matches(&after)
                .into_iter()
                .filter_map(|b| match b {
                    Bson::Document(d) => Some(d),
                    _ => None,
                })
                .collect();
            if clustered.is_some() {
                let (listed, taken, rest) = crate::cluster_catalog::source(after);
                head = vec![listed];
                absorbed = taken.is_some();
                run_head.extend(taken);
                after = rest;
            }
            (head, run_head, after)
        }
    };
    // What each stage returns: the pipeline run through it, the first under
    // what a `$limit` downstream pulls ([`pulled_counts`]).
    let mut run = run_head.clone();
    // `$listClusterCatalog` makes its entries whole: what its own stages
    // would add passes every one.
    let own: Vec<Bson> = pipeline
        .first()
        .and_then(|s| s.get(crate::cluster_catalog::STAGE))
        .map(crate::cluster_catalog::listed)
        .unwrap_or_default();
    let is_own = |s: &Document| own.iter().any(|o| o.as_document() == Some(s));
    run.extend(after.iter().map(|s| {
        if is_own(s) {
            doc! { "$match": {} }
        } else {
            s.clone()
        }
    }));
    let mut counts: Vec<i64> = Vec::new();
    let mut spills: Vec<secantus_core::memlimit::SpillReport> = Vec::new();
    let mut first = None;
    if wanted && !run.is_empty() {
        let options = Document::new();
        let mut before = secantus_core::memlimit::SpillReport::default();
        for i in 1..run.len() {
            let through = run_through(&run, i);
            let (n, report) = count_and_spills(ctx, target, &through, &options);
            spills.push(report.less(&before));
            before = report;
            counts.push(n);
        }
        first = Some(
            match pulled_counts(ctx, target, &run, 1, &options, &mut counts) {
                Some(n) => n,
                None => count_through(ctx, target, &run[..1], &options),
            },
        );
    }
    let counted = |stage: &mut Document, n: i64| {
        stage.insert("nReturned", Bson::Int64(n));
        stage.insert("executionTimeMillisEstimate", Bson::Int64(0));
    };
    let mut stages: Vec<Bson> = Vec::new();
    let documents = run_head.len() == 3;
    for (i, mut listed) in head.into_iter().enumerate() {
        if wanted {
            if listed.contains_key("$queue") {
                // The run has taken the one document it queued.
                listed.insert("$queue", Bson::Array(Vec::new()));
            }
            // `$documents`' `$project` and `$unwind` are runs of their own.
            let n = match (documents, i) {
                (true, 1 | 2) => counts.get(i - 1).copied(),
                _ if absorbed => counts.first().copied(),
                _ => first,
            };
            if let Some(n) = n {
                if let Ok(read) = listed.get_document_mut(crate::vector_pipeline::ID_LOOKUP) {
                    read.insert("totalDocsExamined", n);
                    read.insert("totalKeysExamined", n);
                    // The search reads the documents it names as they are.
                    read.insert("numDocsFilteredByIdLookup", 0_i64);
                }
                counted(&mut listed, n);
            }
        }
        stages.push(Bson::Document(listed));
    }
    let offset = run_head.len().saturating_sub(1);
    for (i, stage) in after.iter().enumerate() {
        for mut listed in shape::listed_stage(stage, &db) {
            if let Some(spilled) = spills.get(offset + i) {
                spill_fields(&mut listed, spilled);
            }
            if let Some(n) = counts.get(offset + i) {
                let input = &run[..run_head.len() + i];
                if !is_own(stage) {
                    let behind =
                        sub_stages::Behind::of(stage, &after[i + 1..], &counts[offset + i + 1..]);
                    sub_stages::fill(
                        ctx,
                        target,
                        input,
                        &Document::new(),
                        stage,
                        &mut listed,
                        behind.as_ref(),
                    )?;
                } else if stage.contains_key("$lookup") {
                    // The sharding collections are not there on one node.
                    for sum in ["totalDocsExamined", "totalKeysExamined", "collectionScans"] {
                        listed.insert(sum, Bson::Int64(0));
                    }
                    listed.insert("indexesUsed", Bson::Array(Vec::new()));
                }
                counted(&mut listed, *n);
            }
            stages.push(Bson::Document(listed));
        }
    }
    shape::fold_sort_limits(&mut stages);
    let mut reply = doc! { "explainVersion": "1", "stages": stages };
    reply.insert("serverInfo", server_info(ctx));
    reply.insert("serverParameters", server_parameters(false));
    reply.insert("command", echo);
    reply.insert("ok", 1.0);
    Ok(reply)
}

/// A `$listLocalSessions` spec as mongod lists it back (measured 8.2.11):
/// `allUsers` always, and unless it is true the `users` whose sessions it
/// lists -- the caller's own when none were named (the empty user without
/// authentication).
fn listed_local_sessions(spec: &Document, caller: &[(String, String)]) -> Document {
    let all = spec.get("allUsers").is_some_and(crate::util::truthy);
    if all {
        return doc! { "allUsers": true };
    }
    let named: Vec<Bson> = spec
        .get_array("users")
        .map(|users| {
            users
                .iter()
                .filter_map(Bson::as_document)
                .map(|u| {
                    doc! {
                        "db": u.get("db").cloned().unwrap_or_else(|| "".into()),
                        "user": u.get("user").cloned().unwrap_or_else(|| "".into()),
                    }
                    .into()
                })
                .collect()
        })
        .unwrap_or_default();
    let users = if !named.is_empty() {
        named
    } else if caller.is_empty() {
        vec![doc! { "db": "", "user": "" }.into()]
    } else {
        caller
            .iter()
            .map(|(db, user)| doc! { "db": db.clone(), "user": user.clone() }.into())
            .collect()
    };
    doc! { "allUsers": false, "users": users }
}

/// Whether a sort has a path with a numeric component (`d.0`): such a sort
/// is not SBE-compatible (`isSortSbeCompatible`, `FieldRef::
/// isNumericPathComponentStrict`: all digits and no leading zero), and the
/// query runs classic (measured 8.2.11, RM-10075).
fn sort_has_numeric_component(sort: &Document) -> bool {
    sort.keys().any(|path| {
        path.split('.').any(|c| {
            !c.is_empty()
                && c.bytes().all(|b| b.is_ascii_digit())
                && !(c.len() > 1 && c.starts_with('0'))
        })
    })
}

/// A sort's keys, each `true` when descending; `None` for a key that is
/// not 1 or -1.
fn sort_keys(d: &Document) -> Option<Vec<(String, bool)>> {
    if sort_has_numeric_component(d) {
        return None;
    }
    d.iter()
        .map(|(k, v)| match v {
            Bson::Int32(1) | Bson::Int64(1) => Some((k.to_string(), false)),
            Bson::Double(d) if *d == 1.0 => Some((k.to_string(), false)),
            Bson::Int32(-1) | Bson::Int64(-1) => Some((k.to_string(), true)),
            Bson::Double(d) if *d == -1.0 => Some((k.to_string(), true)),
            _ => None,
        })
        .collect()
}

/// `spec`, a projection as a pipeline lists it (`{a: {b: true}}`), with
/// each path named by its dots (`{"a.b": true}`), as a `find` names it.
fn dotted_projection(spec: &Document) -> Document {
    let mut out = Document::new();
    for (name, value) in spec {
        match value {
            Bson::Document(d) if d.keys().next().is_some_and(|k| !k.starts_with('$')) => {
                for (below, v) in dotted_projection(d) {
                    out.insert(format!("{name}.{below}"), v);
                }
            }
            _ => {
                out.insert(name.clone(), value.clone());
            }
        }
    }
    out
}

/// The keys of the query's sort when the plan is a blocking `SORT` over a
/// forward collection scan, as a `$lookup` in SBE sorts under it (RM-827).
fn sorted_scan(s: &Shape, plan: &Node) -> Option<Vec<(String, bool)>> {
    sorted_scan_either(s, plan, false)
}

/// [`sorted_scan`] over a scan read `backwards` or not.
fn sorted_scan_either(s: &Shape, plan: &Node, backwards: bool) -> Option<Vec<(String, bool)>> {
    let keys = s
        .sort
        .as_ref()
        .filter(|d| !d.is_empty())
        .and_then(sort_keys)?;
    matches!(
        plan.without_paging(),
        Node::Sort {
            on_keys: false,
            keeps_metadata: false,
            input,
            ..
        } if matches!(
            input.without_paging(),
            Node::CollScan { backward, range: None, .. } if *backward == backwards
        )
    )
    .then_some(keys)
}

#[cfg(test)]
mod tests {
    use super::id_hack_read;
    use bson::{doc, Bson, Document};

    fn reads(stages: Vec<Document>, hint: Option<&Bson>, same_collation: bool) -> bool {
        let pipeline: Vec<Bson> = stages.into_iter().map(Bson::Document).collect();
        let hoisted = super::hoist::hoist_matches(&pipeline);
        id_hack_read("c", &hoisted, hint, same_collation)
    }

    fn group() -> Document {
        doc! { "$group": { "_id": null, "r": { "$first": { "$mod": ["$n", 0] } } } }
    }

    /// The `$match`es mongod 8.2.11 answers with `explainVersion` 1 in front
    /// of a `$group` (2026-11-08, RM-330).
    #[test]
    fn an_id_point_read_is_classic() {
        for m in [
            doc! { "_id": 1 },
            doc! { "_id": { "$eq": 1 } },
            doc! { "_id": { "$in": [1] } },
            doc! { "_id": { "$in": [1, 1.0] } },
            doc! { "_id": { "$in": [{ "a": 1 }, { "a": 1 }] } },
            doc! { "_id": { "a": 1 } },
            doc! { "_id": { "$eq": { "$x": 1 } } },
            doc! { "_id": "x" },
            doc! { "_id": Bson::MinKey },
            doc! { "_id": Bson::MaxKey },
            doc! { "$and": [{ "_id": 1 }] },
            doc! { "$and": [{ "_id": 1 }, { "_id": 1 }] },
            doc! { "$or": [{ "_id": 1 }] },
            doc! { "_id": 1, "$expr": true },
        ] {
            assert!(
                reads(vec![doc! { "$match": m.clone() }, group()], None, true),
                "{m}"
            );
        }
        let m = doc! { "$match": { "_id": 1 } };
        for between in [
            doc! { "$sort": { "i": 1 } },
            doc! { "$project": { "n": 1 } },
            doc! { "$limit": 1 },
            doc! { "$skip": 0 },
            doc! { "$match": { "_id": 1 } },
        ] {
            assert!(
                reads(vec![m.clone(), between.clone(), group()], None, true),
                "{between}"
            );
        }
        assert!(reads(
            vec![doc! { "$sort": { "i": 1 } }, m.clone(), group()],
            None,
            true
        ));
    }

    /// The ones it answers with `explainVersion` 2: not an `_id` point read.
    #[test]
    fn anything_else_is_not() {
        for m in [
            doc! { "_id": { "$in": [1, 2] } },
            doc! { "_id": { "$in": [] } },
            doc! { "_id": { "$gt": 0 } },
            doc! { "_id": 1, "i": 1 },
            doc! { "i": 1 },
            doc! { "_id": [1] },
            doc! { "_id": null },
            doc! { "_id": { "$in": [null] } },
            doc! { "_id": { "$in": [[1]] } },
            doc! { "_id": { "$in": [1, null] } },
            doc! { "_id": { "$ne": 1 } },
            doc! { "_id": { "$regex": "a" } },
            doc! { "_id": { "$eq": Bson::RegularExpression(bson::Regex { pattern: "a".into(), options: String::new() }) } },
            doc! { "_id": { "$eq": 1, "$gt": 0 } },
            doc! { "_id": { "$exists": true } },
        ] {
            assert!(
                !reads(vec![doc! { "$match": m.clone() }, group()], None, true),
                "{m}"
            );
        }
        let m = doc! { "$match": { "_id": 1 } };
        assert!(!reads(
            vec![m.clone(), doc! { "$match": { "i": 1 } }, group()],
            None,
            true
        ));
        assert!(!reads(
            vec![m.clone(), doc! { "$skip": 1 }, group()],
            None,
            true
        ));
        let hint = Bson::Document(doc! { "_id": 1 });
        assert!(!reads(vec![m.clone(), group()], Some(&hint), true));
        assert!(!reads(
            vec![m.clone(), group()],
            Some(&Bson::String("_id_".into())),
            true
        ));
        assert!(!reads(vec![m, group()], None, false));
    }
}

#[cfg(test)]
mod bucket_access_tests {
    use super::*;

    #[test]
    fn internal_comparisons_read_as_the_plain_ones() {
        assert_eq!(
            as_comparisons(&doc! {
                "$and": [
                    { "control.max.v": { "$_internalExprGt": 5 } },
                    { "control.min.v": { "$_internalExprLt": 3000 } }
                ]
            }),
            doc! {
                "control.max.v": { "$gt": 5 },
                "control.min.v": { "$lt": 3000 }
            }
        );
    }
}
