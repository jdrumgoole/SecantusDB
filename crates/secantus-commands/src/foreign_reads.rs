//! What a pipeline's reads of its other collections (a `$lookup`'s, a
//! `$graphLookup`'s) examine, which mongod 8.2.11 adds to the command's
//! `keysExamined` and `docsExamined`.
//!
//! Each such read is planned as mongod plans it. One through an index is run
//! by that plan, so its documents come in the plan's order; a scan is counted
//! without being made again, since the caller holds the collection.

use crate::aggregate::resolve_view;
use crate::explain::order::{find_counted, stream_plan, uncounted, Ask, StreamFlags};
use crate::explain::{JoinStrategy, Node};
use crate::storage::Storage;
use crate::CommandError;
use bson::{Bson, Document};
use secantus_core::collation::Collation;
use secantus_core::vars::Vars;
use std::cell::Cell;

thread_local! {
    /// The keys and documents the running command's reads of its other
    /// collections examined.
    static EXAMINED: Cell<(i64, i64)> = const { Cell::new((0, 0)) };
    /// A `$lookup` is run again to learn what mongod's run of it costs, not
    /// for its result: it examines nothing more.
    static MODELLED: Cell<bool> = const { Cell::new(false) };
    /// A cursor has run the stages before, for the documents ahead of these.
    static CONTINUED: Cell<bool> = const { Cell::new(false) };
}

/// Restores what a flag was when dropped.
#[must_use = "the flag goes back when this guard drops"]
pub(crate) struct Flag(&'static std::thread::LocalKey<Cell<bool>>, bool);

impl Drop for Flag {
    fn drop(&mut self) {
        self.0.with(|f| f.set(self.1));
    }
}

/// Count no read until the guard drops: a run made for what it costs.
pub(crate) fn modelled() -> Flag {
    Flag(&MODELLED, MODELLED.with(|m| m.replace(true)))
}

/// Whether the running stages are a [`modelled`] run.
pub(crate) fn is_modelled() -> bool {
    MODELLED.with(Cell::get)
}

/// The stages run until the guard drops go on from where an earlier batch of
/// documents left them (`on`): what mongod reads once has been read.
pub(crate) fn continued(on: bool) -> Flag {
    Flag(&CONTINUED, CONTINUED.with(|c| c.replace(on)))
}

/// Whether the running stages are [`continued`].
pub(crate) fn is_continued() -> bool {
    CONTINUED.with(Cell::get)
}

/// The stages run until the guard drops are a `$facet`'s or a `$lookup`'s,
/// which begin there, wherever the stage they are in goes on from.
pub(crate) fn nested() -> Flag {
    continued(false)
}

/// What a read made by its plan came to.
#[derive(Default)]
pub(crate) struct Read {
    /// What it examined is known, and counted.
    pub counted: bool,
    /// Its documents, in the plan's order, where the plan hands them over.
    pub rows: Option<Vec<Document>>,
}

impl Read {
    fn nothing_to_count() -> Read {
        Read {
            counted: true,
            rows: None,
        }
    }
}

/// Count `keys` and `docs` more.
pub(crate) fn note(keys: i64, docs: i64) {
    if is_modelled() || crate::explain::order::is_uncounted() {
        return;
    }
    EXAMINED.with(|e| {
        let (k, d) = e.get();
        e.set((k + keys, d + docs));
    });
}

/// The stages that ran since `before` ([`so_far`]) are to run again over the
/// same documents: mongod runs them once.
pub(crate) fn back_to(before: (i64, i64)) {
    EXAMINED.with(|e| e.set(before));
}

/// What the reads made in `read` counted, taken out of the command's count.
pub(crate) fn apart<T>(read: impl FnOnce() -> T) -> (T, (i64, i64)) {
    let before = take();
    let made = read();
    let own = EXAMINED.with(|e| e.replace(before));
    (made, own)
}

/// What the command's reads of other collections examined, taken.
pub(crate) fn take() -> (i64, i64) {
    EXAMINED.with(Cell::take)
}

/// How many documents `db.coll` holds.
fn records(storage: &dyn Storage, db: &str, coll: &str) -> i64 {
    storage
        .collection_sizes(db, coll)
        .map_or(0, |s| s.records.max(0))
}

/// Whether the read of `plan` is one scan of the whole collection, a sort
/// above it or not.
fn scans_all(plan: &Node) -> bool {
    match plan.without_paging() {
        Node::CollScan { .. } => true,
        Node::Sort { input, .. } => scans_all(input),
        _ => false,
    }
}

/// A stage that makes its documents from something other than the
/// collection's.
fn own_source(stage: &Bson) -> bool {
    matches!(
        crate::agg_stream::stage_name(stage),
        "$geoNear"
            | "$collStats"
            | "$indexStats"
            | "$documents"
            | "$planCacheStats"
            | "$search"
            | "$searchMeta"
            | "$vectorSearch"
            | "$rankFusion"
            | "$scoreFusion"
            | "$sample"
    )
}

/// Count what the read of the time-series collection `db.coll` at the front
/// of `stages` examines: the buckets, and the keys of an index over them.
pub(crate) fn time_series_front(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    stages: &[Bson],
    hint: Option<&Bson>,
    vars: &Vars,
    collation: Option<&Collation>,
) -> Option<(i64, i64)> {
    use crate::agg_stream::stage_name;
    let waiting = stages
        .iter()
        .position(|s| crate::union_reads::waits(stage_name(s)))
        .unwrap_or(stages.len());
    // A sort the buckets' order answers waits for nothing, and a `$limit`
    // behind it ends the read early: no count rather than every bucket's.
    if let Some(by) = (stages.get(waiting))
        .and_then(Bson::as_document)
        .and_then(|s| s.get_document("$sort").ok())
    {
        let layout = crate::ts_store::layout_of(storage, db, coll)?;
        let ordered = by.keys().next().is_some_and(|k| {
            let root = k.split('.').next().unwrap_or(k);
            *k == layout.time || layout.meta.as_deref() == Some(root)
        });
        let limited = (stages[waiting + 1..].iter())
            .map(stage_name)
            .take_while(|name| !crate::union_reads::waits(name))
            .any(|name| name == "$limit");
        if ordered && limited {
            return None;
        }
    }
    let joins = stages
        .iter()
        .position(|s| {
            matches!(
                stage_name(s),
                "$lookup" | "$graphLookup" | "$unionWith" | "$facet"
            )
        })
        .unwrap_or(stages.len());
    // The stage that waits may choose the read (a `$group` of each series'
    // first document, a `$sort`); one that cannot be run so is left off.
    let ends = [(waiting + 1).min(stages.len()), waiting, joins.min(waiting)];
    let mut tried = None;
    for end in ends.into_iter().filter(|end| *end <= joins) {
        if tried == Some(end) {
            continue;
        }
        tried = Some(end);
        let ask = crate::agg_stream::Ask {
            db,
            coll,
            ns: &format!("{db}.{coll}"),
            pipeline: &stages[..end],
            hint,
            vars,
            batch_size: 0,
            command: &Document::new(),
            collation,
            direct: true,
            kept: 0,
            reads: None,
            in_union: false,
        };
        if let Some((examined, _)) = crate::agg_stream::examined_by(storage, &ask) {
            return Some(examined);
        }
    }
    None
}

/// What the query at the front of `stages` reads, in its plan's order, for
/// the stages to run over: the collection beneath a view, the stages with
/// the view's own, and the documents. `None` where the plan reads the
/// collection in its own order.
pub(crate) type Front = Option<(String, Vec<Bson>, Vec<Document>)>;

/// [`read`], with the documents the whole of `stages` is to run over.
pub(crate) fn read_front(
    storage: &dyn Storage,
    db: &str,
    from: &str,
    stages: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
) -> Result<Front, CommandError> {
    let mut front = None;
    read_as(
        storage,
        db,
        from,
        stages,
        vars,
        collation,
        false,
        Some(&mut front),
    )?;
    Ok(front)
}

/// Count the read that `stages`, a pipeline over `db.from`, makes. Where its
/// plan reads an index and hands over whole documents, they are returned, in
/// the plan's order: all the pipeline would read.
pub(crate) fn read(
    storage: &dyn Storage,
    db: &str,
    from: &str,
    stages: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
    sbe: bool,
) -> Result<Read, CommandError> {
    read_as(storage, db, from, stages, vars, collation, sbe, None)
}

/// What the read of `whole`, a pipeline over `db.base`, examines when an
/// index answers its `$group`: only the keys that needs.
pub(crate) fn grouped_by_an_index(
    storage: &dyn Storage,
    (db, base): (&str, &str),
    whole: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
) -> Option<(i64, i64)> {
    if !crate::explain::tries_distinct_group(storage, db, base, whole) {
        return None;
    }
    let grouped = whole
        .iter()
        .position(|s| crate::agg_stream::stage_name(s) == "$group")
        .map_or(whole, |at| &whole[..=at]);
    let ask = crate::agg_stream::Ask {
        db,
        coll: base,
        ns: &format!("{db}.{base}"),
        pipeline: grouped,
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
    crate::agg_stream::examined_by(storage, &ask).map(|(examined, _)| examined)
}

#[allow(clippy::too_many_arguments)]
fn read_as(
    storage: &dyn Storage,
    db: &str,
    from: &str,
    stages: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
    sbe: bool,
    front: Option<&mut Front>,
) -> Result<Read, CommandError> {
    if is_modelled() || crate::explain::order::is_uncounted() {
        return Ok(Read::nothing_to_count());
    }
    let viewed = crate::views::is_view(storage, db, from);
    let (base, written) = if viewed {
        resolve_view(storage, db, from, stages.to_vec())?
    } else {
        (from.to_string(), stages.to_vec())
    };
    if written.first().is_some_and(own_source)
        || crate::text_pipeline::searches(&written)
        || !storage.collection_exists(db, &base).unwrap_or(false)
    {
        return Ok(Read::nothing_to_count());
    }
    if crate::ts_store::layout_of(storage, db, &base).is_some() {
        let examined = time_series_front(storage, db, &base, &written, None, vars, collation);
        if let Some((keys, docs)) = examined {
            note(keys, docs);
        }
        return Ok(Read::nothing_to_count());
    }
    let whole = crate::explain::hoist::hoist_runnable(&written);
    if let Some((keys, docs)) = grouped_by_an_index(storage, (db, &base), &whole, vars, collation) {
        note(keys, docs);
        return Ok(Read::nothing_to_count());
    }
    let mut q = crate::explain::pipeline_canonical(&base, &whole);
    // A `$setWindowFields` behind nothing but `$match`es sorts in the plan.
    if q.sort.is_none() && q.limit == 0 && q.skip == 0 {
        let behind = whole
            .iter()
            .position(|s| crate::agg_stream::stage_name(s) != "$match")
            .unwrap_or(whole.len());
        q.sort = crate::aggregate::window_sort(&whole[behind..])
            .flatten()
            .filter(crate::explain::order::plain_sort);
    }
    let ask = Ask {
        db,
        coll: &base,
        filter: &q.filter,
        sort: q.sort.as_ref(),
        hint: None,
        collation,
        vars,
        limit: if q.limit > 0 {
            q.limit.saturating_add(q.skip)
        } else {
            0
        },
        asked: crate::near::Asked {
            skip: q.skip,
            limit: q.limit,
            sort: q.sort.as_ref(),
            projection: q.projection.as_ref(),
            cached: true,
            sbe,
            no_fields: crate::explain::pipeline_reads_no_field(
                storage, db, &base, &whole, None, collation,
            ),
            ..Default::default()
        },
    };
    // The read is made here for its caller, or for what it counts: its
    // locks, yields and checks are the caller's to model.
    let quiet = crate::topstats::uncounted();
    let own = secantus_core::deadline::own_checks_only();
    let made = secantus_core::deadline::without_counting(|| {
        uncounted(|| {
            let plan = stream_plan(
                storage,
                &ask,
                0,
                ask.limit,
                q.projection.as_ref(),
                false,
                StreamFlags {
                    sorts_documents: true,
                    ..Default::default()
                },
            )?;
            let whole_scan =
                plan.as_ref().is_some_and(scans_all) && (q.limit == 0 || q.sort.is_some());
            if whole_scan {
                return Ok(Some((0, records(storage, db, &base), None)));
            }
            let Some(mut counted) =
                find_counted(storage, &ask, q.projection.as_ref(), front.is_some(), false)?
            else {
                return Ok(None);
            };
            // A plan that answers from index keys hands over no whole
            // documents: the stages are to have them all the same.
            if front.is_some() && (q.projection.is_some() || ask.asked.no_fields) {
                let whole = Ask {
                    asked: crate::near::Asked {
                        no_fields: false,
                        ..ask.asked
                    },
                    vars,
                    ..ask
                };
                if let Some(fetched) = find_counted(storage, &whole, None, true, false)? {
                    counted.docs = fetched.docs;
                    counted.sort_input = fetched.sort_input;
                }
            }
            if front.is_some() {
                // What a sort in memory took in is sorted by the stage.
                let input = counted.sort_input.take().unwrap_or(counted.docs);
                let examined = (counted.keys_examined, counted.docs_examined);
                return Ok(Some((examined.0, examined.1, Some(input))));
            }
            let rows = (!viewed && q.skip == 0 && q.projection.is_none()).then_some(counted.docs);
            Ok::<_, crate::storage::StorageError>(Some((
                counted.keys_examined,
                counted.docs_examined,
                rows,
            )))
        })
    });
    drop(own);
    drop(quiet);
    // A query the plan cannot evaluate fails where the pipeline runs it,
    // with the pipeline's error -- but for one that failed as plans were
    // tried, which says so.
    if let Err(e @ crate::storage::StorageError::Planner { .. }) = made {
        return Err(crate::aggregate::running_error(crate::util::command_error(
            e,
        )));
    }
    let Ok(Some((keys, docs, rows))) = made else {
        secantus_core::deadline::poll_now()?;
        return Ok(Read::default());
    };
    note(keys, docs);
    let mut rows = rows.map(crate::util::decode_docs).transpose()?;
    if let Some(front) = front {
        *front = rows.take().map(|rows| (base, written, rows));
    }
    Ok(Read {
        counted: true,
        rows,
    })
}

/// Count a `$graphLookup` search that its restriction rules out by what it
/// says of `field`, the one searched: mongod reads for it, where a query
/// saying both would not be run (measured 8.2.11, 2027-01-01).
pub(crate) fn ruled_out(
    storage: &dyn Storage,
    db: &str,
    from: &str,
    search: &Document,
    restrict: &Document,
) {
    let never = |filter: &Document| {
        crate::explain::parsed::parsed_query(filter).contains_key("$alwaysFalse")
    };
    if never(search) && !never(restrict) {
        note(0, records(storage, db, from));
    }
}

/// Count the scans the slot-based engine's join of `rows` documents with
/// `db.from` makes (mongod 8.2.11): a hash join scans it once for the whole
/// stage (`first`: it has not yet), a nested loop once for each document.
pub(crate) fn scanned(
    storage: &dyn Storage,
    db: &str,
    from: &str,
    strategy: JoinStrategy,
    first: bool,
    rows: usize,
) {
    let times = match strategy {
        JoinStrategy::Hash => i64::from(first),
        JoinStrategy::Nested => rows as i64,
        JoinStrategy::Missing | JoinStrategy::Seek | JoinStrategy::Dynamic => 0,
    };
    if times > 0 {
        note(0, records(storage, db, from).saturating_mul(times));
    }
}

/// Whether the join reads `from` by a plan of its own for `doc`: always in
/// the classic engine (`strategy` `None`), and in the slot-based one where it
/// seeks an index.
pub(crate) fn seeks(strategy: Option<JoinStrategy>, doc: &Document, local: &str) -> bool {
    match strategy {
        None | Some(JoinStrategy::Seek) => true,
        // The index's collation is not the query's: only a scan compares a
        // string as the query does.
        Some(JoinStrategy::Dynamic) => !secantus_core::all_values_at_path(doc, local)
            .into_iter()
            .any(has_text),
        Some(_) => false,
    }
}

/// Whether the one index that can serve an equality on `field` of `db.from`
/// is on that field alone, and holds every document: the equality then
/// examines a key and a document for each one it finds, whatever reads it,
/// and needs no plan of its own.
pub(crate) fn one_plain_index(
    storage: &dyn Storage,
    db: &str,
    from: &str,
    field: &str,
) -> Result<bool, CommandError> {
    if crate::views::is_view(storage, db, from) {
        return Ok(false);
    }
    let indexes = storage
        .list_indexes(db, from)
        .map_err(crate::util::command_error)?;
    let mut plain = 0;
    for index in &indexes {
        let Ok(key) = index.get_document("key") else {
            return Ok(false);
        };
        let Some((first, direction)) = key.iter().next() else {
            continue;
        };
        if first.contains("$**") {
            return Ok(false);
        }
        if first != field {
            continue;
        }
        let whole = ["partialFilterExpression", "sparse", "hidden", "collation"]
            .iter()
            .all(|option| !index.contains_key(*option));
        if key.len() > 1 || !whole || crate::util::as_i64(direction).is_none() {
            return Ok(false);
        }
        plain += 1;
    }
    Ok(plain == 1)
}

/// Whether `doc` joins on one value that an index finds by its key alone.
pub(crate) fn one_plain_value(doc: &Document, local: &str, collation: Option<&Collation>) -> bool {
    match secantus_core::all_values_at_path(doc, local)[..] {
        // The index's collation is the simple one.
        [Bson::String(_)] => collation.is_none(),
        [value] => matches!(
            value,
            Bson::Int32(_)
                | Bson::Int64(_)
                | Bson::Double(_)
                | Bson::ObjectId(_)
                | Bson::Boolean(_)
                | Bson::DateTime(_)
        ),
        _ => false,
    }
}

/// A document [`seeks`] says no to: a dynamic join scans for it.
pub(crate) fn not_sought(
    storage: &dyn Storage,
    db: &str,
    from: &str,
    strategy: Option<JoinStrategy>,
) {
    if strategy == Some(JoinStrategy::Dynamic) {
        note(0, records(storage, db, from));
    }
}

/// Whether a collation changes how `value` compares.
fn has_text(value: &Bson) -> bool {
    match value {
        Bson::String(_) | Bson::Symbol(_) => true,
        Bson::Array(items) => items.iter().any(has_text),
        Bson::Document(d) => d.values().any(has_text),
        _ => false,
    }
}

/// A `$facet`'s pipeline with each `$sort`, `$skip` and `$limit` ahead of the
/// joins it waits behind, where mongod 8.2.11 runs it: a join keeps every
/// document, and a sort on its own field stays.
pub(crate) fn paged_first(pipeline: &[Bson]) -> Vec<Bson> {
    let mut stages = pipeline.to_vec();
    for i in 1..stages.len() {
        let mut at = i;
        while at > 0 && goes_ahead(&stages[at], &stages[at - 1]) {
            stages.swap(at, at - 1);
            at -= 1;
        }
    }
    stages
}

/// Whether `stage` may go ahead of the join `join`.
fn goes_ahead(stage: &Bson, join: &Bson) -> bool {
    use crate::agg_stream::stage_name;
    if !matches!(stage_name(join), "$lookup" | "$graphLookup") {
        return false;
    }
    match stage_name(stage) {
        "$limit" | "$skip" => true,
        "$sort" => {
            let made = join
                .as_document()
                .and_then(|d| d.values().next())
                .and_then(Bson::as_document)
                .and_then(|spec| spec.get_str("as").ok());
            let keys = stage
                .as_document()
                .and_then(|d| d.get_document("$sort").ok());
            made.zip(keys).is_some_and(|(made, keys)| {
                let made = made.split('.').next().unwrap_or_default();
                keys.iter().all(|(path, order)| {
                    // `{$meta: ...}` is of the document, whatever its name.
                    !matches!(order, Bson::Document(_)) && path.split('.').next() != Some(made)
                })
            })
        }
        _ => false,
    }
}

/// How a `$facet` runs its pipelines over `input` documents, which it counts
/// after each pass over them (mongod 8.2.11, measured 2027-01-01). Each
/// pipeline but the last stops at the end of the shared buffer until the rest
/// have read it, unless a `$limit` ended it before: the one that stopped is
/// resumed in a second pass, and what every pipeline had examined by the end
/// of the first is counted again. An input of more than one buffer (100 MiB)
/// takes more passes, which are not counted here.
pub(crate) struct Passes(bool);

impl Passes {
    pub(crate) fn over(pipelines: &[Vec<Bson>], input: usize) -> Passes {
        let paused = |p: &Vec<Bson>| !ends_early(p, input);
        let ahead = &pipelines[..pipelines.len().saturating_sub(1)];
        Passes(input > 0 && ahead.iter().any(paused))
    }

    /// Count again what the pipeline at `at` examined, from `before` on, by
    /// the end of the first pass.
    pub(crate) fn recount(
        &self,
        pipelines: &[Vec<Bson>],
        at: usize,
        input: usize,
        before: (i64, i64),
    ) {
        let pipeline = &pipelines[at];
        let stopped = at + 1 < pipelines.len() && !ends_early(pipeline, input);
        // A pipeline that stopped has made the joins ahead of its first
        // stage that waits for every document.
        if self.0 && !(stopped && joins_late(pipeline)) {
            let (keys, docs) = EXAMINED.with(Cell::get);
            note(keys - before.0, docs - before.1);
        }
    }
}

/// What the command's reads of other collections have examined so far.
pub(crate) fn so_far() -> (i64, i64) {
    EXAMINED.with(Cell::get)
}

/// Whether a `$limit` ends `pipeline` within its first `input` documents.
pub(crate) fn ends_early(pipeline: &[Bson], input: usize) -> bool {
    use crate::agg_stream::stage_name;
    let mut skipped = 0i64;
    for stage in pipeline {
        let count = || {
            stage
                .as_document()
                .and_then(|d| d.values().next())
                .and_then(crate::util::as_i64)
        };
        match stage_name(stage) {
            "$skip" => skipped = skipped.saturating_add(count().unwrap_or(0)),
            "$limit" => {
                return count().is_some_and(|n| skipped.saturating_add(n) <= input as i64);
            }
            "$lookup" | "$graphLookup" | "$addFields" | "$set" | "$project" | "$unset"
            | "$replaceRoot" | "$replaceWith" => {}
            _ => return false,
        }
    }
    false
}

/// Whether `pipeline` reads another collection behind a stage that waits for
/// every document, or after its own.
fn joins_late(pipeline: &[Bson]) -> bool {
    use crate::agg_stream::stage_name;
    let mut waits = false;
    pipeline.iter().any(|stage| {
        let name = stage_name(stage);
        waits |= matches!(
            name,
            "$sort"
                | "$group"
                | "$bucket"
                | "$bucketAuto"
                | "$sortByCount"
                | "$count"
                | "$setWindowFields"
                | "$unionWith"
        );
        waits && matches!(name, "$lookup" | "$graphLookup" | "$unionWith")
    })
}
