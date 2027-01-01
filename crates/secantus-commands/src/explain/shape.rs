//! What each explainable command asks the planner for.

use crate::util::as_i64;
use crate::CommandError;
use bson::{doc, Bson, Document};
use secantus_core::query::bson_type_name;

/// What the command does with the documents the query finds.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Kind {
    Find,
    Count,
    Distinct(String),
    /// `returns`: findAndModify hands the document back.
    Update {
        multi: bool,
        upsert: bool,
        returns: bool,
        /// findAndModify's `new`.
        new: bool,
    },
    Delete {
        multi: bool,
        returns: bool,
    },
}

/// One command, reduced to the query the planner sees.
#[derive(Clone, Debug)]
pub(crate) struct Shape {
    pub coll: String,
    pub kind: Kind,
    pub filter: Document,
    pub sort: Option<Document>,
    pub projection: Option<Document>,
    pub skip: i64,
    pub limit: i64,
    /// A `$skip` took every document the `$limit` ahead of it let through:
    /// the query's limit is 0, which is not `limit == 0`, no limit
    /// (mongod's `LIMIT` 0 over a `SKIP` of the smaller of the two).
    pub spent: bool,
    pub hint: Option<Bson>,
    /// The document that names the collation, for `effective_collation`.
    pub options: Document,
    pub min_max: Option<&'static str>,
    pub return_key: bool,
    pub show_record_id: bool,
    pub batch_size: Option<i64>,
    /// A `find` that asked for a tailable cursor.
    pub tailable: bool,
    /// An aggregate the planner took whole.
    pub optimized_pipeline: bool,
    /// The aggregate stages the planner did not take.
    pub rest: Vec<Document>,
    /// The `$project` (or `$unset`) stage the planner took as the
    /// projection, as written, rather than the fields the stages it left read.
    pub projection_stage: Option<Document>,
    /// The pipeline came from a view definition or an aggregate command.
    pub pipeline: bool,
    /// A `$group` mongod answers from a DISTINCT_SCAN: what its plan cache
    /// key carries of it.
    pub distinct_group: Option<DistinctGroupKey>,
}

/// What mongod's plan cache key carries of a `$group` it reads by a
/// DISTINCT_SCAN (measured 8.2.11, 2026-11-26: `gtx|dx|x-y||x1fs` for
/// `$match` `{x: {$gt: ..}}`, `$sort` `{x: -1}`, `$group` `{_id: "$x", f:
/// {$last: "$y"}}`): the pipeline's sort, the fields the `$group` reads as
/// the projection, and the key with `1` for a `$last`.
#[derive(Clone, Debug)]
pub(crate) struct DistinctGroupKey {
    /// The `$group`'s `_id` field.
    pub field: String,
    /// The sort before the `$group`.
    pub sort: Option<Document>,
    /// The fields the `$group` reads, as an inclusion projection.
    pub projection: Document,
    /// Its accumulators are `$last`.
    pub last: bool,
}

impl Shape {
    /// Whether the sort, the projection or a stage behind the read reads
    /// the text score.
    pub(crate) fn reads_text_score(&self) -> bool {
        [&self.sort, &self.projection]
            .into_iter()
            .flatten()
            .any(|d| d.values().any(crate::text::reads_score))
            || super::deps::reads_text_score(
                &self
                    .rest
                    .iter()
                    .cloned()
                    .map(Bson::Document)
                    .collect::<Vec<_>>(),
            )
    }

    /// Whether a stage behind the read reads metadata a document it holds
    /// carries (its sort key is not of them).
    pub(crate) fn metadata_read_behind(&self) -> bool {
        super::deps::reads_held_metadata(
            &self
                .rest
                .iter()
                .cloned()
                .map(Bson::Document)
                .collect::<Vec<_>>(),
        )
    }

    /// The skip a read of the query takes, which does not know a limit of 0:
    /// past every document when the limit is spent.
    pub(crate) fn read_skip(&self) -> i64 {
        if self.spent {
            EVERY_DOCUMENT
        } else {
            self.skip
        }
    }

    fn new(coll: &str, kind: Kind, inner: &Document) -> Shape {
        let mut options = Document::new();
        if let Some(c) = inner.get("collation") {
            options.insert("collation", c.clone());
        }
        // What an `$expr` in the filter reads, in a trial (RM-937).
        if let Some(vars) = inner.get("let") {
            options.insert("let", vars.clone());
        }
        Shape {
            coll: coll.to_string(),
            kind,
            filter: Document::new(),
            sort: None,
            projection: None,
            skip: 0,
            limit: 0,
            spent: false,
            hint: crate::argtypes::given_hint(inner).cloned(),
            options,
            min_max: None,
            return_key: false,
            show_record_id: false,
            batch_size: None,
            tailable: false,
            optimized_pipeline: false,
            rest: vec![],
            projection_stage: None,
            pipeline: false,
            distinct_group: None,
        }
    }
}

fn err(code: i32, name: &str, msg: impl Into<String>) -> CommandError {
    CommandError::new(code, name, msg.into())
}

fn wrong_type(path: &str, v: &Bson, expected: &str) -> CommandError {
    err(
        14,
        "TypeMismatch",
        format!(
            "BSON field '{path}' is the wrong type '{}', expected type '{expected}'",
            bson_type_name(v)
        ),
    )
}

fn missing(path: &str) -> CommandError {
    err(
        40414,
        "IDLFailedToParse",
        format!("BSON field '{path}' is missing but a required field"),
    )
}

/// An optional document field; `null` counts as absent.
fn doc_arg(inner: &Document, field: &str, path: &str) -> Result<Document, CommandError> {
    match inner.get(field) {
        None | Some(Bson::Null) => Ok(Document::new()),
        Some(Bson::Document(d)) => Ok(d.clone()),
        Some(other) => Err(wrong_type(path, other, "object")),
    }
}

fn int_arg(inner: &Document, field: &str) -> i64 {
    inner.get(field).and_then(as_i64).unwrap_or(0)
}

fn flag(inner: &Document, field: &str) -> bool {
    inner.get(field).is_some_and(crate::util::truthy)
}

pub(crate) fn find(coll: &str, inner: &Document) -> Result<Shape, CommandError> {
    let mut s = Shape::new(coll, Kind::Find, inner);
    s.filter = doc_arg(inner, "filter", "FindCommandRequest.filter")?;
    s.sort = inner.get_document("sort").ok().cloned();
    // `sort: {$natural: ±1}` is storage order: a hint, and no sort at all.
    if let Some(natural) = s
        .sort
        .as_ref()
        .filter(|x| x.len() == 1)
        .and_then(|x| x.get("$natural"))
    {
        s.hint = Some(Bson::Document(doc! { "$natural": natural.clone() }));
        s.sort = None;
    }
    s.projection = inner.get_document("projection").ok().cloned();
    s.skip = int_arg(inner, "skip");
    s.limit = int_arg(inner, "limit");
    if inner.contains_key("min") || inner.contains_key("max") {
        s.min_max = Some(if inner.contains_key("min") {
            "min"
        } else {
            "max"
        });
        for field in ["min", "max"] {
            if let Some(v) = inner.get(field) {
                s.options.insert(field, v.clone());
            }
        }
    }
    s.return_key = flag(inner, "returnKey");
    s.show_record_id = flag(inner, "showRecordId");
    s.batch_size = inner.get("batchSize").and_then(as_i64);
    s.tailable = flag(inner, "tailable");
    Ok(s)
}

/// The hint mongod's planner in effect runs a tailable read of a capped
/// collection under, given its own `hint`: "the only solution is a collscan"
/// (`QueryPlanner::plan`), made before a hint, `min` or `max` is looked at.
/// Only a `$natural` hint is heeded, for the scan's direction (measured
/// 8.2.11, RM-950).
pub(crate) fn tailable_hint(hint: Option<&Bson>) -> Bson {
    let backward = matches!(hint, Some(Bson::Document(h))
        if h.get("$natural").and_then(as_i64) == Some(-1));
    Bson::Document(doc! { "$natural": if backward { -1 } else { 1 } })
}

impl Shape {
    /// Plan a tailable read of a capped collection as mongod does
    /// ([`tailable_hint`]); any other read is left as it is.
    pub(crate) fn plan_tailable(
        &mut self,
        storage: &dyn crate::storage::Storage,
        db: &str,
    ) -> Result<(), crate::storage::StorageError> {
        if self.tailable && storage.collection_is_capped(db, &self.coll)? {
            self.hint = Some(tailable_hint(self.hint.as_ref()));
            self.min_max = None;
        }
        Ok(())
    }
}

pub(crate) fn count(coll: &str, inner: &Document) -> Result<Shape, CommandError> {
    let mut s = Shape::new(coll, Kind::Count, inner);
    s.filter = doc_arg(inner, "query", "count.query")?;
    s.skip = int_arg(inner, "skip");
    s.limit = int_arg(inner, "limit").abs();
    Ok(s)
}

pub(crate) fn distinct(coll: &str, inner: &Document) -> Result<Shape, CommandError> {
    let key = match inner.get("key") {
        None | Some(Bson::Null) => return Err(missing("distinctCommandRequest.key")),
        Some(Bson::String(k)) => k.clone(),
        Some(other) => return Err(wrong_type("distinctCommandRequest.key", other, "string")),
    };
    let mut s = Shape::new(coll, Kind::Distinct(key), inner);
    s.filter = doc_arg(inner, "query", "distinctCommandRequest.query")?;
    Ok(s)
}

/// The single statement of an explained write batch.
fn statement<'a>(
    inner: &'a Document,
    cmd: &str,
    field: &str,
) -> Result<&'a Document, CommandError> {
    let list = match inner.get(field) {
        None => return Err(missing(&format!("{cmd}.{field}"))),
        Some(Bson::Array(a)) => a,
        Some(other) => return Err(wrong_type(&format!("{cmd}.{field}"), other, "array")),
    };
    match list.as_slice() {
        [] => Err(err(
            16,
            "InvalidLength",
            "Write batch sizes must be between 1 and 100000. Got 0 operations.",
        )),
        [Bson::Document(one)] => Ok(one),
        [other] => Err(wrong_type(&format!("{cmd}.{field}"), other, "object")),
        _ => Err(err(
            16,
            "InvalidLength",
            "explained write batches must be of size 1",
        )),
    }
}

/// An update document the server would refuse, as mongod words it.
fn check_update(u: &Bson) -> Result<(), CommandError> {
    if let Bson::Document(d) = u {
        if let Some((code, msg)) = secantus_core::update::update_spec_error(d) {
            return Err(err(code, &crate::util::error_code_name(code), msg));
        }
    }
    Ok(())
}

pub(crate) fn update(coll: &str, inner: &Document) -> Result<Shape, CommandError> {
    let st = statement(inner, "update", "updates")?;
    let Some(u) = st.get("u") else {
        return Err(missing("update.updates.u"));
    };
    let kind = Kind::Update {
        multi: flag(st, "multi"),
        upsert: flag(st, "upsert"),
        returns: false,
        new: false,
    };
    check_update(u)?;
    let mut s = Shape::new(coll, kind, st);
    s.filter = doc_arg(st, "q", "update.updates.q")?;
    // An update of one document under a sort (8.0) reads one, in its order.
    s.sort = st
        .get_document("sort")
        .ok()
        .filter(|d| !d.is_empty())
        .cloned();
    Ok(s)
}

pub(crate) fn delete(coll: &str, inner: &Document) -> Result<Shape, CommandError> {
    let st = statement(inner, "delete", "deletes")?;
    let limit = match st.get("limit").map(as_i64) {
        None => return Err(missing("delete.deletes.limit")),
        Some(Some(n @ (0 | 1))) => n,
        Some(other) => {
            return Err(err(
                9,
                "FailedToParse",
                format!(
                    "The limit field in delete objects must be 0 or 1. Got {}",
                    other.map_or_else(|| "?".to_string(), |n| n.to_string())
                ),
            ))
        }
    };
    let kind = Kind::Delete {
        multi: limit == 0,
        returns: false,
    };
    let mut s = Shape::new(coll, kind, st);
    s.filter = doc_arg(st, "q", "delete.deletes.q")?;
    Ok(s)
}

pub(crate) fn find_and_modify(coll: &str, inner: &Document) -> Result<Shape, CommandError> {
    let filter = doc_arg(inner, "query", "findAndModify.query")?;
    let remove = flag(inner, "remove");
    let update = inner.get("update").filter(|u| !matches!(u, Bson::Null));
    let kind = match (remove, update) {
        (false, None) => {
            return Err(err(
                9,
                "FailedToParse",
                "Either an update or remove=true must be specified",
            ))
        }
        (true, Some(_)) => {
            return Err(err(
                9,
                "FailedToParse",
                "Cannot specify both an update and remove=true",
            ))
        }
        (true, None) => Kind::Delete {
            multi: false,
            returns: true,
        },
        (false, Some(u)) => {
            check_update(u)?;
            Kind::Update {
                multi: false,
                upsert: flag(inner, "upsert"),
                returns: true,
                new: flag(inner, "new"),
            }
        }
    };
    let mut s = Shape::new(coll, kind, inner);
    s.filter = filter;
    s.sort = inner.get_document("sort").ok().cloned();
    s.projection = inner.get_document("fields").ok().cloned();
    Ok(s)
}

/// Whether `stage` drops fields and keeps the rest: an exclusion `$project`
/// or an `$unset`, which mongod parses as one.
pub(super) fn is_exclusion_stage(stage: &Document) -> bool {
    stage.contains_key("$unset")
        || stage
            .get_document("$project")
            .is_ok_and(secantus_core::sbe::is_exclusion)
}

fn is_paging(stage: &Document) -> bool {
    stage.contains_key("$skip") || stage.contains_key("$limit")
}

/// A stage that hands on one document for each it reads: a `$skip` or
/// `$limit` behind it may go ahead of it (`$score` too, RM-200; a
/// `$replaceRoot` / `$replaceWith`, measured 8.2.11, RM-536).
fn keeps_count(stage: &Document) -> bool {
    [
        "$project",
        "$unset",
        "$addFields",
        "$set",
        "$replaceRoot",
        "$replaceWith",
        "$_secantusScore",
    ]
    .iter()
    .any(|k| stage.contains_key(*k))
}

/// Whether the query can take every stage in `ahead`, so a `$skip` or
/// `$limit` pulled up behind them reaches it: its own paging, the
/// `$match` / `$sort` it takes before any paging, and the stages that keep
/// the count. A `$match` after a `$limit`, or an `$unwind`, ends it, and so
/// does a `$match` or `$sort` that stays behind a stage that keeps the
/// count (measured 8.2.11, 2026-12-01: `[{$project: {b: 0}}, {$match: {b:
/// null}}, {$project: {d: 0}}, {$limit: 2}]` lists the `$limit` last).
fn query_ahead(ahead: &[Bson]) -> bool {
    let mut paged = false;
    let mut reshaped = false;
    ahead.iter().all(|s| {
        let Some(d) = s.as_document() else {
            return false;
        };
        if is_paging(d) {
            paged = true;
            true
        } else if d.contains_key("$match")
            || d.contains_key(super::hoist::PUSHED_MATCH)
            || d.contains_key("$sort")
            || d.contains_key(WINDOW_SORT)
        {
            !paged && !reshaped
        } else {
            reshaped = true;
            keeps_count(d)
        }
    })
}

/// Moves each `$skip` / `$limit` ahead of the count-keeping stages before
/// it while the query can take what is ahead of it; whether any moved.
fn pull_paging(stages: &mut [Bson]) -> bool {
    let doc = |s: &Bson| s.as_document().cloned().unwrap_or_default();
    let mut moved = false;
    let mut i = 1;
    while i < stages.len() {
        if is_paging(&doc(&stages[i]))
            && keeps_count(&doc(&stages[i - 1]))
            && query_ahead(&stages[..i])
        {
            stages.swap(i - 1, i);
            moved = true;
            i = (i - 1).max(1);
        } else {
            i += 1;
        }
    }
    moved
}

/// A `$skip` amount no collection reaches: how a read of the pipeline (not
/// its `explain`) takes the query of a spent limit ([`Shape::spent`]), which
/// its executors, taking a limit of 0 for none, would otherwise not.
pub(crate) const EVERY_DOCUMENT: i64 = i64::MAX / 4;

/// The leading stages of a pipeline the query planner absorbs, folded into
/// `shape`; the stages it leaves are kept in `shape.rest`.
pub(crate) fn absorb(shape: &mut Shape, pipeline: &[Document]) {
    // mongod optimises the pipeline to a fixed point (8.2.11): a `$match`
    // goes ahead of the stages that leave the fields it reads, and a `$skip`
    // or `$limit` ahead of the stages that keep the number of documents, as
    // far as the query (`pull_paging`). Each move can open the other:
    // `[$project, $limit, $match]` reads as `[$limit, $match, $project]`,
    // so the query takes the `$limit` and the plan projects what the two
    // stages left read (RM-308); `[$addFields, $limit, $match]` as
    // `[$limit, $match, $addFields]` (RM-371).
    let mut stages: Vec<Bson> = pipeline.iter().cloned().map(Bson::Document).collect();
    // A pass that ends where the last one did has reached the fixed point:
    // an `$unwind` copies the `$limit` behind it ahead again each pass, and
    // the copy merges into a smaller `$limit` the query pulls, where mongod's
    // `$unwind` remembers the limit it pushed and does not push it twice
    // (`DocumentSourceUnwind::_smallestLimitPushedDown`, RM-1079).
    let mut last: Option<Vec<Bson>> = None;
    loop {
        stages = super::hoist::hoist_matches(&stages);
        if !pull_paging(&mut stages) || last.as_ref() == Some(&stages) {
            break;
        }
        last = Some(stages.clone());
    }
    let hoisted: Vec<Document> = stages
        .into_iter()
        .filter_map(|s| match s {
            Bson::Document(d) => Some(d),
            _ => None,
        })
        .collect();
    let pipeline = hoisted.as_slice();
    let mut filters: Vec<Document> = Vec::new();
    if !shape.filter.is_empty() {
        filters.push(shape.filter.clone());
    }
    let mut limit: Option<i64> = (shape.limit > 0).then_some(shape.limit);
    let mut taken = 0;
    for (i, stage) in pipeline.iter().enumerate() {
        let Some((name, arg)) = stage.iter().next() else {
            break;
        };
        let paged = shape.skip > 0 || limit.is_some() || shape.spent;
        match (name.as_str(), arg) {
            // A `$match` moved ahead of a `$replaceRoot` is the query's as
            // any other (measured 8.2.11, RM-536).
            ("$match" | super::hoist::PUSHED_MATCH, Bson::Document(m))
                if !paged && shape.projection.is_none() =>
            {
                if !m.is_empty() {
                    filters.push(m.clone());
                }
            }
            ("$sort" | WINDOW_SORT, Bson::Document(s)) if !paged && shape.projection.is_none() => {
                // A key by metadata has the name mongod makes up for it, in
                // the plan cache's key too (measured 8.2.11, 2026-12-29).
                shape.sort = Some(super::plan::sort_pattern(s));
            }
            ("$skip", n) if shape.projection.is_none() => {
                let Some(n) = as_i64(n) else { break };
                // A `$skip` behind a limit the query has spent adds no more
                // to its skip (mongod 8.2.11: `[$limit: 5, $skip: 2, $skip:
                // 4]` is `LIMIT` 0 over `SKIP` 5).
                if shape.spent {
                    taken = i + 1;
                    continue;
                }
                // A `$skip` that takes every document the `$limit` ahead of
                // it lets through leaves the query nothing to return: mongod
                // takes `SKIP` of the smaller of the two and a limit of 0,
                // which answers end-of-input without reading a document
                // (measured 8.2.11, 2026-12-15, RM-1101, RM-10022; `SORT`
                // over a sort ahead, whose limit is the skip). A limit of 0
                // is no limit to the fields below, so it is `spent`.
                if let Some(l) = limit.filter(|l| n >= *l) {
                    shape.skip += l;
                    limit = None;
                    shape.spent = true;
                    taken = i + 1;
                    continue;
                }
                // Two skips that do not add up to an int64 stay two stages
                // (measured 8.2.11, 2027-01-01).
                let Some(sum) = shape.skip.checked_add(n) else {
                    break;
                };
                shape.skip = sum;
                limit = limit.map(|l| l - n);
            }
            ("$limit", n) if shape.projection.is_none() => {
                let Some(n) = as_i64(n) else { break };
                if shape.spent {
                    taken = i + 1;
                    continue;
                }
                let n = limit.map_or(n, |l| l.min(n));
                // So do a skip and a limit.
                if shape.skip.checked_add(n).is_none() {
                    break;
                }
                limit = Some(n);
            }
            // A projection, as mongod prints it, ends what the query takes:
            // the stages after it stay in the pipeline. One that computes a
            // field is left to the pipeline when the query sorts, skips or
            // limits; one that only reaches into a document is taken
            // (measured 8.2.11, RM-920).
            ("$project" | "$unset", _) => {
                let listed = listed_stage(stage, "");
                let Some(p) = listed
                    .first()
                    .filter(|_| listed.len() == 1)
                    .and_then(|d| d.get_document("$project").ok())
                else {
                    break;
                };
                // An exclusion is taken, a path's behind a sort too, unless
                // the stages after it read only some fields: the query then
                // projects those (measured 8.2.11, RM-827). Under
                // `queryFramework: "sbe"` it is always taken.
                let exclusion = is_exclusion_stage(stage);
                if exclusion
                    && super::deps::takes_exclusion(&pipeline[i + 1..]) == Some(false)
                    && crate::query_settings::framework()
                        != Some(crate::query_settings::Framework::Sbe)
                {
                    break;
                }
                let computed = !exclusion
                    && stage
                        .get_document("$project")
                        .is_ok_and(secantus_core::sbe::computes);
                if computed && (shape.sort.is_some() || paged) {
                    break;
                }
                shape.projection = Some(p.clone());
                shape.projection_stage = Some(stage.clone());
                taken = i + 1;
                break;
            }
            _ => break,
        }
        taken = i + 1;
    }
    shape.limit = limit.unwrap_or(0);
    shape.filter = match filters.len() {
        0 => Document::new(),
        1 => filters.remove(0),
        _ => doc! { "$and": filters.into_iter().map(Bson::Document).collect::<Vec<_>>() },
    };
    shape.rest = pipeline[taken..].to_vec();
    // The fields the stages left over read, projected in the query; none
    // when they read the sort key the query then computes (measured
    // 8.2.11, RM-428: `[{$addFields}, {$project: {x: 1}}, {$setWindowFields
    // ... $rank}]` reads `SORT_KEY_GENERATOR <- COLLSCAN`).
    let rest: Vec<Bson> = shape.rest.iter().cloned().map(Bson::Document).collect();
    let metadata = super::deps::reads_metadata(&rest)
        || (shape.sort.as_ref().is_none_or(Document::is_empty)
            && super::deps::reads_sort_key(&rest));
    if shape.projection.is_none() && !shape.rest.is_empty() && !metadata {
        shape.projection = super::deps::projection(&shape.rest);
    }
    shape.optimized_pipeline = shape.rest.is_empty();
    shape.pipeline = true;
}

/// An expression as mongod prints it back: every literal wrapped in `$const`.
pub(super) fn constified(v: &Bson) -> Bson {
    match v {
        // A metadata read prints as written.
        Bson::Document(d) if d.len() == 1 && matches!(d.get("$meta"), Some(Bson::String(_))) => {
            v.clone()
        }
        Bson::Document(d) if d.len() == 1 && d.contains_key("$literal") => {
            Bson::Document(doc! { "$const": d.get("$literal").cloned().unwrap_or(Bson::Null) })
        }
        // What it holds is all that is left of it.
        Bson::Document(d) if d.len() == 1 && d.contains_key("$expr") => {
            constified(d.get("$expr").unwrap_or(&Bson::Null))
        }
        // A constant already is one.
        Bson::Document(d) if d.len() == 1 && d.contains_key("$const") => v.clone(),
        Bson::String(s) if s.starts_with('$') => v.clone(),
        // mongod rewrites `$sigmoid` when it parses it, and prints the
        // rewrite (8.2.11).
        Bson::Document(d) if d.len() == 1 && d.contains_key("$sigmoid") => constified(
            &secantus_core::expressions::sigmoid_form(d.get("$sigmoid").unwrap_or(&Bson::Null)),
        ),
        // Its shorthand, a field's name, reads the document itself (8.2.11,
        // measured 2026-12-29).
        Bson::Document(d) if d.len() == 1 && d.contains_key("$getField") => {
            let list = |v: &Bson| match v {
                Bson::Array(items) => Bson::Array(items.iter().map(constified).collect()),
                v => constified(v),
            };
            let arg = d.get("$getField").unwrap_or(&Bson::Null);
            let long = arg
                .as_document()
                .filter(|a| !a.keys().next().is_some_and(|k| k.starts_with('$')));
            let spec = match long {
                Some(a) => a
                    .get("field")
                    .into_iter()
                    .map(|field| ("field".to_string(), list(field)))
                    .chain(a.get("input").map(|i| ("input".to_string(), constified(i))))
                    .collect(),
                None => doc! { "field": list(arg), "input": "$$CURRENT" },
            };
            Bson::Document(doc! { "$getField": spec })
        }
        // mongod parses a `$toX` shorthand over a non-constant input into
        // the `$convert` it stands for, and prints that (8.2.11, RM-1071).
        Bson::Document(d) if d.len() == 1 && to_shorthand(d).is_some() => {
            let (op, input) = to_shorthand(d).unwrap_or_default();
            let (to, format) = match op.as_str() {
                "$toString" => (Bson::String("string".into()), Some("auto")),
                "$toUUID" => (
                    Bson::Document(doc! { "type": "binData", "subtype": 4 }),
                    Some("uuid"),
                ),
                other => (Bson::String(other[3..].to_ascii_lowercase()), None),
            };
            let to = match to {
                Bson::String(s) if s == "objectid" => Bson::String("objectId".into()),
                to => to,
            };
            let mut out = doc! { "input": constified(&input), "to": { "$const": to } };
            if let Some(f) = format {
                out.insert("format", doc! { "$const": f });
            }
            Bson::Document(doc! { "$convert": out })
        }
        Bson::Document(d) if d.keys().next().is_some_and(|k| k.starts_with('$')) => Bson::Document(
            d.iter()
                .map(|(op, arg)| {
                    let arg = match arg {
                        Bson::Array(items) => Bson::Array(items.iter().map(constified).collect()),
                        // `$cond`'s object form prints as its argument list.
                        Bson::Document(form) if op == "$cond" => Bson::Array(
                            ["if", "then", "else"]
                                .iter()
                                .map(|k| constified(form.get(*k).unwrap_or(&Bson::Null)))
                                .collect(),
                        ),
                        // A lone argument prints as a list of one.
                        Bson::Document(_) => constified(arg),
                        other => Bson::Array(vec![constified(other)]),
                    };
                    (op.clone(), arg)
                })
                .collect(),
        ),
        Bson::Document(d) => {
            Bson::Document(d.iter().map(|(k, x)| (k.clone(), constified(x))).collect())
        }
        // An array of constants is one constant; any other prints each of
        // its expressions (measured 8.2.11, 2026-12-01).
        Bson::Array(items) if !items.iter().all(is_constant) => {
            Bson::Array(items.iter().map(constified).collect())
        }
        other => Bson::Document(doc! { "$const": other.clone() }),
    }
}

/// A `$toX` shorthand's operator and its one input, when that input is not
/// a constant (a constant one folds, which this explain does not model).
fn to_shorthand(d: &Document) -> Option<(String, Bson)> {
    let (op, arg) = d.iter().next()?;
    if !matches!(
        op.as_str(),
        "$toBool"
            | "$toDate"
            | "$toDecimal"
            | "$toDouble"
            | "$toInt"
            | "$toLong"
            | "$toObjectId"
            | "$toString"
            | "$toUUID"
    ) {
        return None;
    }
    let input = match arg {
        Bson::Array(items) if items.len() == 1 => items[0].clone(),
        Bson::Array(_) => return None,
        other => other.clone(),
    };
    (!is_constant(&input)).then(|| (op.clone(), input))
}

/// Whether an array's item is a value rather than an expression.
fn is_constant(v: &Bson) -> bool {
    match v {
        Bson::String(s) => !s.starts_with('$'),
        Bson::Document(d) => !d.keys().any(|k| k.starts_with('$')) && d.values().all(is_constant),
        Bson::Array(items) => items.iter().all(is_constant),
        _ => true,
    }
}

/// The `$sort` mongod parses a `$setWindowFields` into, as this explain
/// carries it through the planner: a `$sort` to every rule that moves or
/// absorbs one, listed with `outputSortKeyMetadata`, which a `$sort` the
/// pipeline wrote does not show (RM-328). Never sent by a client: the
/// command's own checks refuse the name before explain plans anything.
pub(crate) const WINDOW_SORT: &str = "$_secantusWindowSort";

/// The field a `$setWindowFields` partitioned by a computed key adds.
const PARTITION_KEY: &str = "__internal_setWindowFields_partition_key";

/// `stage` as it runs: a window's documents come in the random order of the
/// `$sort` in front of it.
pub(super) fn runnable(stage: &Document) -> Document {
    if let Ok(window) = stage.get_document("$_internalSetWindowFields") {
        let mut window = window.clone();
        if let Ok(by) = window.get_document_mut("sortBy") {
            // By the name of no field: the one it is listed by is not one.
            *by = by
                .iter()
                .map(|(field, by)| match by {
                    Bson::Document(d) if *d == doc! { "$meta": "randVal" } => {
                        (field.trim_start_matches('$').to_string(), Bson::Int32(-1))
                    }
                    by => (field.clone(), by.clone()),
                })
                .collect();
        }
        return doc! { "$_internalSetWindowFields": window };
    }
    stage.clone()
}

/// Whether `v` reads a variable (`$$NOW`, `$$ROOT`, a `let`).
fn reads_variable(v: &Bson) -> bool {
    match v {
        Bson::String(s) => s.starts_with("$$"),
        Bson::Array(items) => items.iter().any(reads_variable),
        Bson::Document(d) if d.contains_key("$literal") => false,
        Bson::Document(d) => d.values().any(reads_variable),
        _ => false,
    }
}

/// The field path a `partitionBy` names: `$a.b` and `$$ROOT.a.b` / `$$CURRENT.a.b`
/// are `a.b`.
fn partition_path(by: &Bson) -> Option<String> {
    let s = by.as_str()?;
    let path = match s.strip_prefix("$$") {
        Some(var) => {
            let (base, rest) = var.split_once('.')?;
            if base != "ROOT" && base != "CURRENT" {
                return None;
            }
            rest
        }
        None => s.strip_prefix('$')?,
    };
    (!path.is_empty()).then(|| path.to_string())
}

/// Whether a `partitionBy` is a constant, which parts nothing.
pub(crate) fn is_no_partition(by: &Bson) -> bool {
    !reads_variable(by) && secantus_core::aggregate::is_constant_expression(by, &[])
}

/// `$setWindowFields` as mongod 8.2 parses it
/// (`DocumentSourceInternalSetWindowFields::createFromBson`'s caller, measured
/// 8.2.1, 2026-11-08): a `$sort` on its partition and `sortBy`, then the
/// `$_internalSetWindowFields` that runs the windows. A partition that is a
/// field path is sorted on as it is; a constant one is no partition; any
/// other is computed into a field by an `$addFields` first, and dropped by a
/// `$project` after. With neither a partition nor a `sortBy` there is no
/// `$sort`.
pub(crate) fn desugared_window(spec: &Document) -> Vec<Document> {
    let mut internal = Document::new();
    let mut sort = Document::new();
    let mut before = None;
    let mut after = None;
    match spec.get("partitionBy") {
        None => {}
        Some(by) if is_no_partition(by) => {}
        Some(by) => match partition_path(by) {
            Some(path) => {
                sort.insert(path, 1);
                internal.insert("partitionBy", by.clone());
            }
            None => {
                // An object is a value here, not more of the stage's fields
                // (measured 8.2.11, 2026-12-29).
                let by = match by {
                    Bson::Document(d) if !d.keys().any(|k| k.starts_with('$')) => {
                        Bson::from(doc! { "$expr": d.clone() })
                    }
                    by => by.clone(),
                };
                before = Some(doc! { "$addFields": { PARTITION_KEY: by } });
                sort.insert(PARTITION_KEY, 1);
                internal.insert("partitionBy", format!("${PARTITION_KEY}"));
                after = Some(doc! { "$project": { PARTITION_KEY: false, "_id": true } });
            }
        },
    }
    let on = sort.keys().next().cloned();
    let partitioned_on = |k: &str| on.as_deref() == Some(k);
    if let Some(Bson::Document(by)) = spec.get("sortBy") {
        // A field the partition sorts on already keeps its direction
        // (measured 8.2.11, 2026-12-31).
        for (k, v) in by.iter().filter(|(k, _)| !partitioned_on(k)) {
            sort.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in spec {
        if k != "partitionBy" {
            internal.insert(k.clone(), v.clone());
        }
    }
    let mut out: Vec<Document> = before.into_iter().collect();
    if !sort.is_empty() {
        out.push(doc! { WINDOW_SORT: sort });
    }
    out.push(doc! { "$_internalSetWindowFields": internal });
    out.extend(after);
    out
}

/// `pipeline` with each `$setWindowFields` and `$fill` as the stages mongod
/// parses it into ([`desugared_window`], [`desugared_fill`]).
pub(crate) fn desugared(pipeline: &[Bson]) -> Vec<Bson> {
    pipeline
        .iter()
        .flat_map(|stage| {
            let stages = match stage.as_document().and_then(|d| d.iter().next()) {
                Some((name, Bson::Document(spec))) if name == "$setWindowFields" => {
                    desugared_window(spec)
                }
                Some((name, Bson::Document(spec))) if name == "$fill" => desugared_fill(spec),
                _ => return vec![stage.clone()],
            };
            stages.into_iter().map(Bson::Document).collect()
        })
        .collect()
}

/// A `$fill` as the stages mongod parses it into: the window of the outputs
/// a `method` fills, then an `$addFields` of those a `value` does (measured
/// 8.2.11, 2026-12-29).
fn desugared_fill(spec: &Document) -> Vec<Document> {
    let window = secantus_core::fill::window(spec);
    let mut out = window.map_or_else(Vec::new, |window| desugared_window(&window));
    out.extend(secantus_core::fill::values(spec).map(|values| doc! { "$addFields": values }));
    out
}

/// The window functions that take no window, which mongod lists without one.
const WINDOWLESS: &[&str] = &[
    "$rank",
    "$denseRank",
    "$documentNumber",
    "$shift",
    "$expMovingAvg",
    "$locf",
    "$linearFill",
];

/// One `$_internalSetWindowFields` output as mongod 8.2.1 prints it back
/// (measured 2026-11-08): the function's argument with its literals as
/// `$const` and its own fields in the order the function serialises them,
/// `$count` as the `$sum` of 1 it is, and the window -- whole partition
/// when none was written -- except on the functions that take none.
fn listed_window_output(spec: &Document) -> Document {
    let window = spec.get("window");
    let Some((op, arg)) = spec.iter().find(|(k, _)| k.starts_with('$')) else {
        return spec.clone();
    };
    let field = |d: &Document, k: &str| d.get(k).map(constified);
    let listed = match (op.as_str(), arg) {
        ("$count", _) => doc! { "$sum": { "$const": 1 } },
        ("$rank" | "$denseRank" | "$documentNumber", _) => doc! { op.clone(): arg.clone() },
        ("$shift", Bson::Document(d)) => {
            let mut out = Document::new();
            if let Some(by) = d.get("by") {
                out.insert("by", by.clone());
            }
            if let Some(o) = field(d, "output") {
                out.insert("output", o);
            }
            out.insert("default", d.get("default").cloned().unwrap_or(Bson::Null));
            doc! { "$shift": out }
        }
        ("$expMovingAvg", Bson::Document(d)) => {
            let mut out = Document::new();
            if let Some(n) = d.get("N") {
                // Held as a `long long`.
                out.insert("N", as_i64(n).map_or_else(|| n.clone(), Bson::Int64));
            }
            if let Some(alpha) = d.get("alpha") {
                // Held as a decimal (`Decimal128(double)`, 15 digits).
                let as_decimal = secantus_core::expressions::evaluate(
                    &Document::new(),
                    &Bson::Document(doc! { "$toDecimal": alpha.clone() }),
                    &secantus_core::vars::Vars::new(),
                )
                .unwrap_or_else(|_| alpha.clone());
                out.insert("alpha", as_decimal);
            }
            if let Some(i) = field(d, "input") {
                out.insert("input", i);
            }
            doc! { "$expMovingAvg": out }
        }
        ("$topN" | "$bottomN" | "$top" | "$bottom", Bson::Document(d)) => {
            let mut out = Document::new();
            if let Some(n) = field(d, "n") {
                out.insert("n", n);
            }
            if let Some(o) = field(d, "output") {
                out.insert("output", o);
            }
            if let Some(by) = d.get("sortBy") {
                out.insert("sortBy", by.clone());
            }
            doc! { op.clone(): out }
        }
        ("$firstN" | "$lastN" | "$minN" | "$maxN", Bson::Document(d)) => {
            let mut out = Document::new();
            if let Some(n) = field(d, "n") {
                out.insert("n", n);
            }
            if let Some(i) = field(d, "input") {
                out.insert("input", i);
            }
            doc! { op.clone(): out }
        }
        ("$minMaxScaler", Bson::Document(d)) => {
            let mut out = Document::new();
            if let Some(i) = field(d, "input") {
                out.insert("input", i);
            }
            out.insert("min", d.get("min").cloned().unwrap_or(Bson::Int32(0)));
            out.insert("max", d.get("max").cloned().unwrap_or(Bson::Int32(1)));
            doc! { "$minMaxScaler": out }
        }
        ("$percentile" | "$median" | "$derivative" | "$integral", Bson::Document(d)) => {
            let mut out = d.clone();
            if let Some(i) = field(d, "input") {
                out.insert("input", i);
            }
            doc! { op.clone(): out }
        }
        (_, Bson::Array(items)) => {
            doc! { op.clone(): items.iter().map(constified).collect::<Vec<_>>() }
        }
        _ => doc! { op.clone(): constified(arg) },
    };
    let mut out = listed;
    match window {
        Some(w) => {
            out.insert("window", w.clone());
        }
        None if !WINDOWLESS.contains(&op.as_str()) => {
            out.insert("window", doc! { "documents": ["unbounded", "unbounded"] });
        }
        None => {}
    }
    out
}

/// A `$_internalSetWindowFields` spec as mongod prints it back.
fn listed_internal_window(spec: &Document) -> Document {
    let mut out = Document::new();
    for key in ["partitionBy", "sortBy"] {
        match spec.get(key) {
            Some(Bson::Document(by)) if key == "sortBy" => {
                out.insert(key, super::plan::sort_pattern(by));
            }
            Some(v) => {
                out.insert(key, v.clone());
            }
            None => {}
        }
    }
    let mut output = Document::new();
    if let Ok(fields) = spec.get_document("output") {
        for (k, v) in fields {
            let listed = match v {
                Bson::Document(f) => Bson::Document(listed_window_output(f)),
                other => other.clone(),
            };
            output.insert(k.clone(), listed);
        }
    }
    out.insert("output", output);
    out
}

/// The listed stages with each `$sort` and the `$limit` it takes as one
/// `$sort` with that `limit`, as mongod lists a `$sort` that absorbed a
/// `$limit` (measured 8.2.11, RM-538: `{$sort: {sortKey: {a: -1}, limit:
/// 1}}`). [`super::hoist::hoist_matches`] moved each `$limit` a `$sort`
/// takes to stand behind it; the `$sort` a `$rankFusion` or `$scoreFusion`
/// lists is followed by stages of its own (a `$replaceRoot`, a `$project`),
/// which the `$limit` passes as it does a pipeline's, a `$skip`'s amount
/// added to it. A window's `$sort` (`outputSortKeyMetadata`) takes none.
/// The stages the `$limit` passed return no more than it lets through.
pub(crate) fn fold_sort_limits(stages: &mut Vec<Bson>) {
    fold_lookup_unwinds(stages);
    let name = |s: &Bson| {
        s.as_document()
            .and_then(|d| d.keys().next().cloned())
            .unwrap_or_default()
    };
    let amount = |s: &Bson, op: &str| s.as_document().and_then(|d| d.get(op)).and_then(as_i64);
    let mut i = 0;
    while i < stages.len() {
        let takes = stages[i]
            .as_document()
            .and_then(|d| d.get_document("$sort").ok())
            .is_some_and(|spec| {
                spec.contains_key("sortKey")
                    && !spec.contains_key("limit")
                    && !spec.contains_key("outputSortKeyMetadata")
            });
        if !takes {
            i += 1;
            continue;
        }
        let mut skipped = 0_i64;
        let mut j = i + 1;
        let mut found = None;
        while j < stages.len() {
            match name(&stages[j]).as_str() {
                "$skip" => match amount(&stages[j], "$skip").and_then(|n| skipped.checked_add(n)) {
                    Some(sum) => skipped = sum,
                    None => break,
                },
                "$limit" => {
                    found = amount(&stages[j], "$limit")
                        .and_then(|n| n.checked_add(skipped))
                        .map(|total| (j, total));
                    break;
                }
                "$project" | "$addFields" | "$set" | "$replaceRoot" => {}
                // A `$lookup` or `$graphLookup` that absorbed an `$unwind`
                // changes the count.
                lookup @ ("$lookup" | "$graphLookup")
                    if !stages[j]
                        .as_document()
                        .and_then(|d| d.get_document(lookup).ok())
                        .is_some_and(|l| l.contains_key("unwinding")) => {}
                _ => break,
            }
            j += 1;
        }
        let Some((at, total)) = found else {
            i += 1;
            continue;
        };
        let removed = stages.remove(at);
        let let_through = removed
            .as_document()
            .and_then(|d| d.get("nReturned"))
            .and_then(as_i64);
        // Each passed stage returns no more than what the `$limit` let
        // through and the `$skip`s between it and the `$limit` dropped.
        let mut dropped = 0_i64;
        for k in (i..at).rev() {
            let stage = &mut stages[k];
            if let (Some(n), Some(Bson::Document(d))) = (let_through, Some(&mut *stage)) {
                if let Some(own) = d.get("nReturned").and_then(as_i64) {
                    d.insert("nReturned", Bson::Int64(own.min(n + dropped)));
                }
            }
            if name(stage) == "$skip" {
                dropped += amount(stage, "$skip").unwrap_or(0);
            }
        }
        if let Some(Bson::Document(stage)) = stages.get_mut(i) {
            if let Ok(spec) = stage.get_document_mut("$sort") {
                spec.insert("limit", Bson::Int64(total));
            }
        }
        i += 1;
    }
}

/// mongod absorbs a `$unwind` of a `$lookup`'s `as` field into the
/// `$lookup` (`DocumentSourceLookUp::doOptimizeAt`): it lists one `$lookup`
/// carrying `unwinding: {preserveNullAndEmptyArrays[, includeArrayIndex]}`,
/// whose counts are the unwound documents' (measured 8.2.11, RM-829). A
/// `$graphLookup` absorbs one the same way
/// (`DocumentSourceGraphLookUp::doOptimizeAt`, RM-1074).
pub(crate) fn fold_lookup_unwinds(stages: &mut Vec<Bson>) {
    let mut i = 0;
    while i + 1 < stages.len() {
        let lookup = if stages[i]
            .as_document()
            .is_some_and(|d| d.contains_key("$graphLookup"))
        {
            "$graphLookup"
        } else {
            "$lookup"
        };
        let as_field = stages[i]
            .as_document()
            .and_then(|d| d.get_document(lookup).ok())
            .filter(|l| !l.contains_key("unwinding"))
            .and_then(|l| l.get_str("as").ok())
            .map(str::to_owned);
        let unwind = stages[i + 1]
            .as_document()
            .and_then(|d| d.get_document("$unwind").ok())
            .cloned();
        let (Some(as_field), Some(unwind)) = (as_field, unwind) else {
            i += 1;
            continue;
        };
        if unwind.get_str("path").ok() != Some(format!("${as_field}").as_str()) {
            i += 1;
            continue;
        }
        let mut unwinding = doc! {
            "preserveNullAndEmptyArrays":
                unwind.get_bool("preserveNullAndEmptyArrays").unwrap_or(false),
        };
        if let Some(v) = unwind.get("includeArrayIndex") {
            unwinding.insert("includeArrayIndex", v.clone());
        }
        let after = stages
            .remove(i + 1)
            .as_document()
            .cloned()
            .unwrap_or_default();
        if let Some(Bson::Document(stage)) = stages.get_mut(i) {
            if let Ok(spec) = stage.get_document_mut(lookup) {
                spec.insert("unwinding", unwinding);
            }
            // The stats are the unwound documents'.
            for (k, v) in after {
                if k != "$unwind" {
                    stage.insert(k, v);
                }
            }
        }
        i += 1;
    }
}

/// A stage the planner left in the pipeline, as `explain` lists it: the
/// stages mongod parses it into, each printed as mongod prints it back
/// (measured 8.2.11).
pub(crate) fn listed_stage(stage: &Document, db: &str) -> Vec<Document> {
    let Some((name, arg)) = stage.iter().next() else {
        return vec![stage.clone()];
    };
    // The stages `$score`, `$rankFusion` and `$scoreFusion` run as, as mongod
    // lists the stages it desugars them into.
    if let Some(listed) = super::hybrid::listed(stage, db) {
        return listed;
    }
    if let Some(plain) = super::hybrid::unhidden(stage) {
        return listed_stage(&plain, db);
    }
    let wide = |v: &Bson| as_i64(v).map_or_else(|| v.clone(), Bson::Int64);
    let one = |d: Document| vec![d];
    let count_of = |field: &str| {
        doc! { field: { "$sum": { "$const": 1 } } }
    };
    match (name.as_str(), arg) {
        ("$unwind", Bson::String(path)) => one(doc! { "$unwind": { "path": path.clone() } }),
        ("$sort", Bson::Document(spec)) => {
            one(doc! { "$sort": { "sortKey": super::plan::sort_pattern(spec) } })
        }
        (WINDOW_SORT, Bson::Document(spec)) => one(doc! { "$sort": {
            "sortKey": super::plan::sort_pattern(spec),
            "outputSortKeyMetadata": true,
        } }),
        ("$setWindowFields", Bson::Document(spec)) => desugared_window(spec)
            .iter()
            .flat_map(|stage| listed_stage(stage, db))
            .collect(),
        ("$_internalSetWindowFields", Bson::Document(spec)) => {
            one(doc! { "$_internalSetWindowFields": listed_internal_window(spec) })
        }
        ("$out", Bson::String(coll)) => one(doc! { "$out": { "coll": coll.clone(), "db": db } }),
        ("$limit" | "$skip", n) => one(doc! { name.clone(): wide(n) }),
        ("$sample", Bson::Document(spec)) => {
            let mut out = spec.clone();
            if let Some(size) = spec.get("size") {
                out.insert("size", wide(size));
            }
            one(doc! { "$sample": out })
        }
        ("$match", Bson::Document(filter)) => {
            one(doc! { "$match": super::parsed::parsed_match_stage(filter) })
        }
        (super::hoist::PUSHED_MATCH, Bson::Document(filter)) => {
            one(doc! { "$match": filter.clone() })
        }
        (super::hoist::REDACT_MATCH, Bson::Document(filter)) => {
            one(doc! { "$match": super::parsed::parsed_match_stage(filter) })
        }
        ("$addFields" | "$set", Bson::Document(fields)) => {
            one(doc! { name.clone(): nested_fields(fields, &set_to) })
        }
        ("$project", Bson::Document(spec)) => match listed_projection(spec) {
            Some(p) => one(doc! { "$project": p }),
            None => one(stage.clone()),
        },
        // Its arguments in the order of its own (measured 8.2.11, 2026-12-29).
        ("$graphLookup", Bson::Document(spec)) => {
            const ORDER: [&str; 8] = [
                "from",
                "as",
                "connectToField",
                "connectFromField",
                "startWith",
                "depthField",
                "maxDepth",
                "restrictSearchWithMatch",
            ];
            let mut out = Document::new();
            for name in ORDER {
                if let Some(v) = spec.get(name) {
                    let v = match name {
                        "startWith" => constified(v),
                        "maxDepth" => wide(v),
                        _ => v.clone(),
                    };
                    out.insert(name, v);
                }
            }
            one(doc! { "$graphLookup": out })
        }
        ("$bucketAuto", Bson::Document(spec)) => match listed_bucket_auto(spec) {
            Some(d) => one(doc! { "$bucketAuto": d }),
            None => one(stage.clone()),
        },
        ("$unset", spec) => {
            let names: Vec<String> = match spec {
                Bson::String(f) => vec![f.clone()],
                Bson::Array(items) => items
                    .iter()
                    .filter_map(|i| i.as_str().map(str::to_string))
                    .collect(),
                _ => return one(stage.clone()),
            };
            // The exclusion it is parsed into.
            let spec: Document = names
                .into_iter()
                .map(|n| (n, Bson::Boolean(false)))
                .collect();
            match listed_projection(&spec) {
                Some(p) => one(doc! { "$project": p }),
                None => one(stage.clone()),
            }
        }
        // A collection-less source, as the stages mongod turns it into.
        ("$documents", docs) => vec![
            doc! { "$queue": [{}] },
            doc! { "$project": { "_id": true, "_tempDocumentsField": constified(docs) } },
            doc! { "$unwind": { "path": "$_tempDocumentsField" } },
            doc! { "$replaceRoot": { "newRoot": "$_tempDocumentsField" } },
        ],
        ("$replaceWith", root) => one(doc! { "$replaceRoot": { "newRoot": constified(root) } }),
        ("$replaceRoot", Bson::Document(spec)) => match spec.get("newRoot") {
            Some(root) => one(doc! { "$replaceRoot": { "newRoot": constified(root) } }),
            None => one(stage.clone()),
        },
        ("$group", Bson::Document(spec)) => match listed_group(spec) {
            Some(g) => one(doc! { "$group": g }),
            None => one(stage.clone()),
        },
        ("$count", Bson::String(field)) => {
            let mut group = doc! { "_id": { "$const": Bson::Null } };
            group.extend(count_of(field));
            group.insert("$willBeMerged", false);
            vec![
                doc! { "$group": group },
                doc! { "$project": { field.clone(): true, "_id": false } },
            ]
        }
        ("$sortByCount", by) => {
            let mut group = doc! { "_id": constified(by) };
            group.extend(count_of("count"));
            group.insert("$willBeMerged", false);
            vec![
                doc! { "$group": group },
                doc! { "$sort": { "sortKey": { "count": -1 } } },
            ]
        }
        ("$bucket", Bson::Document(spec)) => match listed_bucket(spec) {
            Some(group) => vec![
                doc! { "$group": group },
                doc! { "$sort": { "sortKey": { "_id": 1 } } },
            ],
            None => one(stage.clone()),
        },
        ("$facet", Bson::Document(facets)) => {
            let mut out = Document::new();
            for (field, sub) in facets {
                let Bson::Array(stages) = sub else {
                    return one(stage.clone());
                };
                let mut listed = vec![Bson::Document(doc! { "$internalFacetTeeConsumer": {} })];
                // mongod optimizes the sub-pipeline as it does a pipeline
                // (RM-538).
                for s in super::hoist::optimized_sub_pipeline(stages)
                    .iter()
                    .filter_map(Bson::as_document)
                {
                    listed.extend(listed_stage(s, db).into_iter().map(Bson::Document));
                }
                fold_sort_limits(&mut listed);
                out.insert(field.clone(), listed);
            }
            one(doc! { "$facet": out })
        }
        // A `$unionWith` whose pipeline makes its own documents lists the
        // stages it runs, `$documents` as the four it is (measured 8.2.11,
        // RM-539). One over a collection is explained as an aggregate of its own
        // after the listing (`union::explain_unions`, RM-426).
        ("$unionWith", Bson::Document(spec))
            if !spec.contains_key("coll")
                && spec
                    .get_array("pipeline")
                    .ok()
                    .and_then(|p| p.first())
                    .and_then(Bson::as_document)
                    .is_some_and(|s| s.contains_key("$documents")) =>
        {
            // Optimized as a pipeline of its own: the `$replaceRoot` of
            // `$documents` is one of the stages a `$match` moves ahead of.
            let mut out = spec.clone();
            let sub: Vec<&Document> = spec
                .get_array("pipeline")
                .into_iter()
                .flatten()
                .filter_map(Bson::as_document)
                .collect();
            let mut stages: Vec<Document> =
                sub.first().map(|s| listed_stage(s, db)).unwrap_or_default();
            stages.truncate(3);
            let rest: Vec<Bson> = sub[1..]
                .iter()
                .map(|s| Bson::Document((*s).clone()))
                .collect();
            let mut after = desugared(&rest);
            after.insert(
                0,
                Bson::Document(doc! { "$replaceRoot": { "newRoot": "$_tempDocumentsField" } }),
            );
            for stage in super::hoist::hoist_matches(&after) {
                if let Bson::Document(d) = stage {
                    stages.extend(listed_stage(&d, db));
                }
            }
            out.insert("pipeline", stages);
            one(doc! { "$unionWith": out })
        }
        // mongod's order, with the `let` a pipeline always has and the
        // `$cmd.aggregate` a `$lookup` without `from` reads (RM-413, 8.2.11).
        ("$lookup", Bson::Document(spec)) => {
            let mut out = Document::new();
            let from = spec
                .get("from")
                .cloned()
                .unwrap_or_else(|| crate::aggregate::COLLECTIONLESS_COLL.into());
            out.insert("from", from);
            for k in ["as", "localField", "foreignField"] {
                if let Some(v) = spec.get(k) {
                    out.insert(k, v.clone());
                }
            }
            if spec.contains_key("pipeline") {
                let lets = spec
                    .get("let")
                    .cloned()
                    .unwrap_or_else(|| Document::new().into());
                out.insert("let", lets);
            }
            for (k, v) in spec {
                if !out.contains_key(k) {
                    out.insert(k.clone(), v.clone());
                }
            }
            one(doc! { "$lookup": out })
        }
        ("$merge", into) => {
            let spec = match into {
                Bson::Document(d) => d.clone(),
                other => doc! { "into": other.clone() },
            };
            let target = match spec.get("into") {
                Some(Bson::String(coll)) => doc! { "db": db, "coll": coll.clone() },
                Some(Bson::Document(d)) => d.clone(),
                _ => Document::new(),
            };
            let pick = |field: &str, default: Bson| spec.get(field).cloned().unwrap_or(default);
            one(doc! { "$merge": {
                "into": target,
                "on": pick("on", Bson::String("_id".into())),
                "whenMatched": pick("whenMatched", Bson::String("merge".into())),
                "whenNotMatched": pick("whenNotMatched", Bson::String("insert".into())),
                "allowMergeOnNullishValues": true,
            } })
        }
        _ => one(stage.clone()),
    }
}

/// Fields whose dotted names mongod prints as nested documents, each value
/// passed through `value`.
/// What a field is set to, as listed. An object is listed in the `$expr` the
/// user wrote, which sets it apart from the fields of a path (measured 8.2.11,
/// 2026-12-29).
fn set_to(v: &Bson) -> Bson {
    let listed = constified(v);
    let held = v.as_document().is_some_and(|d| d.contains_key("$expr"));
    match &listed {
        Bson::Document(d) if held && d.is_empty() => Bson::Document(doc! { "$const": listed }),
        Bson::Document(d) if held && !d.keys().any(|k| k.starts_with('$')) => {
            Bson::Document(doc! { "$expr": listed })
        }
        _ => listed,
    }
}

fn nested_fields(fields: &Document, value: &dyn Fn(&Bson) -> Bson) -> Document {
    let mut out = Document::new();
    for (k, v) in fields {
        let mut parts: Vec<&str> = k.split('.').collect();
        let last = parts.pop().unwrap_or_default();
        let mut at = &mut out;
        for p in parts {
            if !matches!(at.get(p), Some(Bson::Document(_))) {
                at.insert(p, Document::new());
            }
            at = match at.get_mut(p) {
                Some(Bson::Document(d)) => d,
                _ => return fields.clone(),
            };
        }
        at.insert(last, value(v));
    }
    out
}

/// An exclusion's fields as mongod prints them at each level: those it
/// drops, then those it reaches into (measured 8.2.11, 2026-12-01).
fn fields_before_paths(spec: Document) -> Document {
    let (paths, fields): (Vec<_>, Vec<_>) = spec
        .into_iter()
        .partition(|(_, v)| matches!(v, Bson::Document(_)));
    let paths = paths.into_iter().map(|(k, v)| match v {
        Bson::Document(d) => (k, Bson::Document(fields_before_paths(d))),
        other => (k, other),
    });
    fields.into_iter().chain(paths).collect()
}

/// An inclusion's fields as mongod prints them at each level: those it
/// keeps, then those it computes or reaches into, as written (measured
/// 8.2.11, 2026-12-01).
fn flags_first(spec: Document) -> Document {
    if spec.keys().any(|k| k.starts_with('$')) {
        return spec;
    }
    let (flags, others): (Vec<_>, Vec<_>) = spec
        .into_iter()
        .partition(|(_, v)| matches!(v, Bson::Boolean(_)));
    let others = others.into_iter().map(|(k, v)| match v {
        Bson::Document(d) => (k, Bson::Document(flags_first(d))),
        other => (k, other),
    });
    flags.into_iter().chain(others).collect()
}

/// A `$project` as mongod prints it back: an inclusion leads with `_id:
/// true` (or ends with `_id: false`), plain fields before nested ones and
/// expressions; an exclusion lists its fields, then `_id: true` (or leads
/// with `_id: false`). `None`: a shape this does not print.
fn listed_projection(spec: &Document) -> Option<Document> {
    let on = |v: &Bson| match v {
        Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => {
            Some(crate::util::truthy(v))
        }
        _ => None,
    };
    let id = spec.get("_id");
    let id_on = id.map(on);
    // A nested exclusion (`{d: {e: 0}}`) is one of its path's.
    fn dropped(v: &Bson) -> Option<Bson> {
        match v {
            Bson::Document(d) if d.keys().next().is_some_and(|k| !k.starts_with('$')) => d
                .iter()
                .map(|(k, v)| Some((k.clone(), dropped(v)?)))
                .collect::<Option<Document>>()
                .map(Bson::Document),
            Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => {
                (!crate::util::truthy(v)).then_some(Bson::Boolean(false))
            }
            _ => None,
        }
    }
    // `{_id: {x: 0}}` drops a path as `{"_id.x": 0}` does.
    let id_path = id.is_some_and(|v| v.as_document().is_some() && dropped(v).is_some());
    let rest: Vec<(&String, &Bson)> = spec
        .iter()
        .filter(|(k, _)| *k != "_id" || id_path)
        .collect();
    let exclusion = !rest.is_empty() && rest.iter().all(|(_, v)| dropped(v).is_some());
    let nested = |plain: &[(&String, &Bson)], value: &dyn Fn(&Bson) -> Bson| {
        let d: Document = plain
            .iter()
            .map(|(k, v)| ((*k).clone(), (*v).clone()))
            .collect();
        nested_fields(&d, value)
    };
    let mut out = Document::new();
    if exclusion || (rest.is_empty() && id_on == Some(Some(false))) {
        if id_on == Some(Some(false)) {
            out.insert("_id", false);
        }
        out.extend(fields_before_paths(nested(&rest, &|v| {
            dropped(v).unwrap_or(Bson::Boolean(false))
        })));
        if !out.contains_key("_id") {
            out.insert("_id", true);
        }
        return Some(out);
    }
    if rest.iter().any(|(_, v)| on(v) == Some(false)) {
        return None;
    }
    let plain: Vec<(&String, &Bson)> = rest
        .iter()
        .filter(|(k, v)| on(v) == Some(true) && !k.contains('.'))
        .copied()
        .collect();
    // A computed `_id` is printed among the other expressions.
    let others: Vec<(&String, &Bson)> = spec
        .iter()
        .filter(|(k, v)| {
            if *k == "_id" {
                on(v).is_none()
            } else {
                !(on(v) == Some(true) && !k.contains('.'))
            }
        })
        .collect();
    let value = |v: &Bson| match on(v) {
        Some(b) => Bson::Boolean(b),
        None => match v {
            Bson::Document(d) if !d.keys().any(|k| k.starts_with('$')) => {
                Bson::Document(listed_projection(d).map_or_else(
                    || d.clone(),
                    |mut p| {
                        if !d.contains_key("_id") {
                            p.remove("_id");
                        }
                        p
                    },
                ))
            }
            other => set_to(other),
        },
    };
    let keep_id = id_on != Some(Some(false));
    let computed_id = id.is_some_and(|v| on(v).is_none());
    if keep_id && !computed_id {
        out.insert("_id", true);
    }
    out.extend(nested(&plain, &value));
    out.extend(flags_first(nested(&others, &value)));
    if !keep_id {
        out.insert("_id", false);
    }
    Some(out)
}

/// A `$group` as mongod prints it back: literals as `$const`, `$count` as a
/// sum of ones, and `$willBeMerged`.
fn listed_group(spec: &Document) -> Option<Document> {
    let mut out = Document::new();
    for (k, v) in spec {
        if k == "_id" {
            out.insert("_id", constified(v));
            continue;
        }
        let acc = v.as_document()?;
        let (op, arg) = acc.iter().next()?;
        let listed = if op == "$count" {
            doc! { "$sum": { "$const": 1 } }
        } else {
            doc! { op.clone(): constified(arg) }
        };
        out.insert(k.clone(), listed);
    }
    out.insert("$willBeMerged", false);
    Some(out)
}

/// A `$bucketAuto` as mongod prints it back: its default `output` filled in
/// (measured 8.2.11, 2026-11-30).
fn listed_bucket_auto(spec: &Document) -> Option<Document> {
    let buckets = spec.get("buckets")?;
    let mut out = doc! {
        "groupBy": constified(spec.get("groupBy")?),
        "buckets": as_i64(buckets)
            .and_then(|n| i32::try_from(n).ok())
            .map_or_else(|| buckets.clone(), Bson::Int32),
    };
    if let Some(g) = spec.get("granularity") {
        out.insert("granularity", g.clone());
    }
    let output = match spec.get_document("output") {
        Ok(output) => {
            let mut listed = listed_group(output)?;
            listed.remove("$willBeMerged");
            listed
        }
        Err(_) => doc! { "count": { "$sum": { "$const": 1 } } },
    };
    out.insert("output", output);
    Some(out)
}

/// A `$bucket` as the `$group` mongod turns it into: a `$switch` over the
/// boundaries.
pub(crate) fn listed_bucket(spec: &Document) -> Option<Document> {
    let by = constified(spec.get("groupBy")?);
    let bounds = spec.get_array("boundaries").ok()?;
    let branches: Vec<Bson> = bounds
        .windows(2)
        .map(|pair| {
            Bson::Document(doc! {
                "case": { "$and": [
                    { "$gte": [by.clone(), { "$const": pair[0].clone() }] },
                    { "$lt": [by.clone(), { "$const": pair[1].clone() }] },
                ] },
                "then": { "$const": pair[0].clone() },
            })
        })
        .collect();
    let mut switch = doc! { "branches": branches };
    if let Some(d) = spec.get("default") {
        switch.insert("default", doc! { "$const": d.clone() });
    }
    let mut group = doc! { "_id": { "$switch": switch } };
    match spec.get_document("output") {
        Ok(output) => {
            for (k, v) in output {
                let acc = v.as_document()?;
                let (op, arg) = acc.iter().next()?;
                group.insert(k.clone(), doc! { op.clone(): constified(arg) });
            }
        }
        Err(_) => {
            group.insert("count", doc! { "$sum": { "$const": 1 } });
        }
    }
    group.insert("$willBeMerged", false);
    Some(group)
}

/// The stages a `$sortByCount` or a `$bucket` runs as, in the form this
/// server executes (a `$literal` where mongod's listing writes `$const`):
/// the `$group` and the `$sort` after it, whose memory the explain of the
/// stage reports (RM-071).
pub(crate) fn runnable_desugar(stage: &Document) -> Option<Vec<Document>> {
    fn literal(v: &Bson) -> Bson {
        match v {
            Bson::Document(d) => Bson::Document(
                d.iter()
                    .map(|(k, v)| {
                        let k = if k == "$const" {
                            "$literal"
                        } else {
                            k.as_str()
                        };
                        (k.to_string(), literal(v))
                    })
                    .collect(),
            ),
            Bson::Array(a) => Bson::Array(a.iter().map(literal).collect()),
            other => other.clone(),
        }
    }
    let (group, sort) = match stage.iter().next()? {
        (name, by) if name == "$sortByCount" => (
            doc! { "_id": by.clone(), "count": { "$sum": 1 } },
            doc! { "count": -1 },
        ),
        (name, Bson::Document(spec)) if name == "$bucket" => {
            let mut group = listed_bucket(spec)?;
            group.remove("$willBeMerged");
            (
                literal(&Bson::Document(group)).as_document()?.clone(),
                doc! { "_id": 1 },
            )
        }
        _ => return None,
    };
    Some(vec![doc! { "$group": group }, doc! { "$sort": sort }])
}

/// Whether a stage is, as mongod runs it, stages that end in a `$sort`: a
/// `$sortByCount` or `$bucket` (a `$group` and a `$sort`), or a
/// `$rankFusion` / `$scoreFusion`, whose end sorts by the fused score. A
/// `$limit` behind it is taken by that `$sort`, which reads every document
/// the stages before it made.
pub(crate) fn ends_in_sort(stage: &Document) -> bool {
    runnable_desugar(stage).is_some() || stage.contains_key("$_secantusFuse")
}

/// Whether a stage reads something other than the collection's documents,
/// so that no query is planned in front of it.
pub(crate) fn own_source(stage: &Document) -> bool {
    matches!(
        stage.keys().next().map(String::as_str),
        Some(
            "$collStats"
                | "$indexStats"
                | "$documents"
                | "$currentOp"
                | "$listSessions"
                | crate::vector_pipeline::STAGE
                | crate::vector_pipeline::LIST_STAGE
        )
    )
}

/// The pipeline a `find` on a view runs after the view's own.
pub(crate) fn find_as_pipeline(s: &Shape) -> Vec<Document> {
    let mut out = Vec::new();
    if !s.filter.is_empty() {
        out.push(doc! { "$match": s.filter.clone() });
    }
    if let Some(sort) = s.sort.as_ref().filter(|x| !x.is_empty()) {
        out.push(doc! { "$sort": sort.clone() });
    }
    if s.skip > 0 {
        out.push(doc! { "$skip": Bson::Int64(s.skip) });
    }
    if s.limit > 0 {
        out.push(doc! { "$limit": Bson::Int64(s.limit) });
    }
    if let Some(p) = s.projection.as_ref().filter(|x| !x.is_empty()) {
        out.push(doc! { "$project": p.clone() });
    }
    out
}

/// The command as `explain` hands it back. `count` and `findAndModify` come
/// back parsed, in their own field order and without `$db`; the rest come
/// back as sent, with `$db` added.
pub(crate) fn echo(inner: &Document, db: &str) -> Document {
    let name = inner.keys().next().cloned().unwrap_or_default();
    let wide = |v: &Bson| as_i64(v).map_or_else(|| v.clone(), Bson::Int64);
    let late = ["maxTimeMS", "comment"];
    let mut out = Document::new();
    let ordered: &[&str] = match name.to_ascii_lowercase().as_str() {
        "count" => &["query", "limit", "skip", "hint", "collation"],
        "findandmodify" => &[
            "query",
            "fields",
            "sort",
            "hint",
            "collation",
            "arrayFilters",
            "remove",
            "update",
            "upsert",
            "new",
            "bypassDocumentValidation",
            "let",
        ],
        _ => {
            let mut plain = inner.clone();
            plain.insert("$db", db);
            return plain;
        }
    };
    let count = ordered[1] == "limit";
    if let Some(target) = inner.get(&name) {
        out.insert(
            if count { "count" } else { "findAndModify" },
            target.clone(),
        );
    }
    for field in ordered {
        let value = match (inner.get(*field), *field) {
            (None | Some(Bson::Null), "query") => Bson::Document(Document::new()),
            (None | Some(Bson::Null), _) => continue,
            (Some(v), "limit") => Bson::Int64(as_i64(v).unwrap_or(0).abs()),
            (Some(v), "skip") => wide(v),
            (Some(Bson::String(s)), "hint") => Bson::Document(doc! { "$hint": s.clone() }),
            (Some(v), "remove" | "new" | "upsert" | "bypassDocumentValidation") => {
                Bson::Boolean(crate::util::truthy(v))
            }
            (Some(v), _) => v.clone(),
        };
        out.insert(*field, value);
    }
    for (k, v) in inner.iter().skip(1) {
        if !ordered.contains(&k.as_str()) && !late.contains(&k.as_str()) && !k.starts_with('$') {
            out.insert(k.clone(), v.clone());
        }
    }
    for field in late {
        if let Some(v) = inner.get(field) {
            out.insert(
                field,
                if field == "maxTimeMS" {
                    wide(v)
                } else {
                    v.clone()
                },
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{absorb, find, Shape};
    use bson::{doc, Document};

    /// A `$unwind` of the `as` field folds into the `$lookup`, its counts
    /// with it; one of another path stays (mongod 8.2.11, RM-829).
    #[test]
    fn an_unwind_of_the_as_field_folds_into_the_lookup() {
        use bson::Bson;
        let mut stages = vec![
            Bson::Document(doc! { "$lookup": { "from": "d", "as": "z" }, "nReturned": 3_i64 }),
            Bson::Document(doc! {
                "$unwind": { "path": "$z", "includeArrayIndex": "i" }, "nReturned": 5_i64,
            }),
            Bson::Document(doc! { "$lookup": { "from": "d", "as": "y" } }),
            Bson::Document(doc! { "$unwind": { "path": "$other" } }),
        ];
        super::fold_lookup_unwinds(&mut stages);
        assert_eq!(
            stages,
            vec![
                Bson::Document(doc! {
                    "$lookup": { "from": "d", "as": "z", "unwinding": {
                        "preserveNullAndEmptyArrays": false, "includeArrayIndex": "i",
                    } },
                    "nReturned": 5_i64,
                }),
                Bson::Document(doc! { "$lookup": { "from": "d", "as": "y" } }),
                Bson::Document(doc! { "$unwind": { "path": "$other" } }),
            ]
        );
    }

    /// A `$graphLookup` absorbs the `$unwind` of its `as` field the same
    /// way (mongod 8.2.11, RM-1074).
    #[test]
    fn an_unwind_of_the_as_field_folds_into_the_graph_lookup() {
        use bson::Bson;
        let mut stages = vec![
            Bson::Document(doc! { "$graphLookup": { "from": "d", "as": "z" } }),
            Bson::Document(doc! { "$unwind": { "path": "$z" } }),
        ];
        super::fold_lookup_unwinds(&mut stages);
        assert_eq!(
            stages,
            vec![Bson::Document(doc! {
                "$graphLookup": { "from": "d", "as": "z", "unwinding": {
                    "preserveNullAndEmptyArrays": false,
                } },
            })]
        );
    }

    fn absorbed(pipeline: Vec<Document>) -> Shape {
        let mut shape = find("c", &doc! { "find": "c" }).expect("a find shape");
        absorb(&mut shape, &pipeline);
        shape
    }

    /// A `$skip` that takes every document a `$limit` ahead of it passes
    /// leaves the query a limit of 0 over a skip of the smaller of the two
    /// (measured 8.2.11, RM-10022), and a `$skip` or `$limit` behind that
    /// changes neither.
    #[test]
    fn a_skip_past_a_limit_is_a_spent_limit() {
        let s = absorbed(vec![doc! { "$limit": 5 }, doc! { "$skip": 7 }]);
        assert_eq!((s.skip, s.limit, s.spent), (5, 0, true));
        let s = absorbed(vec![
            doc! { "$skip": 2 },
            doc! { "$limit": 5 },
            doc! { "$skip": 5 },
        ]);
        assert_eq!((s.skip, s.limit, s.spent), (7, 0, true));
        let s = absorbed(vec![
            doc! { "$limit": 5 },
            doc! { "$skip": 2 },
            doc! { "$skip": 4 },
            doc! { "$limit": 1 },
        ]);
        assert_eq!((s.skip, s.limit, s.spent), (5, 0, true));
        let s = absorbed(vec![doc! { "$limit": 5 }, doc! { "$skip": 3 }]);
        assert_eq!((s.skip, s.limit, s.spent), (3, 2, false));
    }

    /// mongod 8.2.11 reads `[$project, $limit, $match]` as `[$limit,
    /// $match, $project]`: the query takes the `$limit`, and projects what
    /// the two stages it leaves read (RM-308).
    #[test]
    fn a_match_goes_ahead_of_a_projection_a_limit_moved_past() {
        let s = absorbed(vec![
            doc! { "$project": { "x": 1 } },
            doc! { "$limit": 3 },
            doc! { "$match": { "x": 1 } },
        ]);
        assert_eq!(s.limit, 3);
        assert_eq!(s.projection, Some(doc! { "_id": 1, "x": 1 }));
        assert_eq!(
            s.rest,
            vec![
                doc! { "$match": { "x": 1 } },
                doc! { "$project": { "x": 1 } }
            ]
        );
    }

    /// The same through an `$addFields`, which keeps the number of
    /// documents too (RM-371).
    #[test]
    fn a_limit_goes_ahead_of_a_reshape() {
        let s = absorbed(vec![
            doc! { "$addFields": { "w": 1 } },
            doc! { "$limit": 3 },
            doc! { "$match": { "x": 1 } },
        ]);
        assert_eq!(s.limit, 3);
        assert_eq!(
            s.rest,
            vec![
                doc! { "$match": { "x": 1 } },
                doc! { "$addFields": { "w": 1 } }
            ]
        );
    }

    /// A `$limit` moves ahead only as far as the query: not behind an
    /// `$unwind`, nor behind a `$match` that a `$limit` already keeps out
    /// of the query (8.2.11).
    #[test]
    fn a_limit_stays_where_the_query_cannot_reach_it() {
        let unwound = absorbed(vec![
            doc! { "$unwind": "$t" },
            doc! { "$project": { "x": 1 } },
            doc! { "$limit": 2 },
        ]);
        assert_eq!(unwound.limit, 0);
        assert_eq!(
            unwound.rest[1..],
            [doc! { "$project": { "x": 1 } }, doc! { "$limit": 2 }]
        );
        let paged = absorbed(vec![
            doc! { "$limit": 3 },
            doc! { "$match": { "x": 1 } },
            doc! { "$project": { "x": 1 } },
            doc! { "$limit": 2 },
        ]);
        assert_eq!(paged.limit, 3);
        assert_eq!(
            paged.rest,
            vec![
                doc! { "$match": { "x": 1 } },
                doc! { "$project": { "x": 1 } },
                doc! { "$limit": 2 },
            ]
        );
    }
}
