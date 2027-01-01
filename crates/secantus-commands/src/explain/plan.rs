//! Choosing the plan mongod would report for a query.
//!
//! This reproduces the planner's RULES: which predicates bound which index,
//! what is left for the fetch to recheck, when an index serves the sort or
//! covers the projection. When several plans could serve one query and the
//! caller holds the collection, mongod's trial between them is counted
//! (`super::trial`): one plan per index a predicate bounds, and a walk of
//! each index that returns the sort when none of those does. Plans the
//! trial scores alike, and every choice made without the collection, fall
//! to a fixed order of preference (`preference`).

use super::bounds::{intersect, leaf_bounds, union, Ctx, Interval, Tight};
use super::exec::Env;
use super::node::{Filter, IndexInfo, IxScan, Node, OplogScan, RidRange, Stats};
use crate::storage::StorageError;
use bson::{doc, Bson, Document};
use secantus_core::collation::Collation;
use secantus_core::fallback::Fallback;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

thread_local! {
    /// Whether the operation running on this thread times its planning,
    /// and the time it has spent (`None`: it has planned nothing yet):
    /// the `planningTimeMicros` of its `Slow query` line (RM-023).
    static PLANNING: std::cell::Cell<(bool, Option<std::time::Duration>)> =
        const { std::cell::Cell::new((false, None)) };
    /// How deep in the planner the thread is: a plan made inside another
    /// is part of the outer one's time.
    static DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Whether the operation has made its planning's interrupt checks
    /// ([`planning_checks`]): it plans many times, mongod once.
    static CHECKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The planner met a query with more than one candidate plan, whose
    /// planning checks are the enumerator's ([`enumerated_scans`], RM-1102).
    static MULTI: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// What [`enumerated_checks`] counted for it, when it could.
    static ENUMERATED: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// The next plan is made without the trial mongod runs for it, whose
    /// candidates' scans are counted all the same ([`plan_untried`]).
    static UNTRIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the operation has made the checks of planning its `$group` as
    /// a DISTINCT_SCAN ([`group_scan_checks`]).
    static GROUP_TRIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The plan cache's active entry served the query's plan: mongod builds
    /// it from the entry (`planFromCache`), one check per scan.
    static CACHE_SERVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// An operation begins on this thread: it has planned nothing.
pub(crate) fn begin_operation() {
    CHECKED.with(|c| c.set(false));
    GROUP_TRIED.with(|g| g.set(false));
    UNTRIED.with(|u| u.set(false));
    MULTI.with(|m| m.set(false));
    ENUMERATED.with(|e| e.set(None));
    CACHE_SERVED.with(|c| c.set(false));
}

/// A `$near` the planner refuses (no index serves it, a hint names one that
/// cannot, a hint names none): mongod's `prepare` makes its one check after
/// `finishPrepare` fails as it does after it succeeds, and no scan was
/// built, so a refused query counts one where a planned one counts a scan
/// more (measured 8.2.11, 2026-12-11: 4 beside a plan's 5).
pub(crate) fn refused_plan() {
    if !CHECKED.with(|c| c.replace(true)) {
        let _ = secantus_core::deadline::check_for_interrupt();
    }
}

/// The checks of planning `node`'s query again from the start, as
/// `CachedPlanStage::replan` does when the cached plan ran out of its works:
/// one for each index scan the access planner builds and one when it is done
/// (see [`planning_checks`]), over a plan of one candidate (RM-1101).
pub(crate) fn replanned(node: &Node) {
    fn leaves(node: &Node) -> Option<usize> {
        match node {
            Node::CollScan { .. } => Some(0),
            Node::IxScan(scan) | Node::CountScan(scan) => Some(usize::from(!scan.whole)),
            Node::Fetch { input, .. }
            | Node::Sort { input, .. }
            | Node::TextMatch { input, .. }
            | Node::Skip(_, input)
            | Node::Limit(_, input)
            | Node::Projection { input, .. }
            | Node::ReturnKey(input)
            | Node::SortKeyGenerator(input) => leaves(input),
            _ => None,
        }
    }
    match leaves(node) {
        Some(n) => {
            for _ in 0..=n {
                let _ = secantus_core::deadline::check_for_interrupt();
            }
        }
        None => secantus_core::deadline::unmatched(),
    }
}

/// A collection scan the planner builds for a query this planner does not
/// run (the buckets of a time-series collection under `$lookup`): its one
/// check, as [`planning_checks`] makes for a `COLLSCAN` (RM-1101).
pub(crate) fn planned_collection_scan() {
    planned_scans(0);
}

/// The checks of a plan of `index_scans` index scans the access planner
/// builds (`makeLeafNode`, one each) and the one `prepare` makes when it
/// is done, for a query this planner does not run (the buckets of a
/// time-series collection): a collection scan is the case of none
/// (RM-1101).
pub(crate) fn planned_scans(index_scans: usize) {
    if !CHECKED.with(|c| c.replace(true)) {
        for _ in 0..=index_scans {
            let _ = secantus_core::deadline::check_for_interrupt();
        }
    }
}

/// The interrupt checks mongod's planning makes, once per operation, from
/// the outermost call into the planner (RM-360): one per index scan the
/// access planner builds (`QueryPlannerAccess::makeLeafNode`) and one when
/// it is done (`PrepareExecutionHelper::prepare`), or the express
/// executor's one; none for a walk of a whole index (`IxScan::whole`); none for a `RECORD_STORE_FAST_COUNT`, a `DISTINCT_SCAN`
/// without a query, or an IDHACK, which mongod builds without its planner
/// (an upsert's or a `count`'s `_id` lookup; measured 8.2.11, 2026-11-08
/// and 2026-11-09). A write's are its write plan's ([`write`]). A failed check trips the
/// command (`deadline::tripped`). A plan with more than one candidate
/// ([`candidates`]) has the leaves of all of mongod's enumerated plans,
/// which this planner does not build, so its count is not mongod's.
fn planning_checks(node: &Node, distinct_without_query: bool) {
    if DEPTH.with(std::cell::Cell::get) != 1 || CHECKED.with(|c| c.replace(true)) {
        return;
    }
    // A plan the cache served is built from its entry: one check per scan,
    // none for the enumeration (measured 8.2.11, 2026-12-10: the third run
    // of `{x: {$gt: 1}, y: 1}` over `x_1` and `y_1` counts 4, the first two
    // 8).
    if CACHE_SERVED.with(std::cell::Cell::take) {
        fn scans(node: &Node) -> Option<usize> {
            match node {
                Node::CollScan { .. } => Some(0),
                Node::IxScan(scan) | Node::CountScan(scan) | Node::DistinctScan(scan, ..) => {
                    Some(usize::from(!scan.whole))
                }
                Node::Fetch { input, .. }
                | Node::Sort { input, .. }
                | Node::TextMatch { input, .. }
                | Node::Skip(_, input)
                | Node::Limit(_, input)
                | Node::Projection { input, .. }
                | Node::SortKeyGenerator(input)
                | Node::Count(input)
                | Node::Update(input)
                | Node::Delete { input, .. } => scans(input),
                Node::Or(inputs)
                | Node::TextOr(inputs)
                | Node::AndSorted(inputs)
                | Node::SortMerge { inputs, .. } => inputs.iter().map(scans).sum::<Option<usize>>(),
                _ => None,
            }
        }
        MULTI.with(|m| m.set(false));
        ENUMERATED.with(|e| e.set(None));
        match scans(node) {
            Some(n) => {
                for _ in 0..n {
                    let _ = secantus_core::deadline::check_for_interrupt();
                }
            }
            None => secantus_core::deadline::unmatched(),
        }
        return;
    }
    // More than one candidate plan: mongod's checks are one per scan of
    // every plan its enumerator builds, plus the planner's own (RM-1102).
    if MULTI.with(|m| m.replace(false)) {
        use secantus_core::deadline::{check_for_interrupt, unmatched};
        match ENUMERATED.with(std::cell::Cell::take) {
            Some(scans) => {
                for _ in 0..=scans {
                    let _ = check_for_interrupt();
                }
            }
            None => unmatched(),
        }
        return;
    }
    fn leaves(node: &Node) -> Option<usize> {
        match node {
            Node::CollScan { .. } => Some(0),
            // A walk of the whole index is built without a check.
            Node::IxScan(scan) | Node::CountScan(scan) | Node::DistinctScan(scan, ..) => {
                Some(usize::from(!scan.whole))
            }
            Node::Fetch { input, .. }
            | Node::Sort { input, .. }
            | Node::TextMatch { input, .. }
            | Node::Skip(_, input)
            | Node::Limit(_, input)
            | Node::Projection { input, .. }
            | Node::ReturnKey(input)
            | Node::SortKeyGenerator(input)
            | Node::Count(input)
            | Node::Update(input)
            | Node::Delete { input, .. } => leaves(input),
            _ => None,
        }
    }
    /// An `_id` lookup mongod answers with IDHACK, which it builds without
    /// its planner (`isIdHackEligibleQuery`): an upsert's, a `count`'s.
    fn id_hack(node: &Node) -> bool {
        match node {
            Node::IdHack(_) => true,
            Node::Count(input)
            | Node::Update(input)
            | Node::Delete { input, .. }
            | Node::Projection { input, .. } => id_hack(input),
            _ => false,
        }
    }
    use secantus_core::deadline::{check_for_interrupt, unmatched};
    let checks = match node {
        _ if id_hack(node) => Some(0),
        Node::FastCount => Some(0),
        Node::DistinctScan(..) if distinct_without_query => Some(0),
        Node::Projection { input, .. }
            if distinct_without_query && matches!(**input, Node::DistinctScan(..)) =>
        {
            Some(0)
        }
        Node::Express { .. } | Node::ExpressWrite { .. } => Some(1),
        other => leaves(other).map(|n| n + 1),
    };
    match checks {
        Some(n) => {
            for _ in 0..n {
                let _ = check_for_interrupt();
            }
        }
        None => unmatched(),
    }
}

/// Times one call into the planner, when the outermost.
#[must_use = "the planning is timed while it lives"]
pub(crate) struct Timing(Option<std::time::Instant>);

/// Times a plan its caller settles without the planner, as mongod plans
/// it all the same: an `EOF` for a collection that is not there, a
/// `RECORD_STORE_FAST_COUNT` for a `count` with no query. Its line and
/// entry carry the `planningTimeMicros` (measured 8.2.11, RM-363).
pub(crate) fn planned_apart() -> Timing {
    plans_nothing();
    timing()
}

/// The operation's plan is made here without the collection, so without the
/// trial of its candidates: their scans are counted nonetheless.
pub(crate) fn plan_untried() {
    UNTRIED.with(|u| u.set(true));
}

/// How mongod planned a `$group` an index's keys might answer.
pub(crate) enum GroupScan<'a> {
    /// A DISTINCT_SCAN answers it, its plan built from the plan cache.
    Cached(&'a Node),
    /// A DISTINCT_SCAN answers it.
    Planned,
    /// None does: the query is planned again as any other.
    Refused,
}

/// Plan a `$group` as a DISTINCT_SCAN by `go`, which plans more than once,
/// making no checks; [`group_scan_checks`] makes mongod's.
pub(crate) fn without_checks<R>(go: impl FnOnce() -> R) -> R {
    let kept = CHECKED.with(|c| c.replace(true));
    let out = go();
    CHECKED.with(|c| c.set(kept));
    MULTI.with(|m| m.set(false));
    ENUMERATED.with(|e| e.set(None));
    CACHE_SERVED.with(|c| c.set(false));
    out
}

/// The checks of trying a `$group` over `q` as a DISTINCT_SCAN: a planning
/// of its own, one for each scan its enumerator builds and the one when it
/// is done, or the plan's scans alone when the plan cache gave it. A query
/// no such scan answers is then planned again, with that plan's checks; a
/// hinted one only once (measured 8.2.11, 2027-01-01).
pub(crate) fn group_scan_checks(q: &Query, catalog: &[Arc<IndexInfo>], found: GroupScan) {
    use secantus_core::deadline::{check_for_interrupt, unmatched};
    if CHECKED.with(std::cell::Cell::get) || GROUP_TRIED.with(|g| g.replace(true)) {
        return;
    }
    let refused = matches!(found, GroupScan::Refused);
    if refused && q.hint != Hint::None {
        return;
    }
    match found {
        // A walk of the whole index is built without a check.
        GroupScan::Cached(_) if q.canonical.is_empty() => {}
        GroupScan::Cached(node) => match distinct_scan_of(node) {
            Some(Node::DistinctScan(scan, ..)) if scan.whole => {}
            Some(_) => {
                let _ = check_for_interrupt();
            }
            None => unmatched(),
        },
        _ if q.canonical.is_empty() => {
            let _ = check_for_interrupt();
        }
        _ => {
            let _timing = timing();
            let node = find_plan(q, catalog);
            if let Some(scans) = enumerated_scans(q, catalog, Some(&node)) {
                MULTI.with(|m| m.set(true));
                ENUMERATED.with(|e| e.set(Some(scans)));
            }
            planning_checks(&node, false);
        }
    }
    CHECKED.with(|c| c.set(false));
    MULTI.with(|m| m.set(false));
    ENUMERATED.with(|e| e.set(None));
    if !refused {
        plans_nothing();
    }
}

/// The query about to be planned is served by the plan cache's active entry:
/// mongod builds its plan from it, one check per scan (see
/// [`planning_checks`]).
pub(crate) fn plan_is_cached() {
    CACHE_SERVED.with(|c| c.set(true));
}

/// Whether [`plan_is_cached`] was said of the query about to be planned,
/// which it is no longer.
pub(crate) fn take_cache_served() -> bool {
    CACHE_SERVED.with(std::cell::Cell::take)
}

/// Whether the operation has its planning checks still to make.
pub(crate) fn checks_owed() -> bool {
    !CHECKED.with(std::cell::Cell::get)
}

/// The operation plans again, as mongod's `$unionWith` does for its
/// sub-pipeline when its cursor reaches it: its planning makes its checks
/// again, once ([`plans_nothing`] after it).
pub(crate) fn plans_again() {
    CHECKED.with(|c| c.set(false));
    GROUP_TRIED.with(|g| g.set(false));
    UNTRIED.with(|u| u.set(false));
    MULTI.with(|m| m.set(false));
    ENUMERATED.with(|e| e.set(None));
    CACHE_SERVED.with(|c| c.set(false));
}

/// The operation makes no planning checks (RM-360): its plan was settled
/// without the planner ([`planned_apart`]), or it is a `getMore`, which
/// runs the plan its cursor has and plans nothing on mongod.
pub(crate) fn plans_nothing() {
    CHECKED.with(|c| c.set(true));
}

fn timing() -> Timing {
    let depth = DEPTH.with(|d| d.replace(d.get() + 1));
    let armed = PLANNING.with(|p| p.get().0);
    Timing((depth == 0 && armed).then(std::time::Instant::now))
}

impl Drop for Timing {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        if let Some(began) = self.0 {
            PLANNING.with(|p| {
                let (armed, spent) = p.get();
                p.set((armed, Some(spent.unwrap_or_default() + began.elapsed())));
            });
        }
    }
}

/// Times the operation's planning until it drops ([`PlanningScope::micros`]).
pub(crate) struct PlanningScope((bool, Option<std::time::Duration>));

/// Start timing the planning of the operation running on this thread.
pub(crate) fn planning_scope() -> PlanningScope {
    PlanningScope(PLANNING.with(|p| p.replace((true, None))))
}

impl PlanningScope {
    /// The planning time so far, in microseconds; `None` when nothing was
    /// planned.
    pub(crate) fn micros(&self) -> Option<i64> {
        planning_spent().map(|d| d.as_micros() as i64)
    }
}

impl Drop for PlanningScope {
    fn drop(&mut self) {
        PLANNING.with(|p| p.set(self.0));
    }
}

/// The planning time spent so far by the operation running on this thread.
pub(crate) fn planning_spent() -> Option<std::time::Duration> {
    PLANNING.with(|p| p.get().1)
}

/// The index a query asked for.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Hint {
    None,
    /// `{$natural: ±1}`: true is backward.
    Natural(bool),
    Index(String),
}

/// `implies`, asked once for each index filter: the planner asks about every
/// index at every branch of an `$or`, and the answer is the whole query's.
pub(crate) fn answered_once(implies: impl Fn(&Document) -> bool) -> impl Fn(&Document) -> bool {
    let known: std::cell::RefCell<Vec<(Document, bool)>> = Default::default();
    move |partial| {
        let held = known
            .borrow()
            .iter()
            .find(|(p, _)| p == partial)
            .map(|(_, a)| *a);
        held.unwrap_or_else(|| {
            let answer = implies(partial);
            known.borrow_mut().push((partial.clone(), answer));
            answer
        })
    }
}

/// Everything about a query the plan depends on.
#[derive(Clone)]
pub(crate) struct Query<'a> {
    pub canonical: &'a Document,
    pub sort: Option<&'a Document>,
    pub projection: Option<&'a Document>,
    pub skip: i64,
    pub limit: i64,
    /// The limit is 0, as a pipeline's `$limit` behind which a `$skip` took
    /// every document leaves it ([`super::shape::Shape::spent`]): `limit: 0`
    /// alone is no limit.
    pub spent: bool,
    pub hint: Hint,
    pub collation: Option<&'a Collation>,
    pub min_max: bool,
    /// The `_id` ends a `min` / `max` sets on a hinted clustered scan
    /// (`min` inclusive, `max` exclusive), as `explain` plans it.
    pub clustered_ends: Option<(Option<&'a Bson>, Option<&'a Bson>)>,
    pub return_key: bool,
    pub show_record_id: bool,
    pub batch_size: bool,
    /// The command reads index keys only (`count`).
    pub keys_only: bool,
    /// The query is a pipeline's front whose group reads no field of its
    /// documents: its bounds are as tight as a `count`'s, though it is
    /// planned and tried as a `find` (measured 8.2.11, RM-862).
    pub no_fields: bool,
    /// The query has a projection of its own, whether or not `projection`
    /// gives it to be planned, or is a branch of an `$or` whose query
    /// projects or searches for text: an equality on a unique index then
    /// leaves its other plans to be tried ([`Query::strips`]). A
    /// `findAndModify`'s `fields` is none (measured 8.2.11, 2027-01-01).
    pub projected: bool,
    /// Whether a stage behind the query reads metadata of its documents.
    pub read_behind: bool,
    /// A field the command wants from the index itself (`distinct`'s key).
    pub wanted: Option<&'a str>,
    /// Whether the query implies an index's partial filter.
    pub implies: &'a dyn Fn(&Document) -> bool,
    /// The query reads the oplog.
    pub oplog: OplogRead,
    /// The query is an aggregate's front that mongod runs in SBE: planned
    /// by the classic planner without index intersections, and cached by
    /// what its winner read (measured 8.2.11, 2026-11-08: `{a: 3, b: 5}`
    /// over `a_1` and `b_1` tries the two scans and no `AND_SORTED`).
    pub sbe: bool,
    /// What the caller can say of the collection: mongod runs its candidate
    /// plans against the data and keeps the one that finishes first, and
    /// with this the planner can count what each would read.
    pub trial: Option<&'a Trial<'a>>,
}

impl Query<'_> {
    /// Whether an equality on a unique field leaves the planner no other
    /// index (`stripUnneededAssignments`). It does not beside a projection,
    /// which another index might cover, nor beside a `$text`, which only its
    /// own index answers (measured 8.2.11, 2026-12-29).
    fn strips(&self, parts: &[Document]) -> bool {
        parts.len() >= 2
            && !self.projected
            && self.projection.is_none_or(Document::is_empty)
            && !parts.iter().any(crate::text::holds)
    }
}

/// Which scan of `local.oplog.rs` a query is planned as, if it reads that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OplogRead {
    /// It reads another collection.
    No,
    Scan,
    Tailable,
}

impl OplogRead {
    pub fn of(db: &str, coll: &str, tailable: bool) -> OplogRead {
        match (crate::util::is_oplog(db, coll), tailable) {
            (false, _) => OplogRead::No,
            (true, false) => OplogRead::Scan,
            (true, true) => OplogRead::Tailable,
        }
    }
}

/// The collection, for counting what a candidate plan reads.
pub(crate) struct Trial<'a> {
    /// How many documents it holds, when the caller counted them.
    pub total: Option<usize>,
    /// How many of them the query matches, when the caller knows.
    pub matched: Option<usize>,
    /// The documents themselves, read only when a count needs them.
    pub whole: &'a dyn Whole,
    /// The plans the last counted trial ran, as `explain` lists them.
    pub ranked: RefCell<Vec<Ranked>>,
    /// mongod's plan cache, which a read consults before any trial and
    /// writes after one (`super::plan_cache`). `explain` passes none: it
    /// neither reads nor writes the cache.
    pub cache: Option<&'a dyn CacheHook>,
    /// The query's active cache entry ran in place of a trial and did no
    /// worse than it allowed: mongod runs it under a CACHED_PLAN stage
    /// (`CachedPlanStage`), which a replanned query's does not keep.
    pub cached_ran: std::cell::Cell<bool>,
    /// What choosing the plan failed with ([`Failure`]).
    pub failure: Failure,
}

/// An error a filter met on a document while the plan was chosen. mongod
/// fails the command with it before it runs: under `MULTIPLANNER`'s prefix
/// when its trial of the candidates met it, and as it is when the plan
/// cache's active plan, run in the trial's place, did (measured 8.2.11,
/// 2026-12-01, RM-937). Any candidate's error ends the trial, whichever
/// would have won.
#[derive(Default)]
pub(crate) struct Failure {
    /// Filters that fail are kept here; off, they are taken for filters
    /// that do not match.
    pub on: bool,
    met: RefCell<Option<Fallback>>,
    cached: std::cell::Cell<bool>,
}

impl Failure {
    pub(crate) fn watching(on: bool) -> Failure {
        Failure {
            on,
            ..Default::default()
        }
    }

    /// `docs`' environment, whose filters' errors are kept here. What an
    /// earlier run over fewer documents met is forgotten: over too few, a
    /// plan reads documents out of turn (`over_reach`).
    fn env<'a>(&'a self, docs: &'a Docs) -> Env<'a> {
        *self.met.borrow_mut() = None;
        Env {
            ends: (None, None),
            rids: None,
            failed: self.on.then_some(&self.met),
            ..docs.env()
        }
    }

    fn is_met(&self) -> bool {
        self.met.borrow().is_some()
    }

    /// The command's error, when one was met.
    pub(crate) fn check(&self) -> Result<(), StorageError> {
        let met = self.met.borrow();
        let Some((code, message)) = met.as_ref().and_then(Fallback::as_mongo) else {
            return Ok(());
        };
        let prefix = if self.cached.get() {
            ""
        } else {
            crate::near::MULTIPLANNER
        };
        Err(StorageError::Planner {
            code,
            errmsg: format!("{prefix}{message}"),
        })
    }
}

/// What the plan cache holds for a query, as the planner asks it.
pub(crate) struct Lookup {
    pub key: super::cache_key::CacheKey,
    /// The active entry's plan (its `signature`) and the works it took.
    pub active: Option<(String, i64)>,
    /// The query is a branch of a rooted `$or`, planned by the subplanner.
    pub branch: bool,
    /// The active entry's plan was already tried for this read: take it as
    /// it is.
    pub trusted: bool,
}

/// How a trial's winner is written to the cache
/// (`ConditionalClassicPlanCacheWriter::Mode`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum CacheMode {
    Always,
    /// Not when the best plans tie or the winner returned nothing
    /// (a branch of a rooted `$or`).
    Sometimes,
}

/// A finished trial, for the plan cache.
pub(crate) struct Decision<'p> {
    /// The plans, best first, with their scores and what they counted.
    pub ranked: Vec<(&'p Node, f64, &'p Stats)>,
    /// The winner's `works`; for a query SBE runs, the keys and documents
    /// it read.
    pub works: i64,
}

/// The plan cache as the planner sees it.
pub(crate) trait CacheHook {
    /// The cache's entry for the query `q` plans. `None`: a query mongod
    /// does not cache.
    fn lookup(&self, q: &Query) -> Option<Lookup>;
    /// A cached plan did worse than its works allowed: the entry goes
    /// inactive (`PlanCache::deactivate`).
    fn deactivate(&self, key: &super::cache_key::CacheKey);
    /// A trial's winner for the query (`PlanCache::set`).
    fn store(&self, l: &Lookup, q: &Query, d: &Decision, mode: CacheMode);
    /// The plan the read runs for the query, cached or tried.
    fn chose(&self, l: &Lookup, signature: String);
}

/// The query solution as mongod hashes it (`QuerySolution::hash`), which
/// `explain`'s `isCached` compares with the cached one: every stage of the
/// plan under whatever the command puts on top -- fetch, sort, skip, limit
/// and projection included -- and the index and direction each scan reads,
/// but no value (measured 8.2.11: the plan cached for `{a: {$lt: 5}}` is
/// `isCached` for `{a: {$lt: 6}}`, and not for it with a skip and limit).
pub(crate) fn solution(node: &Node) -> String {
    let mut node = node;
    while let Node::Count(input) | Node::Update(input) | Node::Delete { input, .. } = node {
        node = input;
    }
    fn walk(node: &Node, out: &mut String) {
        let doc = node.to_doc(None);
        out.push_str(doc.get_str("stage").unwrap_or("?"));
        if let Node::Sort {
            on_keys,
            keeps_metadata,
            ..
        } = node
        {
            out.push_str(if *on_keys || *keeps_metadata {
                ":default"
            } else {
                ":simple"
            });
        }
        if let Ok(name) = doc.get_str("indexName") {
            out.push(':');
            out.push_str(name);
            out.push(':');
            out.push_str(doc.get_str("direction").unwrap_or(""));
        }
        let inputs: Vec<&Node> = match node {
            Node::Fetch { input, .. }
            | Node::Sort { input, .. }
            | Node::TextMatch { input, .. }
            | Node::Skip(_, input)
            | Node::Limit(_, input)
            | Node::Projection { input, .. }
            | Node::ReturnKey(input)
            | Node::SortKeyGenerator(input)
            | Node::Subplan(input) => vec![input],
            Node::Or(inputs)
            | Node::TextOr(inputs)
            | Node::AndSorted(inputs)
            | Node::SortMerge { inputs, .. } => inputs.iter().collect(),
            _ => vec![],
        };
        if !inputs.is_empty() {
            out.push('(');
            for (i, n) in inputs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                walk(n, out);
            }
            out.push(')');
        }
    }
    let mut out = String::new();
    walk(node, &mut out);
    out
}

/// The plan's structure: how it reaches the documents -- the scans, the
/// indexes they read and in which direction, and per key field the kind of
/// bounds (`P`oint, `A`ll, a range closed below `L`, above `H`, or both
/// `C`) -- without the values, and without the stages a query's other
/// parts put over it (fetch, sort, projection, skip, limit). Two queries of
/// one shape planned alike have one signature: it stands for mongod's
/// cached index tags, from which mongod rebuilds the rest of the plan.
pub(crate) fn signature(node: &Node) -> String {
    fn kind(i: &Interval) -> char {
        if i.is_point() {
            'P'
        } else if i.is_all() {
            'A'
        } else {
            let low = !matches!(i.lo, Bson::MinKey)
                && !matches!(&i.lo, Bson::Double(d) if d.is_infinite());
            let high = !matches!(i.hi, Bson::MaxKey)
                && !matches!(&i.hi, Bson::Double(d) if d.is_infinite());
            match (low, high) {
                (true, true) => 'C',
                (true, false) => 'L',
                (false, true) => 'H',
                (false, false) => 'O',
            }
        }
    }
    fn scan(ix: &IxScan, out: &mut String) {
        out.push_str(&ix.index.name);
        out.push(if ix.backward { '<' } else { '>' });
        for field in &ix.bounds {
            let kinds: BTreeSet<char> = field.iter().map(kind).collect();
            out.extend(kinds);
            out.push(';');
        }
    }
    fn walk(node: &Node, out: &mut String) {
        let inputs: Vec<&Node> = match node {
            // What the rest of the query puts over the access.
            Node::Fetch { input, .. }
            | Node::Sort { input, .. }
            | Node::TextMatch { input, .. }
            | Node::Skip(_, input)
            | Node::Limit(_, input)
            | Node::Projection { input, .. }
            | Node::ReturnKey(input)
            | Node::SortKeyGenerator(input)
            | Node::Count(input)
            | Node::Update(input)
            | Node::Delete { input, .. } => return walk(input, out),
            Node::CollScan {
                backward, range, ..
            } => {
                out.push_str(match (range.is_some(), *backward) {
                    (false, true) => "COLLSCAN<",
                    (false, false) => "COLLSCAN>",
                    (true, true) => "CLUSTERED_IXSCAN<",
                    (true, false) => "CLUSTERED_IXSCAN>",
                });
                vec![]
            }
            Node::IxScan(ix) => {
                out.push_str("IXSCAN:");
                scan(ix, out);
                vec![]
            }
            Node::DistinctScan(ix, width, fetching) => {
                out.push_str(&format!("DISTINCT_SCAN{width}{fetching}:"));
                scan(ix, out);
                vec![]
            }
            Node::CountScan(ix) => {
                out.push_str("COUNT_SCAN:");
                scan(ix, out);
                vec![]
            }
            Node::Or(inputs) => {
                out.push_str("OR");
                inputs.iter().collect()
            }
            Node::AndSorted(inputs) => {
                out.push_str("AND_SORTED");
                inputs.iter().collect()
            }
            Node::SortMerge { inputs, .. } => {
                out.push_str("SORT_MERGE");
                inputs.iter().collect()
            }
            Node::Subplan(input) => {
                out.push_str("SUBPLAN");
                vec![input]
            }
            other => {
                out.push_str(other.to_doc(None).get_str("stage").unwrap_or("?"));
                vec![]
            }
        };
        if !inputs.is_empty() {
            out.push('(');
            for (i, n) in inputs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                walk(n, out);
            }
            out.push(')');
        }
    }
    let mut out = String::new();
    walk(node, &mut out);
    out
}

/// One plan mongod tried: its tree, its score, and what its stages counted
/// during the trial.
pub(crate) struct Ranked {
    pub plan: Node,
    pub score: f64,
    pub stats: Stats,
}

/// A collection's documents, for candidate plans to be run over.
pub(crate) trait Whole {
    /// The documents `plans` read in their first `works` works each: every
    /// document of a small collection, or of a large one those reached
    /// (`Docs::reach`). `None`: the collection is not to hand.
    fn docs(&self, plans: &[&Node], works: i64) -> Option<Docs<'_>>;
}

/// The documents a trial runs over.
pub(crate) struct Docs<'a> {
    pub docs: Cow<'a, [Document]>,
    /// Per document, whether the query matches it (`Env::known`).
    pub known: Option<Cow<'a, [bool]>>,
    /// The documents with every field (`Env::whole`).
    pub whole: Option<&'a dyn super::exec::Unheld>,
    pub collation: Option<&'a Collation>,
    /// The works these documents serve: within that many, each plan reads
    /// only documents held here, so it does what it would over the whole
    /// collection. `None`: any number (they are the whole collection, or
    /// every scan came to its end).
    pub reach: Option<i64>,
    /// How many documents the collection holds; `None` when not counted,
    /// which serves a trial shorter than `internalQueryPlanEvaluationWorks`.
    pub total: Option<usize>,
    /// The collection is clustered (`Env::clustered`).
    pub clustered: bool,
    /// The command's variables (`Env::vars`).
    pub vars: Option<&'a secantus_core::vars::Vars>,
}

impl Docs<'_> {
    pub(crate) fn env(&self) -> Env<'_> {
        Env {
            ends: (None, None),
            rids: None,
            whole: self.whole,
            docs: &self.docs,
            collation: self.collation,
            skip: 0,
            limit: 0,
            multi: true,
            upsert: false,
            returns: false,
            upsert_returns: false,
            known: self.known.as_deref(),
            query: None,
            clustered: self.clustered,
            vars: self.vars,
            failed: None,
        }
    }
}

/// The works a trial over a large collection first reads for: a trial that
/// ends at 101 documents seldom takes more.
const FIRST_REACH: i64 = 512;

/// `go` run over the documents `plans` read, as many as it turns out to
/// need. `go` answers with the works it took; when that reached what the
/// documents serve, it is run again over eight times as many, so its answer
/// is the one the whole collection gives. `None`: the collection is not to
/// hand, or `go` could not run.
fn over_reach<T>(
    whole: &dyn Whole,
    plans: &[&Node],
    mut go: impl FnMut(&Docs) -> Option<(T, i64)>,
) -> Option<T> {
    let mut works = FIRST_REACH;
    loop {
        let docs = whole.docs(plans, works)?;
        let (out, used) = go(&docs)?;
        let short = docs.reach.is_some_and(|r| used >= r);
        // A trial as long as `internalQueryPlanEvaluationWorks` may have
        // been cut short by an uncounted collection's budget.
        let uncounted = docs.total.is_none() && used >= super::trial::max_works(0);
        if !(short || uncounted) {
            return Some(out);
        }
        works = works.saturating_mul(8).max(used.saturating_add(1));
    }
}

/// The scan a query reads through, before sort, paging and projection.
#[derive(Clone)]
struct Access {
    scan: Node,
    fetch_filter: Filter,
    /// The scan reads index keys, so documents need a FETCH.
    indexed: bool,
    /// The one index read, when there is exactly one.
    index: Option<Arc<IndexInfo>>,
    /// The scan already returns documents in the sort order.
    sorted: bool,
    subplan: bool,
}

#[derive(Clone)]
struct Leaf {
    path: String,
    pred: Document,
    /// Which clause of the query this came from.
    clause: usize,
    /// Derived from inside an `$elemMatch`: bounds only, the clause stays.
    derived: bool,
    /// The path of the innermost `$elemMatch` it was derived from.
    elem_match: Option<String>,
}

/// Whether `leaf` may bound a field with these multikey paths beside the
/// predicates already assigned (mongod's `canAssignPredToIndex`): two
/// predicates through one array may be met by different elements of it, and
/// an index key holds one element's values, so only predicates of the same
/// `$elemMatch` on that array are compounded. `used` maps a multikey path
/// prefix to the `$elemMatch` that joined the predicate holding it.
fn may_compound(
    leaf: &Leaf,
    multikey_paths: &[String],
    used: &mut BTreeMap<String, Option<(usize, String)>>,
) -> bool {
    let joined = leaf.elem_match.clone().map(|root| (leaf.clause, root));
    let mut paths: Vec<&String> = multikey_paths.iter().collect();
    paths.sort_by_key(|p| p.split('.').count());
    for prefix in paths {
        let outside = joined
            .as_ref()
            .is_some_and(|(_, root)| prefix.split('.').count() <= root.split('.').count());
        match used.get(prefix) {
            None if outside => {
                used.insert(prefix.clone(), joined.clone());
            }
            None => {
                used.insert(prefix.clone(), None);
                break;
            }
            Some(seen) if seen.is_none() || *seen != joined => return false,
            Some(_) => {}
        }
    }
    true
}

/// The conjuncts of a canonical match expression.
pub(crate) fn clauses(canonical: &Document) -> Vec<Document> {
    if canonical.is_empty() {
        return vec![];
    }
    if canonical.len() == 1 {
        if let Ok(parts) = canonical.get_array("$and") {
            return parts
                .iter()
                .filter_map(Bson::as_document)
                .cloned()
                .collect();
        }
    }
    vec![canonical.clone()]
}

/// One clause, or an `$and` of several, as mongod prints a filter.
///
/// A twin `$expr` derived (`$_internalExprEq` ...) is never printed: the
/// `$expr` beside it rechecks it. But mongod drops it from the `$and` after
/// building it, so a filter left with ONE clause that way is still printed
/// as an `$and` (measured 8.2.11, 2026-10-16). A twin the bounds decided
/// never reaches here, and leaves no `$and` behind.
pub(crate) fn assemble(parts: Vec<Document>) -> Option<Document> {
    let before = parts.len();
    let parts: Vec<Document> = parts.into_iter().filter(|c| !is_expr_twin(c)).collect();
    match parts.len() {
        0 => None,
        1 if parts.len() == before => parts.into_iter().next(),
        _ => Some(doc! { "$and": parts.into_iter().map(Bson::Document).collect::<Vec<_>>() }),
    }
}

/// A predicate `$expr` derived for the planner: `{path: {$_internalExprEq:
/// v}}` and its range siblings, or an `$or` of them.
pub(crate) fn is_expr_twin(clause: &Document) -> bool {
    let Some((key, value)) = clause.iter().next().filter(|_| clause.len() == 1) else {
        return false;
    };
    match (key.as_str(), value) {
        ("$or", Bson::Array(branches)) => branches.iter().all(|b| match b {
            Bson::Document(d) => match d.get("$and") {
                Some(Bson::Array(parts)) => parts
                    .iter()
                    .all(|p| p.as_document().is_some_and(is_expr_twin)),
                _ => is_expr_twin(d),
            },
            _ => false,
        }),
        (path, Bson::Document(pred)) if !path.starts_with('$') => {
            pred.len() == 1 && pred.keys().all(|k| k.starts_with("$_internalExpr"))
        }
        _ => false,
    }
}

/// Whether an `$elemMatch` argument is the object form: a query on the
/// array's elements' fields (its keys are paths, or `$and` of such).
fn is_object_form(inner: &Document) -> bool {
    inner.keys().all(|k| !k.starts_with('$') || k == "$and")
}

/// The leaves under an object-form `$elemMatch` on `path`. Its several
/// predicates parse to an `$and` of their own, whose children are each
/// tagged for the indexes of the paths below the array, as are the
/// children of an `$elemMatch` nested in it (`QueryPlannerIXSelect`
/// prefixes the path through `ELEM_MATCH_OBJECT`; measured 8.2.11,
/// 2026-11-28: `{d: {$elemMatch: {e: {$lt: 2}, f: null}}}` over `d.e_1`
/// reads the index).
fn derive_under(path: &str, inner: &Document, clause: usize, out: &mut Vec<Leaf>) {
    for (sub, value) in inner {
        if sub == "$and" {
            for child in value.as_array().into_iter().flatten() {
                if let Some(child) = child.as_document() {
                    derive_under(path, child, clause, out);
                }
            }
            continue;
        }
        let Some(p) = value.as_document() else {
            continue;
        };
        let below = format!("{path}.{sub}");
        if let Ok(nested) = p.get_document("$elemMatch") {
            if is_object_form(nested) {
                derive_under(&below, nested, clause, out);
                continue;
            }
        }
        out.push(Leaf {
            path: below,
            pred: p.clone(),
            clause,
            derived: true,
            elem_match: Some(path.to_string()),
        });
    }
}

fn leaves_of(parts: &[Document]) -> Vec<Leaf> {
    let mut out = Vec::new();
    for (i, clause) in parts.iter().enumerate() {
        let Some((path, value)) = clause.iter().next() else {
            continue;
        };
        if path.starts_with('$') {
            continue;
        }
        let Some(pred) = value.as_document() else {
            continue;
        };
        // An object-form `$elemMatch` bounds the paths under the array.
        if let Ok(inner) = pred.get_document("$elemMatch") {
            if is_object_form(inner) {
                derive_under(path, inner, i, &mut out);
                continue;
            }
        }
        out.push(Leaf {
            path: path.clone(),
            pred: pred.clone(),
            clause: i,
            derived: false,
            elem_match: None,
        });
    }
    out
}

/// Whether `pred`, a predicate of its own, is a negation. mongod bounds no
/// field of a geo index by one, nor tests an entry (measured 8.2.11).
fn is_negation(pred: &Document) -> bool {
    pred.keys().next().is_some_and(|k| k == "$not")
}

/// Whether an entry of a `2d` index decides `pred` on a field other than the
/// geo one.
fn decided_on_flat_entry(pred: &Document) -> bool {
    if is_negation(pred) {
        return false;
    }
    let ctx = Ctx {
        multikey: false,
        sparse: false,
        collated: false,
        plain_strings: true,
        keys_only: false,
    };
    leaf_bounds(pred, ctx)
        .is_some_and(|(_, tight)| matches!(tight, Tight::Exact | Tight::IndexFilter))
}

/// The clauses of `filter` the entries of a `2d` index decide, as a field
/// and what is asked of it: what mongod puts on the scans of its rings, and
/// not on the documents they fetch.
pub(crate) fn decided_on_flat_entries(
    fields: &[String],
    geo_at: usize,
    filter: &Document,
) -> Vec<(String, Document)> {
    leaves_of(&clauses(&super::parsed::normalized(filter)))
        .into_iter()
        .filter(|l| !l.derived)
        .filter(|l| {
            fields
                .iter()
                .enumerate()
                .any(|(at, f)| at != geo_at && *f == l.path)
        })
        .filter(|l| decided_on_flat_entry(&l.pred))
        .map(|l| (l.path, l.pred))
        .collect()
}

fn collation_differs(index: &IndexInfo, query: Option<&Collation>) -> bool {
    match (&index.collation, query) {
        (None, None) => false,
        (Some(a), Some(b)) => !a.same(b),
        _ => true,
    }
}

/// What one index does for a conjunction.
struct IndexUse {
    index: Arc<IndexInfo>,
    bounds: Vec<Vec<Interval>>,
    /// Clauses the bounds decide outright.
    covered: BTreeSet<usize>,
    /// Clauses rechecked against the key.
    on_key: BTreeSet<usize>,
    /// Clauses whose predicate set bounds: mongod's index tags.
    tagged: BTreeSet<usize>,
    /// The leading field is bounded by a predicate.
    leads: bool,
    bounded_fields: usize,
}

fn use_index(index: &Arc<IndexInfo>, leaves: &[Leaf], parts: &[Document], q: &Query) -> IndexUse {
    // A hinted partial index whose filter the query does not imply answers
    // none of it: it is read end to end, and each document is checked
    // (measured 8.2.11, 2026-12-31).
    let unmet = index.partial.as_ref().is_some_and(|p| !(q.implies)(p));
    let leaves = if unmet { &[][..] } else { leaves };
    // A collated index orders a string bound by its collation's keys, a
    // plain one by code point (RM-1087).
    let _active = super::bounds::index_collation(index.collation.as_ref());
    let collated = collation_differs(index, q.collation);
    let mut bounds = Vec::new();
    let mut covered = BTreeSet::new();
    let mut on_key = BTreeSet::new();
    let mut tagged = BTreeSet::new();
    let mut leads = false;
    let mut bounded_fields = 0;
    let wildcard_path = index.wildcard.as_ref().and_then(|w| w.path.clone());
    // The arrays the fields already bounded read through.
    let mut through: BTreeMap<String, Option<(usize, String)>> = BTreeMap::new();
    for (pos, (field, _)) in index.fields().into_iter().enumerate() {
        // A wildcard index's `$_path` is one string, the queried path (or
        // every path, for the entry of a compound index no path is named
        // for).
        if field == "$_path" && index.wildcard.is_some() {
            let Some(path) = &wildcard_path else {
                bounds.push(vec![Interval::all()]);
                continue;
            };
            let mut list = vec![Interval::point(Bson::String(path.clone()))];
            // Present anywhere: the path, and every path below it.
            if leaves
                .iter()
                .any(|l| l.path == *path && l.pred.get("$exists").is_some_and(truthy))
            {
                list.push(Interval::new(
                    Bson::String(format!("{path}.")),
                    true,
                    Bson::String(format!("{path}/")),
                    false,
                ));
            }
            bounds.push(list);
            continue;
        }
        // The keys of the entry that names no path hold the value under
        // `$_path` before these fields, which no bound reaches past.
        if index
            .wildcard
            .as_ref()
            .and_then(|w| w.value_at)
            .is_some_and(|(at, _)| pos >= at)
        {
            bounds.push(vec![Interval::all()]);
            continue;
        }
        // A geo field is bounded by the covering of a geo predicate alone.
        if index.geo.as_ref().is_some_and(|g| g.geo_field() == field) {
            let found = geo_leaves(index, leaves).find_map(|l| {
                let (op, arg) = l.pred.iter().next()?;
                let op = if op == "$within" {
                    "$geoWithin"
                } else {
                    op.as_str()
                };
                let list = geo_intervals(index.geo.as_ref()?.predicate_bounds(op, arg)?)?;
                Some((list, l.clause))
            });
            if let Some((list, clause)) = found {
                tagged.insert(clause);
                bounded_fields += 1;
                if pos == 0 {
                    leads = true;
                }
                bounds.push(list);
            } else {
                bounds.push(vec![Interval::all()]);
            }
            continue;
        }
        // A `2d` index holds an array of values as one: mongod reads its
        // other fields end to end and filters the entries instead.
        if index.geo.as_ref().is_some_and(|g| !g.is_sphere()) {
            for leaf in leaves.iter().filter(|l| l.path == field && !l.derived) {
                if decided_on_flat_entry(&leaf.pred) {
                    // An entry of a multikey index filters nothing, as
                    // below.
                    if !index.is_multikey() {
                        on_key.insert(leaf.clause);
                    }
                    tagged.insert(leaf.clause);
                }
            }
            bounds.push(vec![Interval::all()]);
            continue;
        }
        let multikey = !index.multikey_paths[pos].is_empty();
        // The field a wildcard entry keys by the queried path; the others
        // of a compound index are plain.
        let on_path = wildcard_path.as_deref() == Some(field);
        let ctx = Ctx {
            multikey,
            // A wildcard index is sparse, in every field of its entries.
            sparse: index.sparse || index.wildcard.is_some(),
            collated,
            plain_strings: index.collation.is_none(),
            keys_only: (q.keys_only || q.no_fields)
                && super::bounds::keys_decide_null(field, multikey),
        };
        let mut list: Option<Vec<Interval>> = None;
        for leaf in leaves.iter().filter(|l| l.path == field) {
            if on_path && !wildcard_fits(&leaf.pred) {
                continue;
            }
            if index.geo.is_some() && is_negation(&leaf.pred) {
                continue;
            }
            // A multikey field takes the bounds of ONE predicate: two
            // predicates may be satisfied by different array elements.
            if multikey && !leaf.derived && list.is_some() {
                continue;
            }
            // Nor do two fields under one array.
            if multikey
                && list.is_none()
                && !may_compound(leaf, &index.multikey_paths[pos], &mut through)
            {
                continue;
            }
            let found = if index.is_hashed(pos) {
                super::bounds::hashed_leaf_bounds(&leaf.pred, ctx, index.collation.as_ref())
            } else {
                leaf_bounds(&leaf.pred, ctx)
            };
            let Some((part, tight)) = found else {
                continue;
            };
            list = Some(match list {
                Some(have) => intersect(&have, &part),
                None => part,
            });
            if leaf.derived {
                continue;
            }
            tagged.insert(leaf.clause);
            match tight {
                // A compound sparse index keys a document that holds any of
                // its fields, with null for the missing ones, so a key does
                // not say this field exists (mongod 8.2.11 rechecks it;
                // the count over `{a: 1, b: 1}` took in `{b: 1}`, RM-909).
                // A wildcard entry of one field is not compound: it keys a
                // path only where the path exists (`$_path` is no field).
                Tight::Exact
                    if index.key.len() > if wildcard_path.is_some() { 2 } else { 1 }
                        && leaf.pred.contains_key("$exists") => {}
                Tight::Exact => {
                    covered.insert(leaf.clause);
                }
                // The whole index's multikeyness decides, not this field's:
                // a key of a multikey index may be one of several a document
                // has, so mongod filters none of them on the scan
                // (`!index.multikey`; measured 8.2.11, RM-909).
                Tight::IndexFilter if !index.is_multikey() => {
                    on_key.insert(leaf.clause);
                }
                Tight::IndexFilter | Tight::FetchFilter => {}
            }
        }
        if list.is_some() {
            bounded_fields += 1;
            // A wildcard entry is led by `$_path`: its path's field leads.
            if pos == 0
                || (pos == 1
                    && wildcard_path.is_some()
                    && index.key.keys().next().is_some_and(|f| f == "$_path"))
            {
                leads = true;
            }
        }
        bounds.push(list.unwrap_or_else(|| vec![Interval::all()]));
    }
    // An index whose leading field has no predicate is read end to end.
    if !leads {
        return IndexUse {
            index: index.clone(),
            bounds: vec![vec![Interval::all()]; index.key.len()],
            covered: BTreeSet::new(),
            on_key: BTreeSet::new(),
            tagged: BTreeSet::new(),
            leads,
            bounded_fields: 0,
        };
    }
    // A clause the partial filter states is true of every indexed document.
    if let Some(partial) = &index.partial {
        let stated = clauses(&secantus_core::canonical_match(&Bson::Document(
            partial.clone(),
        )));
        for (i, clause) in parts.iter().enumerate() {
            if stated.contains(clause) {
                covered.insert(i);
            }
        }
    }
    IndexUse {
        index: index.clone(),
        bounds,
        covered,
        on_key,
        tagged,
        leads,
        bounded_fields,
    }
}

/// The index a plan reads and the clauses of `q.canonical` it assigned to
/// that index -- mongod's index tags, from which it builds the cache
/// entry's `PlanCacheIndexTree`. `None` unless the plan reads one index
/// (a scan, or the scans of a merge over points of it).
pub(crate) fn index_tags(q: &Query, winner: &Node) -> Option<(Arc<IndexInfo>, BTreeSet<usize>)> {
    let index = match access_of_plan(winner)? {
        Node::IxScan(ix) => ix.index.clone(),
        Node::SortMerge { inputs, .. } => {
            let mut indexes = inputs.iter().map(|n| match n {
                Node::IxScan(ix) => Some(ix.index.clone()),
                _ => None,
            });
            let first = indexes.next()??;
            if !indexes.all(|i| i.is_some_and(|i| i.name == first.name)) {
                return None;
            }
            first
        }
        _ => return None,
    };
    let parts = clauses(q.canonical);
    let leaves = leaves_of(&parts);
    // An object-form `$elemMatch` is tagged when the index reads one of
    // its paths: `entry_size` puts the tag on the inner predicate and the
    // `ELEM_MATCH_OBJECT` (measured 8.2.11: 3230 for `{a: {$lt: 5}, d:
    // {$elemMatch: {e: 3}}}` read from `a_1`, 3656 read from `d.e_1`).
    let mut tagged = use_index(&index, &leaves, &parts, q).tagged;
    for l in &leaves {
        if l.derived && index.key.contains_key(&l.path) {
            tagged.insert(l.clause);
        }
    }
    // A scan that the branches of an `$or` share, or a merge over them:
    // the tags are under the `$or` ([`or_tags`]).
    let bounded = match access_of_plan(winner)? {
        Node::IxScan(ix) => !ix.whole && !ix.no_bounds,
        _ => true,
    };
    if tagged.is_empty() && bounded && parts.iter().any(|p| p.contains_key("$or")) {
        return None;
    }
    Some((index.clone(), tagged))
}

/// For a plan that reads an `OR` of index scans beside other clauses
/// (`{$or: [{a: 3}, {b: 5}], c: {$lt: 3}}` over `a_1` and `b_1`): which
/// clause of `q.canonical` is the `$or`, and the index each of its branches
/// was assigned -- mongod's index tags under the `OR`. `None` unless the
/// query is a conjunction, the plan shows which `$or` it reads, every branch is one predicate
/// (or a conjunction of them), one of them
/// on the leading field of exactly one scanned index. Another clause whose
/// path a branch's index holds is pushed into that branch (mongod's
/// `OrPushdownTag`, [`OrTags::pushdowns`]). `None` when several
/// predicates of one such clause are on the index.
pub(crate) fn or_tags(q: &Query, winner: &Node) -> Option<OrTags> {
    let mut node = winner;
    let mut above: Vec<Document> = Vec::new();
    let inputs = loop {
        match node {
            Node::Fetch { filter, input } => {
                above.extend(filter.as_deref().into_iter().flat_map(clauses));
                node = input;
            }
            Node::Sort { input, .. }
            | Node::Skip(_, input)
            | Node::Limit(_, input)
            | Node::Projection { input, .. } => node = input,
            Node::Or(inputs) | Node::SortMerge { inputs, .. } => break inputs.as_slice(),
            // The branches share one scan.
            Node::IxScan(_) => break std::slice::from_ref(node),
            _ => return None,
        }
    };
    let mut scanned: Vec<&IxScan> = Vec::new();
    for input in inputs {
        let scan = match input {
            Node::Fetch { input, .. } => input.as_ref(),
            other => other,
        };
        let Node::IxScan(ix) = scan else { return None };
        scanned.push(ix);
    }
    let parts = clauses(q.canonical);
    if parts.len() < 2 {
        return None;
    }
    let ors: Vec<usize> = (0..parts.len())
        .filter(|i| parts[*i].contains_key("$or"))
        .collect();
    // Of several, the plan reads the one it does not recheck above the scans.
    let at = match ors.as_slice() {
        [one] => *one,
        _ => {
            let mut read = ors.into_iter().filter(|i| {
                let mut c = parts[*i].clone();
                sort_by_tags(&mut c);
                !above.contains(&c)
            });
            let one = read.next()?;
            if read.next().is_some() {
                return None;
            }
            one
        }
    };
    let or = &parts[at];
    let mut tags = Vec::new();
    let branches = or.get_array("$or").ok()?;
    for branch in branches {
        // A branch of several predicates is an `AND`: the scanned index
        // is assigned those that set its bounds, as `index_tags` has it.
        let preds = clauses(branch.as_document()?);
        let paths: Vec<&str> = preds
            .iter()
            .map(|p| p.keys().next().map(String::as_str).filter(|_| p.len() == 1))
            .collect::<Option<_>>()?;
        // A path beneath an object-form `$elemMatch` counts too (RM-910).
        let mut named = BTreeSet::new();
        for p in &preds {
            for (k, v) in p {
                elem_match_paths(k, v, &mut named);
            }
        }
        let mut by: Vec<&IxScan> = scanned
            .iter()
            .copied()
            .filter(|ix| {
                paths.contains(&ix.index.fields()[0].0) || named.contains(ix.index.fields()[0].0)
            })
            .collect();
        // Indexes of several scans could have answered it: its own scan is
        // the one with its bounds, when each branch has a scan of its own
        // (scans of one index over several branches are merged).
        if by.iter().any(|ix| ix.index.name != by[0].index.name) {
            if scanned.len() != branches.len() {
                return None;
            }
            let mut all = preds.clone();
            all.extend(
                parts
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != at)
                    .map(|(_, p)| p.clone()),
            );
            let leaves = leaves_of(&all);
            by.retain(|ix| use_index(&ix.index, &leaves, &all, q).bounds == ix.bounds);
        }
        let one = &by.first()?.index;
        if by.iter().any(|ix| ix.index.name != one.name) {
            return None;
        }
        let leaves = leaves_of(&preds);
        let mut tagged = use_index(one, &leaves, &preds, q).tagged;
        // An object-form `$elemMatch` is tagged when the index reads one of
        // its paths, as at the root (RM-910).
        for l in &leaves {
            if l.derived && one.key.contains_key(&l.path) {
                tagged.insert(l.clause);
            }
        }
        if tagged.is_empty() {
            return None;
        }
        tags.push((one.clone(), tagged));
    }
    // A clause outside the `$or` on a path a branch's index holds after
    // its leading field is pushed into that branch; any other overlap is a
    // tag this does not model.
    let mut pushdowns = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        if i == at || p.contains_key("$or") {
            continue;
        }
        let mut dests = Vec::new();
        for (ix, _) in &tags {
            // The paths under an object-form `$elemMatch` count: its inner
            // predicate is the one pushed in (measured 8.2.11: 10728 for
            // `{$or: [{a: 3}, {b: 5}], d: {$elemMatch: {e: {$lt: 3}}}}`
            // read from `b_1_d.e_1` and `a_1` on macOS arm64). Several of
            // them in one index are not measured.
            let fields = ix.fields();
            let pushed = leaves_of(std::slice::from_ref(p))
                .iter()
                .filter(|l| fields.iter().any(|(f, _)| *f == l.path))
                .count();
            if pushed == 0 {
                continue;
            }
            // On a branch's leading field too: mongod still pushes the
            // clause in, its bounds combined with the branch's own
            // (measured 8.2.11: 7061 for `{$or: [{a: 3}, {c: 5}], c: {$lt:
            // 3}}` over `a_1`, `a_1_c_1` and `c_1` on macOS arm64).
            if pushed > 1 {
                return None;
            }
            dests.push(ix.clone());
        }
        if !dests.is_empty() {
            pushdowns.push((i, dests));
        }
    }
    Some(OrTags {
        at,
        branches: tags,
        pushdowns,
    })
}

/// What [`or_tags`] reads off an `OR` plan.
pub(crate) struct OrTags {
    /// The clause of `q.canonical` that is the `$or`.
    pub at: usize,
    /// The index each branch reads and which of the branch's predicates it
    /// was assigned, in branch order.
    pub branches: Vec<(Arc<IndexInfo>, BTreeSet<usize>)>,
    /// Per clause pushed into the branches: the index of each branch it is
    /// pushed into.
    pub pushdowns: Vec<(usize, Vec<Arc<IndexInfo>>)>,
}

/// The access under what the rest of the query puts over it.
/// The DISTINCT_SCAN a plan reads, under its projections and fetches.
pub(crate) fn distinct_scan_of(node: &Node) -> Option<&Node> {
    match node {
        Node::Fetch { input, .. } | Node::Projection { input, .. } => distinct_scan_of(input),
        Node::DistinctScan(..) => Some(node),
        _ => None,
    }
}

fn access_of_plan(node: &Node) -> Option<&Node> {
    match node {
        Node::Fetch { input, .. }
        | Node::Sort { input, .. }
        | Node::TextMatch { input, .. }
        | Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::Projection { input, .. } => access_of_plan(input),
        Node::IxScan(_) | Node::SortMerge { .. } => Some(node),
        _ => None,
    }
}

/// Whether an interval can hold a string, a document or an array, which a
/// collator keys: it reaches into `["", BinData)` (`buildStringBoundsOil`,
/// r8.2.11).
fn can_hold_collatable(i: &Interval) -> bool {
    let bin = Bson::Binary(bson::Binary {
        subtype: bson::spec::BinarySubtype::Generic,
        bytes: Vec::new(),
    });
    let empty = Bson::String(String::new());
    super::bounds::cmp(&i.lo, &bin).is_lt()
        && match super::bounds::cmp(&i.hi, &empty) {
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => i.hi_incl,
            std::cmp::Ordering::Greater => true,
        }
}

/// Whether a scan of `index` under `bounds` returns the sort order, and in
/// which direction (`true` is backward). Where the index's collation is not
/// the query's, a field whose bounds can hold a string, a document or an
/// array provides no sort (`getFieldsWithStringBounds`, `computeSortsForScan`,
/// r8.2.11), and the fields with numbers alone keep theirs (RM-10073).
fn serves_sort(
    index: &IndexInfo,
    bounds: &[Vec<Interval>],
    sort: &Document,
    collation: Option<&Collation>,
) -> Option<bool> {
    if index.is_text() {
        return None;
    }
    let fields = index.fields();
    let pinned = |pos: usize| matches!(bounds[pos].as_slice(), [one] if one.is_point());
    let mismatched = collation_differs(index, collation);
    let collatable = |pos: usize| mismatched && bounds[pos].iter().any(can_hold_collatable);
    let mut pos = 0;
    let mut backward: Option<bool> = None;
    for (name, dir) in sort {
        let dir = crate::util::as_i64(dir)?;
        // A field that holds arrays sorts by its least or greatest element,
        // and a scan meets a document at the first key inside its bounds:
        // the two agree only when the bounds leave no key out.
        if let Some(at) = index.position(name) {
            let whole = matches!(bounds[at].as_slice(), [one] if one.is_all());
            if !index.multikey_paths[at].is_empty() && !whole {
                return None;
            }
        }
        // A field the collator keys is no sort, pinned or not.
        if index.position(name).is_some_and(collatable) {
            return None;
        }
        // Sorting on a field every result shares is no sort at all.
        if index.position(name).is_some_and(pinned) {
            continue;
        }
        while pos < fields.len() && fields[pos].0 != name && pinned(pos) {
            pos += 1;
        }
        if pos < fields.len() && fields[pos].0 == name {
            // The keys of a hashed field are hashes: they order nothing.
            if index.is_hashed(pos) {
                return None;
            }
            let this = (fields[pos].1 < 0) != (dir < 0);
            if backward.is_some_and(|b| b != this) {
                return None;
            }
            backward = Some(this);
            pos += 1;
        } else {
            return None;
        }
    }
    Some(backward.unwrap_or(false))
}

fn sort_of<'a>(q: &'a Query) -> Option<&'a Document> {
    q.sort.filter(|s| !s.is_empty())
}

/// Whether an index may be read at all for this query.
fn eligible(index: &IndexInfo, q: &Query) -> bool {
    (index.plain
        || index.has_hashed()
        || index.geo.is_some()
        || index.wildcard.as_ref().is_some_and(|w| w.expanded))
        && index.partial.as_ref().is_none_or(|p| (q.implies)(p))
}

/// The `$geoWithin` / `$geoIntersects` leaves on a geo index's geo field.
fn geo_leaves<'l>(index: &IndexInfo, leaves: &'l [Leaf]) -> impl Iterator<Item = &'l Leaf> {
    let field = index.geo.as_ref().map(|g| g.geo_field().to_string());
    leaves.iter().filter(move |l| {
        !l.derived
            && field.as_deref() == Some(l.path.as_str())
            && l.pred
                .keys()
                .next()
                .is_some_and(|k| matches!(k.as_str(), "$geoWithin" | "$within" | "$geoIntersects"))
    })
}

/// The intervals of a geo field's bounds, as mongod prints them: cells as
/// integers, a `2d` index's geohashes as `BinData(128, ...)`.
fn geo_intervals(bounds: secantus_core::geoindex::FieldBounds) -> Option<Vec<Interval>> {
    use secantus_core::geoindex::FieldBounds;
    match bounds {
        FieldBounds::Cells(list) => Some(
            list.into_iter()
                .map(|(lo, hi)| Interval::new(Bson::Int64(lo), true, Bson::Int64(hi), true))
                .collect(),
        ),
        FieldBounds::Hashes(list) => {
            let bin = |h: u64| {
                Bson::Binary(bson::Binary {
                    subtype: bson::spec::BinarySubtype::UserDefined(128),
                    bytes: h.to_be_bytes().to_vec(),
                })
            };
            Some(
                list.into_iter()
                    .map(|(lo, hi)| Interval::new(bin(lo), true, bin(hi), true))
                    .collect(),
            )
        }
        _ => None,
    }
}

/// `nodeIsSupportedByWildcardIndex`, and a wildcard index's sparseness: an
/// equality to null, which it holds no key for, or to a non-empty object
/// or array, which it keys by their leaves, is not one it serves.
fn wildcard_fits(pred: &Document) -> bool {
    let Some((op, v)) = pred.iter().next().filter(|_| pred.len() == 1) else {
        return false;
    };
    // A value `$elemMatch` is tagged when every child is compatible with
    // the index, and each of them is held to `nodeIsSupportedByWildcardIndex`
    // (`_compatible`, ELEM_MATCH_VALUE; RM-1121).
    if op == "$elemMatch" {
        return v.as_document().is_some_and(|inner| {
            !inner.is_empty()
                && inner.keys().all(|k| k.starts_with('$') && k != "$and")
                && inner
                    .iter()
                    .all(|(k, val)| wildcard_fits(&doc! { k.clone(): val.clone() }))
        });
    }
    let one = |v: &Bson, op: &str| match v {
        Bson::Null => false,
        Bson::Document(d) => d.is_empty() && (op == "$eq" || op == "$lte"),
        Bson::Array(a) => a.is_empty() && op == "$eq",
        _ => true,
    };
    // What `$expr` derives are comparisons of the same kind.
    let op = match op.as_str() {
        "$_internalExprEq" => "$eq",
        "$_internalExprGt" => "$gt",
        "$_internalExprGte" => "$gte",
        "$_internalExprLt" => "$lt",
        "$_internalExprLte" => "$lte",
        other => other,
    };
    match op {
        "$eq" | "$gt" | "$gte" | "$lt" | "$lte" => one(v, op),
        "$in" => v
            .as_array()
            .is_some_and(|items| items.iter().all(|x| one(x, "$eq"))),
        "$exists" => truthy(v),
        "$type" | "$regex" | "$mod" => true,
        _ => false,
    }
}

/// Whether a key field is the wildcard field of an index (`$**`, or
/// `<prefix>.$**`).
fn is_wildcard_field(field: &str) -> bool {
    field == "$**" || field.ends_with(".$**")
}

/// What mongod expands a wildcard index to for one queried path
/// (`expandWildcardIndexEntry`): the entry `{$_path: 1, <path>: 1}`, multikey
/// where the index holds a metadata key for the path or a prefix of it. A
/// compound index keeps its other fields where they were, and also expands
/// to the entry that names no path (`path` is `None`): `{y: 1, $_path: 1}`.
fn wildcard_entry(index: &Arc<IndexInfo>, path: Option<&str>) -> Arc<IndexInfo> {
    let base = index.wildcard.as_ref().expect("a wildcard index");
    let mut arrays = Vec::new();
    if let Some(path) = path {
        let mut prefix = String::new();
        for part in path.split('.') {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(part);
            if base.arrays.contains(&prefix) {
                arrays.push(prefix.clone());
            }
        }
    }
    let mut key = Document::new();
    let mut multikey_paths = Vec::new();
    let mut value_at = None;
    for (at, (field, dir)) in index.key.iter().enumerate() {
        if !is_wildcard_field(field) {
            key.insert(field.clone(), dir.clone());
            multikey_paths.push(index.multikey_paths.get(at).cloned().unwrap_or_default());
            continue;
        }
        // `$_path` is ascending beside a path, and runs the way its
        // wildcard field does where it names none (measured 8.2.11).
        key.insert(
            "$_path",
            if path.is_some() {
                Bson::Int32(1)
            } else {
                dir.clone()
            },
        );
        multikey_paths.push(vec![]);
        match path {
            Some(path) => {
                key.insert(path, dir.clone());
                multikey_paths.push(arrays.clone());
            }
            None => value_at = Some((key.len(), crate::util::as_i64(dir).unwrap_or(1))),
        }
    }
    Arc::new(IndexInfo {
        text: None,
        whole_text: None,
        text_multikey: false,
        clustered: None,
        name: index.name.clone(),
        key,
        unique: false,
        sparse: false,
        partial: index.partial.clone(),
        multikey_paths,
        several_points: false,
        version: index.version,
        collation: index.collation.clone(),
        plain: false,
        geo: None,
        wildcard: Some(Arc::new(super::node::Wildcard {
            projection: base.projection.clone(),
            arrays: base.arrays.clone(),
            path: path.map(str::to_string),
            expanded: true,
            value_at,
        })),
    })
}

/// The uses of one index for a conjunction: a wildcard index is one use
/// per queried path it serves, as mongod plans it.
fn uses_of(
    index: &Arc<IndexInfo>,
    leaves: &[Leaf],
    parts: &[Document],
    q: &Query,
) -> Vec<IndexUse> {
    let Some(wild) = index.wildcard.as_ref().filter(|_| index.is_wildcard_base()) else {
        return vec![use_index(index, leaves, parts, q)];
    };
    let by_prefix = index.key.len() > 1
        && !index
            .key
            .keys()
            .next()
            .is_some_and(|f| is_wildcard_field(f));
    let mut paths: Vec<&str> = Vec::new();
    for leaf in leaves {
        // `$_path` has two intervals for an `$exists`, which an index with
        // fields ahead of it does not take (measured 8.2.11, 2026-12-10).
        if wild.projection.covers(&leaf.path)
            && wildcard_fits(&leaf.pred)
            && !(by_prefix && leaf.pred.contains_key("$exists"))
            && !paths.contains(&leaf.path.as_str())
        {
            paths.push(&leaf.path);
        }
    }
    // The expansion is over the paths in `FieldRef` order, which is the
    // order its plans are tried in (measured 8.2.11: a tie goes to the
    // path that sorts first, not the first in the query).
    paths.sort_by(|a, b| a.split('.').cmp(b.split('.')));
    // A compound index led by a field of its own is read through that field
    // alone as well, with `$_path` unbounded (measured 8.2.11, 2026-12-10,
    // RM-1111: `{y: 1}` over `{y: 1, $**: 1}`).
    let mut entries: Vec<Arc<IndexInfo>> = Vec::new();
    entries.extend(paths.iter().map(|path| wildcard_entry(index, Some(path))));
    if by_prefix {
        entries.push(wildcard_entry(index, None));
    }
    entries
        .iter()
        .map(|entry| use_index(entry, leaves, parts, q))
        .filter(|u| u.leads)
        // `buildIndexedAnd` builds no plan of an entry of a path where the
        // index has fields ahead of its wildcard field (`wildcardFieldPos`
        // past 1) while the AND still has a child that its one scan did not
        // take off it (`canOnlyAnswerWildcardPrefixQuery`): a predicate
        // that is untagged, or whose bounds are not exact. The entry that
        // names no path is built whatever is left (measured 8.2.11,
        // 2026-12-10, RM-1121: `{y: 1, x: {$gte: 3, $lte: 5}}` over `{y: 1,
        // $**: 1}` has the one plan).
        .filter(|u| {
            let leftover =
                (0..parts.len()).any(|i| !u.covered.contains(&i) && !u.on_key.contains(&i));
            !(by_prefix
                && parts.len() > 1
                && u.index.wildcard.as_ref().is_some_and(|w| w.path.is_some())
                && leftover)
        })
        .collect()
}

fn scan_of(u: &IndexUse, parts: &[Document], backward: bool) -> IxScan {
    IxScan {
        index: u.index.clone(),
        bounds: u.bounds.clone(),
        backward,
        filter: assemble(u.on_key.iter().map(|i| parts[*i].clone()).collect()),
        no_bounds: false,
        whole: !u.leads,
        built: 1,
    }
}

/// What the FETCH over one index rechecks, in mongod's order for it: by
/// path, not the canonical order (`secantus_core::residual_key`) -- unless
/// the index bounds no predicate at all (a hint to an unrelated index), when
/// mongod 8.2.1 keeps the canonical order (RM-422). Predicates tagged with
/// the index come first (RM-439).
fn residual(u: &IndexUse, parts: &[Document]) -> Option<Document> {
    let mut rest: Vec<(usize, Document)> = parts
        .iter()
        .enumerate()
        .filter(|(i, _)| !u.covered.contains(i) && !u.on_key.contains(i))
        .map(|(i, c)| (i, c.clone()))
        .collect();
    if !u.covered.is_empty() || !u.on_key.is_empty() || !u.tagged.is_empty() {
        // The children of a logical node it rechecks come first, by the
        // same key, all untagged (RM-658, 8.2.11: the `$or` of
        // `{x.a: 1}`, `{x: {$type: [4]}}`, `{x: {$not: ...}}` rechecks the
        // `$not` first, then `x`, then `x.a`).
        for (_, c) in &mut rest {
            sort_by_tags(c);
        }
        sort_tagged(&mut rest, &u.index, &u.tagged);
    }
    assemble(rest.into_iter().map(|(_, c)| c).collect())
}

/// Orders the clauses a FETCH over `index` rechecks: those it was assigned
/// (`tagged`) come first, in the order of its fields, and the others by path
/// (measured 8.2.11, 2026-12-30: `{b: 1, a: 1}` rechecks `b` before `a`).
fn sort_tagged(rest: &mut [(usize, Document)], index: &IndexInfo, tagged: &BTreeSet<usize>) {
    let fields = index.fields();
    let place = |i: &usize, c: &Document| {
        let place = tagged.contains(i).then(|| {
            let path = c.keys().next().map_or("", String::as_str);
            let under = |f: &str| f.strip_prefix(path).is_some_and(|r| r.starts_with('.'));
            fields
                .iter()
                .position(|(f, _)| *f == path)
                .or_else(|| fields.iter().position(|(f, _)| under(f)))
        });
        (place.is_none(), place.flatten())
    };
    rest.sort_by(|(i, a), (j, b)| {
        place(i, a)
            .cmp(&place(j, b))
            .then_with(|| secantus_core::residual_cmp(a, b))
    });
}

/// `sortUsingTags` over clauses no index is assigned: what is rechecked
/// above an `OR` comes by path, and so do the children of each logical
/// clause (measured 8.2.11, 2026-12-01: `{$or: [{a: 1}, {b: 2}], c: {$gt:
/// 1}, e: {$lt: 9}}` rechecks `c` first, where the canonical order has `e`).
fn sort_untagged(rest: &mut [Document]) {
    rest.iter_mut().for_each(sort_by_tags);
    rest.sort_by(secantus_core::residual_cmp);
}

/// `sortUsingTags` below the top: every `$and` / `$or` / `$nor` a residual
/// clause holds orders its children by path, then match type.
fn sort_by_tags(clause: &mut Document) {
    for (key, value) in clause.iter_mut() {
        if let ("$and" | "$or" | "$nor", Bson::Array(children)) = (key.as_str(), value) {
            for child in children.iter_mut() {
                if let Bson::Document(d) = child {
                    sort_by_tags(d);
                }
            }
            children.sort_by(|a, b| match (a, b) {
                (Bson::Document(a), Bson::Document(b)) => secantus_core::residual_cmp(a, b),
                _ => std::cmp::Ordering::Equal,
            });
        }
    }
}

/// When the leading fields are a few points and the sort follows them, mongod
/// scans each point and merges: one scan per combination of points, in the
/// order the scan meets them (a field read against its direction meets its
/// points greatest first).
fn explode(
    u: &IndexUse,
    sort: &Document,
    parts: &[Document],
    collation: Option<&Collation>,
) -> Option<Node> {
    let (combos, backward) = explode_bounds(&u.index, &u.bounds, sort, 200, collation)?;
    let inputs = combos
        .into_iter()
        .map(|bounds| {
            Node::IxScan(IxScan {
                bounds,
                ..scan_of(u, parts, backward)
            })
        })
        .collect();
    Some(Node::SortMerge {
        pattern: sort.clone(),
        dedup: u.index.is_multikey(),
        inputs,
    })
}

/// `explodeForSort` over one scan's bounds: the bounds of each scan to
/// merge, in the order the merge meets them, and the direction they are
/// walked -- or `None` when the points do not lead to the sort, or would
/// take more than `cap` scans.
fn explode_bounds(
    index: &IndexInfo,
    bounds: &[Vec<Interval>],
    sort: &Document,
    cap: usize,
    collation: Option<&Collation>,
) -> Option<(Vec<Vec<Vec<Interval>>>, bool)> {
    let fields = index.fields();
    let mut probe = bounds.to_vec();
    let mut exploded = Vec::new();
    let mut count = 1;
    for pos in 0..bounds.len() {
        let list = &bounds[pos];
        // `explodeForSort`: only the leading fields whose bounds are points
        // explode; a range ends them (measured 8.2.11: `{b: {$in: [1, 2,
        // 3]}, a: {$gt: 10}}` sorted on `b` over `a_1_b_1` sorts the scan's
        // keys, it does not merge three scans).
        if !list.iter().all(Interval::is_point) {
            break;
        }
        if list.len() < 2 {
            continue;
        }
        if count * list.len() > cap {
            return None;
        }
        count *= list.len();
        probe[pos] = vec![list[0].clone()];
        exploded.push(pos);
        let Some(backward) = serves_sort(index, &probe, sort, collation) else {
            continue;
        };
        // `explodeForSort` wants the sort to be the key fields left after
        // the leading points, in order: a sort that names a point field
        // too (`{y: 1, x: 1}` over `x_1_y_1`, `x` exploded) is sorted, not
        // merged (measured 8.2.11, 2026-12-14).
        let rest: Vec<&str> = fields
            .iter()
            .zip(bounds)
            .skip(pos + 1)
            .filter(|(_, b)| !matches!(b.as_slice(), [one] if one.is_point()))
            .map(|((f, _), _)| *f)
            .collect();
        if sort.len() > rest.len() || !sort.keys().zip(&rest).all(|(k, f)| k == f) {
            continue;
        }
        let mut combos: Vec<Vec<Vec<Interval>>> = vec![bounds.to_vec()];
        for &at in &exploded {
            let mut points = bounds[at].clone();
            if (fields[at].1 < 0) != backward {
                points.reverse();
            }
            combos = combos
                .into_iter()
                .flat_map(|c| {
                    points.iter().map(move |point| {
                        let mut next = c.clone();
                        next[at] = vec![point.clone()];
                        next
                    })
                })
                .collect();
        }
        return Some((combos, backward));
    }
    None
}

/// How much the fixed order of preference likes an index for a query: more
/// bounded fields, then the field a `distinct` wants, more point bounds,
/// the sort, a covered projection, a shorter key. It decides between
/// candidates mongod's trial scores alike, and stands in for the trial
/// when the collection is not counted.
type Preference = (usize, bool, usize, bool, bool, usize);

fn preference(u: &IndexUse, parts: &[Document], q: &Query) -> Preference {
    let sorts =
        sort_of(q).is_some_and(|s| serves_sort(&u.index, &u.bounds, s, q.collation).is_some());
    let covers = q
        .projection
        .is_some_and(|p| residual(u, parts).is_none() && covers(&u.index, &u.bounds, p));
    let points = u
        .bounds
        .iter()
        .filter(|list| matches!(list.as_slice(), [one] if one.is_point()))
        .count();
    let holds = q.wanted.is_some_and(|f| u.index.position(f).is_some());
    (
        u.bounded_fields,
        holds,
        points,
        sorts,
        covers,
        usize::MAX - u.index.key.len(),
    )
}

/// Every index a predicate of the conjunction bounds, in catalog order.
fn candidate_uses(
    leaves: &[Leaf],
    parts: &[Document],
    q: &Query,
    catalog: &[Arc<IndexInfo>],
) -> Vec<IndexUse> {
    let uses: Vec<IndexUse> = catalog
        .iter()
        .filter(|ix| {
            // A geo index is read for a geo predicate on its field only.
            eligible(ix, q) && (ix.geo.is_none() || geo_leaves(ix, leaves).next().is_some())
                || ix.is_wildcard_base() && ix.partial.as_ref().is_none_or(|p| (q.implies)(p))
        })
        .flat_map(|ix| uses_of(ix, leaves, parts, q))
        .filter(|u| u.leads)
        .collect();
    // `QueryPlannerIXSelect::stripUnneededAssignments`: under an AND, the
    // first equality an index that is unique on its one field serves is the
    // plan, every other assignment cleared with nothing to try against it
    // (mongod r8.2.11, `planner_ixselect.cpp`; measured: `{_id: 3, a: 3}`
    // with `a_1` reports no rejected plans). A query that is one predicate
    // is no AND, and keeps every index it could read.
    if q.strips(parts) {
        for leaf in leaves.iter().filter(|l| !l.derived) {
            if leaf.pred.len() != 1 || !leaf.pred.contains_key("$eq") {
                continue;
            }
            let unique_on = |u: &IndexUse| {
                u.index.unique
                    && u.index.key.len() == 1
                    && u.index.position(&leaf.path) == Some(0)
                    && u.index.clustered.is_none()
            };
            if let Some(at) = uses.iter().position(unique_on) {
                let mut uses = uses;
                return vec![uses.swap_remove(at)];
            }
        }
    }
    uses
}

/// Whether an equality on a unique index leaves a query over `parts` no
/// other plan, its `$or`s' included ([`candidate_uses`]; measured 8.2.11,
/// 2027-01-01: `{_id: 3, $or: [{a: 3}, {s: 1}]}` over `a_1` and `s_1`).
fn read_by_unique(parts: &[Document], q: &Query, catalog: &[Arc<IndexInfo>]) -> bool {
    if q.hint != Hint::None || !q.strips(parts) {
        return false;
    }
    let leaves = leaves_of(parts);
    matches!(
        candidate_uses(&leaves, parts, q, catalog).as_slice(),
        [only] if only.index.unique
            && only.index.key.len() == 1
            && leaves.iter().any(|l| {
                !l.derived
                    && l.pred.len() == 1
                    && l.pred.contains_key("$eq")
                    && only.index.position(&l.path) == Some(0)
            })
    )
}

/// The index access for a conjunction, if any index is worth reading.
fn index_access(parts: &[Document], q: &Query, catalog: &[Arc<IndexInfo>]) -> Option<Access> {
    let leaves = leaves_of(parts);
    let hinted = match &q.hint {
        Hint::Index(name) => catalog.iter().find(|ix| &ix.name == name),
        _ => None,
    };
    let chosen: IndexUse = if let Some(index) = hinted {
        let mut uses = uses_of(index, &leaves, parts, q);
        match uses.len() {
            0 => use_index(index, &leaves, parts, q),
            _ => {
                let best = uses.iter().map(|u| preference(u, parts, q)).max()?;
                let at = uses.iter().position(|u| preference(u, parts, q) == best)?;
                uses.swap_remove(at)
            }
        }
    } else {
        let mut uses = candidate_uses(&leaves, parts, q, catalog);
        let best = uses.iter().map(|u| preference(u, parts, q)).max()?;
        let at = uses.iter().position(|u| preference(u, parts, q) == best)?;
        uses.swap_remove(at)
    };
    Some(access_of(chosen, parts, q))
}

/// The access through one index: its scan, and what the fetch rechecks.
fn access_of(chosen: IndexUse, parts: &[Document], q: &Query) -> Access {
    let sort = sort_of(q);
    let fetch_filter = residual(&chosen, parts).map(Arc::new);
    let index = chosen.index.clone();
    if q.min_max {
        // A sort the index gives walks it that way between `min` and `max`
        // (mongod 8.2.11: `IXSCAN ... backward` for the reverse of the key).
        let backward = sort
            .filter(|_| !collation_differs(&index, q.collation))
            .and_then(|s| serves_sort(&index, &chosen.bounds, s, q.collation));
        return Access {
            scan: Node::IxScan(IxScan {
                no_bounds: true,
                backward: backward.unwrap_or(false),
                ..IxScan::full(index.clone())
            }),
            fetch_filter,
            indexed: true,
            index: Some(index),
            sorted: backward.is_some(),
            subplan: false,
        };
    }
    // An index keyed by another collation holds strings in another order:
    // only the fields whose bounds can hold one give up the sort.
    if let Some(s) = sort {
        if let Some(backward) = serves_sort(&index, &chosen.bounds, s, q.collation) {
            return Access {
                scan: Node::IxScan(scan_of(&chosen, parts, backward)),
                fetch_filter,
                indexed: true,
                index: Some(index),
                sorted: true,
                subplan: false,
            };
        }
        if let Some(merge) = explode(&chosen, s, parts, q.collation) {
            return Access {
                scan: merge,
                fetch_filter,
                indexed: true,
                index: Some(index),
                sorted: true,
                subplan: false,
            };
        }
    }
    Access {
        scan: Node::IxScan(scan_of(&chosen, parts, false)),
        fetch_filter,
        indexed: true,
        index: Some(index),
        sorted: false,
        subplan: false,
    }
}

/// An `$or` whose every branch has an index, and the filter its fetch
/// rechecks when the whole `$or` is one scan.
///
/// mongod sorts the branches by the index each reads. Branches that are one
/// predicate on an index's leading field share ONE scan of that index, their
/// bounds joined; a branch of several predicates keeps a scan of its own.
/// The scans come out index by index, except that the last index's shared
/// scan follows every branch that has its own.
/// The scans of an `$or`, one per branch (or one per index the
/// single-predicate branches share), and what the documents they return are
/// rechecked against. `outer` holds the clauses beside the `$or`, which
/// mongod pushes down into each branch (measured 8.2.11: `{$or: [{a: 3},
/// {c: 5}], b: 2}` reads `a_1_b_1` with `b` bounded for the first branch);
/// a branch reads only an index on a field the branch itself names. An
/// outer clause every branch's bounds decide is rechecked nowhere (8.2.11:
/// `{$or: [{y: 0}, {y: 1, x: {$gt: 3}}], x: {$lt: 10}}` over `y_1_x_1`
/// reads `PROJECTION_DEFAULT <- OR <- IXSCAN`, no FETCH); any other is
/// rechecked above the `OR`, not in a branch. The third value says, per
/// outer clause, whether it is rechecked.
fn or_access(
    branches: &[Bson],
    outer: &[Document],
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    cluster: Option<&Arc<IndexInfo>>,
) -> Option<(Node, Option<Document>, Vec<bool>)> {
    or_access_as(branches, outer, q, catalog, cluster, &mut OrChoice::Pick)
}

/// How [`or_access_as`] picks each branch's access.
enum OrChoice<'a> {
    /// The one each branch's own trial picks.
    Pick,
    /// Counts the accesses each branch could be read by, and picks the
    /// first (the counts are what [`or_variants`] enumerates).
    Count(&'a mut Vec<usize>),
    /// The access at this position of each branch's candidates.
    Variant(&'a [usize]),
}

/// mongod's cap on the plans it enumerates for the `$or`s of one query
/// (`internalQueryEnumerationMaxOrSolutions`).
const MAX_OR_SOLUTIONS: usize = 10;

/// mongod's cap on the plans it enumerates for one query
/// (`internalQueryPlannerMaxIndexedSolutions`; measured 8.2.12, 2026-12-30:
/// 200 `$or`s side by side, each with an index for its branches, are 64
/// plans).
const MAX_INDEXED_SOLUTIONS: usize = 64;

/// The `$or` among `parts` that holds a `$text`: every plan of the query
/// reads it, a `$text` being a predicate only its index answers. One that is
/// all of the query is the subplanner's, unless its score is read (measured
/// 8.2.11, 2026-12-29).
fn text_or(parts: &[Document]) -> Option<usize> {
    parts
        .iter()
        .position(|p| p.contains_key("$or") && crate::text::holds(p))
        .filter(|at| parts.len() > 1 || crate::text::is_scored(&parts[*at]))
}

/// The plans of a query whose `$or` at `at` holds a `$text`, the clauses
/// beside it rechecked above the `OR` (measured 8.2.11, 2026-12-29).
fn text_or_plans(
    parts: &[Document],
    at: usize,
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    cluster: Option<&Arc<IndexInfo>>,
) -> Vec<Access> {
    let Ok(branches) = parts[at].get_array("$or") else {
        return Vec::new();
    };
    let mut rest = parts.to_vec();
    rest.remove(at);
    or_variants(branches, &rest, q, catalog, cluster)
        .into_iter()
        .map(|(scan, recheck, kept)| {
            let mut kept = kept.into_iter();
            let mut above = rest.clone();
            above.retain(|_| kept.next().unwrap_or(true));
            sort_untagged(&mut above);
            // The branch of the `$text` decides none of what an `$expr`
            // derived, which is taken out as the filter is built.
            if above.iter().any(|c| c.contains_key("$expr")) {
                above.retain(|c| !is_expr_twin(c));
                above.extend(rest.iter().filter(|c| is_expr_twin(c)).cloned());
            }
            above.extend(recheck);
            Access {
                sorted: matches!(scan, Node::SortMerge { .. }),
                scan,
                fetch_filter: assemble(above).map(Arc::new),
                indexed: true,
                index: None,
                subplan: rest.is_empty(),
            }
        })
        .collect()
}

/// An `$or` beside other clauses, read branch by branch, in every
/// combination of the accesses its branches could take: mongod's
/// enumerator offers each branch's every index (a branch that names a
/// compound index's leading field is read through it with the clauses
/// beside the `$or` pushed down, or through a shorter index without them),
/// and combines them with the first branch changing fastest, up to
/// [`MAX_OR_SOLUTIONS`] (`PlanEnumerator::_nextMemoForOr` /
/// `enumerateOr`; measured 8.2.11, 2026-11-28: `{$or: [{a: 3}, {b: 5}], c:
/// {$lt: 3}}` over `a_1`, `b_1`, `a_1_c_1` and `b_1_c_1` tries four plans).
fn or_variants(
    branches: &[Bson],
    outer: &[Document],
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    cluster: Option<&Arc<IndexInfo>>,
) -> Vec<(Node, Option<Document>, Vec<bool>)> {
    let mut counts = Vec::new();
    if or_access_as(
        branches,
        outer,
        q,
        catalog,
        cluster,
        &mut OrChoice::Count(&mut counts),
    )
    .is_none()
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    for at in super::enumerator::lockstep_order(&counts) {
        if let Some(found) = or_access_as(
            branches,
            outer,
            q,
            catalog,
            cluster,
            &mut OrChoice::Variant(&at),
        ) {
            out.push(found);
        }
        if out.len() >= MAX_OR_SOLUTIONS {
            break;
        }
    }
    out
}

/// The indexes as the enumerator knows them (`IndexEntry`).
fn model_indexes(usable: &[Arc<IndexInfo>]) -> Vec<super::enumerator::EIndex> {
    usable
        .iter()
        .map(|ix| super::enumerator::EIndex {
            key: ix.fields().iter().map(|(f, _)| f.to_string()).collect(),
            wildcard: ix.wildcard.is_some(),
            multikey: ix.is_multikey(),
            multikey_paths: if ix.is_multikey() && !ix.several_points {
                ix.multikey_paths
                    .iter()
                    .map(|p| p.iter().map(|s| s.matches('.').count()).collect())
                    .collect()
            } else {
                Vec::new()
            },
        })
        .collect()
}

/// The leaves as the enumerator knows them (`RelevantTag`): the indexes
/// that can bound each, first or not first, and whether it bounds its
/// field to one value.
fn model_preds(
    leaves: &[Leaf],
    own_parts: usize,
    usable: &[Arc<IndexInfo>],
    collation: Option<&Collation>,
) -> Vec<super::enumerator::EPred> {
    leaves
        .iter()
        .map(|l| {
            let mut first = Vec::new();
            let mut not_first = Vec::new();
            for (id, ix) in usable.iter().enumerate() {
                let ctx = Ctx {
                    multikey: ix.is_multikey(),
                    sparse: ix.sparse,
                    collated: false,
                    plain_strings: true,
                    keys_only: false,
                };
                let at = ix.fields().iter().position(|(f, _)| *f == l.path);
                // A hashed field bounds an equality (the hash of each value)
                // and `$exists`, and no range.
                let geo_field = at.is_some_and(|p| {
                    ix.key
                        .values()
                        .nth(p)
                        .is_some_and(|v| matches!(v.as_str(), Some("2dsphere" | "2d")))
                });
                let geo_pred = l
                    .pred
                    .keys()
                    .any(|k| matches!(k.as_str(), "$geoWithin" | "$geoIntersects"));
                let bounds = match at {
                    Some(p) if ix.is_hashed(p) => {
                        super::bounds::hashed_leaf_bounds(&l.pred, ctx, ix.collation.as_ref())
                    }
                    // A geo field takes the geo predicates, which bound it by
                    // cells and are never points; no other predicate.
                    Some(_) if geo_field => geo_pred.then(|| (vec![Interval::all()], Tight::Exact)),
                    _ => leaf_bounds(&l.pred, ctx),
                };
                if bounds.is_none() {
                    continue;
                }
                // An index whose collation is not the query's serves no
                // predicate on strings, and every other (measured 8.2.11,
                // 2026-12-10, RM-1102: numbers over a collated index).
                if collation_differs(ix, collation) && super::bounds::pred_collatable(&l.pred) {
                    continue;
                }
                match at {
                    Some(0) => first.push(id),
                    Some(_) => not_first.push(id),
                    None => {}
                }
            }
            // The bounds of every predicate the node itself holds on the path,
            // intersected: `{a: {$in: [2, 3]}}` beside `{a: {$lte: 2}}` bounds
            // `a` to the point 2, and an index scan of it is in `RecordId`
            // order (measured 8.2.11, 2026-12-10, RM-1106). A clause beside an
            // `$or` is an outside predicate: it bounds no scan of a branch but
            // its own tag's.
            let plain = Ctx {
                multikey: false,
                sparse: false,
                collated: false,
                plain_strings: true,
                keys_only: false,
            };
            let mut together: Option<Vec<Interval>> = None;
            for other in leaves.iter().filter(|o| {
                o.path == l.path
                    && !o.derived
                    && (o.clause < own_parts) == (l.clause < own_parts)
                    && (l.clause < own_parts || std::ptr::eq(*o, l))
            }) {
                let Some((list, _)) = leaf_bounds(&other.pred, plain) else {
                    continue;
                };
                together = Some(match together {
                    Some(so_far) => intersect(&so_far, &list),
                    None => list,
                });
            }
            let point = together
                .is_some_and(|list| matches!(list.as_slice(), [one] if one.is_point()))
                && leaf_bounds(&l.pred, plain).is_some();
            super::enumerator::EPred {
                path: l.path.clone(),
                first,
                not_first,
                elem_match: None,
                path_prefix: super::enumerator::path_prefix(&l.path),
                point,
            }
        })
        .collect()
}

/// The choices mongod's `PlanEnumerator` lists for one branch of a contained
/// `$or`: the branch's own predicates, with the clauses beside the `$or`
/// as outside predicates that an index may take (`prepMemo`,
/// `enumerateOneIndex`, `enumerateAndIntersect`). `None` for a branch the
/// port does not model (geo, wildcard, hashed or collated indexes, an
/// `$elemMatch`'s derived predicates), which keeps the planner's own list.
fn branch_choices(
    parts: &[Document],
    own_parts: usize,
    usable: &[Arc<IndexInfo>],
    q: &Query,
) -> Option<Modelled> {
    use super::enumerator::{and_choices, AndInput};
    if q.hint != Hint::None || q.min_max || q.wanted.is_some() {
        return None;
    }
    let leaves = leaves_of(parts);
    if leaves.iter().any(|l| l.derived || l.pred.len() != 1) {
        return None;
    }
    let indexes = model_indexes(usable);
    if usable.iter().any(|ix| {
        !eligible(ix, q)
            || !ix.plain
            || ix.wildcard.is_some()
            || ix.geo.is_some()
            || collation_differs(ix, q.collation)
    }) {
        return None;
    }
    let preds = model_preds(&leaves, own_parts, usable, q.collation);
    let own: Vec<usize> = (0..leaves.len())
        .filter(|&i| leaves[i].clause < own_parts)
        .collect();
    let outside: Vec<usize> = (0..leaves.len())
        .filter(|&i| leaves[i].clause >= own_parts)
        .collect();
    let choices = and_choices(&AndInput {
        preds: &preds,
        indexes: &indexes,
        indexed: &own,
        outside: &outside,
        subnodes: &[],
        intersect: !q.sbe,
    });
    Some(Modelled {
        choices,
        preds,
        indexes,
    })
}

/// One branch as the enumerator modelled it: its choices, and what the
/// access planner needs to tell which of them it can build.
struct Modelled {
    choices: Vec<super::enumerator::Choice>,
    preds: Vec<super::enumerator::EPred>,
    indexes: Vec<super::enumerator::EIndex>,
}

/// The access one enumerator choice stands for, from the planner's own
/// candidates; `None` when mongod's access planner would fail to build it.
fn choice_access(
    modelled: &Modelled,
    at: usize,
    usable: &[Arc<IndexInfo>],
    found: &[(Access, Option<Preference>)],
) -> Option<Access> {
    let choices = &modelled.choices;
    let choice = choices.get(at)?;
    // An intersection whose scans are not all points has no sorted form,
    // and hash intersection is off: whatever the planner's own candidates
    // hold, mongod builds none (measured 8.2.11, RM-1105: the pair `t_1`,
    // `b_1` of `{$or: [{t: 2, b: {$lt: 4}}, {b: 1}], b: 3}` takes no
    // outside clause, so `b_1` scans a range).
    if !super::enumerator::buildable(choice, &modelled.preds, &modelled.indexes) {
        return None;
    }
    let names: Vec<&str> = choice
        .assignments
        .iter()
        .map(|a| usable[a.index].name.as_str())
        .collect();
    let [one] = choice.assignments.as_slice() else {
        // Intersections: an AND_SORTED over exactly these indexes.
        let mut want: Vec<&str> = names;
        want.sort_unstable();
        return found
            .iter()
            .map(|(a, _)| a)
            .find(|a| match &a.scan {
                Node::AndSorted(scans) => {
                    let mut have: Vec<&str> = scans
                        .iter()
                        .filter_map(|s| match s {
                            Node::IxScan(ix) => Some(ix.index.name.as_str()),
                            _ => None,
                        })
                        .collect();
                    have.sort_unstable();
                    have == want
                }
                _ => false,
            })
            .cloned();
    };
    // The nth single-index choice of this index reads its nth candidate.
    let nth = choices[..at]
        .iter()
        .filter(|c| matches!(c.assignments.as_slice(), [o] if o.index == one.index))
        .count();
    found
        .iter()
        .map(|(a, _)| a)
        .filter(|a| {
            a.index
                .as_ref()
                .is_some_and(|ix| ix.name == usable[one.index].name)
        })
        .nth(nth)
        .cloned()
}

/// A branch's field, and the paths an object-form `$elemMatch` on it
/// names beneath it: mongod reads `{d: {$elemMatch: {e: {$lt: 3}}}}` from
/// `d.e_1` (measured 8.2.11, 2026-11-30, RM-910).
fn elem_match_paths(path: &str, value: &Bson, named: &mut BTreeSet<String>) {
    named.insert(path.to_string());
    let Some(Bson::Document(inner)) = value.as_document().and_then(|d| d.get("$elemMatch")) else {
        return;
    };
    // The canonical form holds several inner clauses under an `$and`.
    let mut docs = vec![inner];
    while let Some(d) = docs.pop() {
        for (k, v) in d {
            if k == "$and" {
                if let Bson::Array(all) = v {
                    docs.extend(all.iter().filter_map(Bson::as_document));
                }
            } else if !k.starts_with('$') {
                elem_match_paths(&format!("{path}.{k}"), v, named);
            }
        }
    }
}

/// The paths the clauses of an `$or`'s branch name themselves: an index on
/// none of them does not read it.
fn named_paths(branch: &Document) -> BTreeSet<String> {
    fn add(clause: &Document, named: &mut BTreeSet<String>) {
        for (k, v) in clause {
            if !k.starts_with('$') {
                elem_match_paths(k, v, named);
            }
        }
    }
    let mut named = BTreeSet::new();
    match branch.get_array("$and") {
        Ok(parts) if branch.len() == 1 => {
            for p in parts.iter().filter_map(Bson::as_document) {
                add(p, &mut named);
            }
        }
        _ => add(branch, &mut named),
    }
    named
}

/// Whether each of an `$or`'s branches names a field of some index. One that
/// does not leaves the `$or` unread, which settles it before the clauses
/// beside it are copied for its branches: a filter may hold thousands.
fn each_names_an_index(branches: &[Bson], catalog: &[Arc<IndexInfo>]) -> bool {
    branches.iter().all(|b| {
        b.as_document().is_some_and(|b| {
            let named = named_paths(b);
            catalog
                .iter()
                .any(|ix| ix.fields().iter().any(|(f, _)| named.contains(*f)))
        })
    })
}

/// The fields a clause names, beneath its logical operators.
fn clause_fields(clause: &Document) -> Vec<String> {
    let mut out = Vec::new();
    for (k, v) in clause {
        if !k.starts_with('$') {
            out.push(k.clone());
        } else if let Bson::Array(all) = v {
            for c in all.iter().filter_map(Bson::as_document) {
                out.extend(clause_fields(c));
            }
        }
    }
    out
}

fn or_access_as(
    branches: &[Bson],
    outer: &[Document],
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    cluster: Option<&Arc<IndexInfo>>,
    choice: &mut OrChoice,
) -> Option<(Node, Option<Document>, Vec<bool>)> {
    // The subplanner plans each branch in the classic engine, whatever
    // runs the query (measured 8.2.11, 2026-11-08: a rooted `$or` behind a
    // `$group` caches its branch with `worksType: "works"`).
    let picks = matches!(choice, OrChoice::Pick);
    let plain = Query {
        sort: None,
        projection: None,
        projected: q.projected
            || q.projection.is_some_and(|p| !p.is_empty())
            || (!picks && crate::text::holds(q.canonical)),
        hint: Hint::None,
        sbe: false,
        // It plans a rooted `$or`'s branches as a `find`'s, a `distinct`'s
        // included: each has its own trial, and the key asked for is no
        // part of it (measured 8.2.11, 2026-12-01, RM-939).
        wanted: q.wanted.filter(|_| !outer.is_empty()),
        ..q.clone()
    };
    // Per index, in catalog order: the single-predicate branches reading it,
    // each its scan, whether its bounds decide it, and the branch.
    type Branch = (IxScan, Tight, Document);
    let mut shared: Vec<(usize, Vec<Branch>)> = Vec::new();
    let mut own = Vec::new();
    let mut rechecked: Vec<bool> = outer.iter().map(|c| c.contains_key("$or")).collect();
    let mut searched: Option<Node> = None;
    for (branch_at, branch) in branches.iter().enumerate() {
        let doc = branch.as_document()?;
        let mut parts = clauses(doc);
        let own_parts = parts.len();
        // The branch with the `$text`: first when it is all of the branch,
        // else where its index's place among the collection's puts it
        // (measured 8.2.11, 2026-12-29).
        if crate::text::holds(doc) {
            if let Some(found) = text_branch(&parts, outer, &plain, catalog) {
                let (tag, node, left) = found?;
                for (at, clause) in outer.iter().enumerate() {
                    rechecked[at] |= left.contains(clause);
                }
                match tag {
                    Some(tag) => own.push((tag, node)),
                    None => searched = Some(node),
                }
                if let OrChoice::Count(counts) = choice {
                    counts.push(1);
                }
                continue;
            }
        }
        let top: BTreeSet<String> = parts
            .iter()
            .flat_map(|p| p.keys().filter(|k| !k.starts_with('$')).cloned())
            .collect();
        let named = named_paths(doc);
        // Only predicates are pushed down: another `$or` beside this one is
        // rechecked above it (measured 8.2.11, RM-894: `OR(a_1, b_1)` under
        // a FETCH, with `a_1_c_1` and `b_1_c_1` there to take its `c`).
        parts.extend(outer.iter().filter(|c| !c.contains_key("$or")).cloned());
        let combined = if outer.is_empty() {
            doc.clone()
        } else {
            assemble(parts.clone())?
        };
        let usable: Vec<Arc<IndexInfo>> = if outer.is_empty() {
            catalog.to_vec()
        } else {
            catalog
                .iter()
                .filter(|ix| ix.fields().iter().any(|(f, _)| named.contains(*f)))
                .cloned()
                .collect()
        };
        // A branch that names `_id` may read the clustered collection
        // between the `_id`s it names (measured 8.2.11, 2026-11-26:
        // `{$or: [{_id: {$gt: 8}}, {_id: {$lt: 2}}]}` is an `OR` of two
        // `CLUSTERED_IXSCAN`s).
        let branch_cluster = cluster.filter(|_| named.contains("_id"));
        // mongod plans each branch on its own, with its multi-planner when
        // several plans could answer it (the subplanner, 8.2.11): the
        // branch's own trial, which `explain` does not list.
        let alone = Query {
            canonical: &combined,
            limit: 0,
            skip: 0,
            ..plain.clone()
        };
        let alternatives = match choice {
            OrChoice::Pick => None,
            _ => {
                let mut found = candidates(
                    &parts,
                    &alone,
                    &usable,
                    branch_cluster,
                    assemble(parts.clone()),
                );
                if found.is_empty() {
                    return None;
                }
                // mongod's enumerator lists the branch's choices, among
                // them intersections its access planner then cannot build
                // (they still take their turn in the odometer).
                let modelled = branch_choices(&parts, own_parts, &usable, &alone);
                if let OrChoice::Count(counts) = choice {
                    counts.push(modelled.as_ref().map_or(found.len(), |m| m.choices.len()));
                }
                let at = match choice {
                    OrChoice::Variant(v) => v.get(branch_at).copied().unwrap_or(0),
                    _ => 0,
                };
                match modelled {
                    Some(m) if m.choices.is_empty() => return None,
                    Some(m) => match choice {
                        // Counting only: a choice that cannot be built
                        // still counts, and the first plan stands in.
                        OrChoice::Count(_) => choice_access(&m, at, &usable, &found)
                            .or_else(|| found.first().map(|f| f.0.clone())),
                        _ => Some(choice_access(&m, at, &usable, &found).or_else(|| {
                            // The enumerator's pair takes no outside
                            // clause (`enumerateAndIntersect`), so its
                            // scans are bounded by the branch's own
                            // predicates alone, which the planner's
                            // candidates, built with the outside
                            // clauses, may not hold (measured 8.2.11,
                            // RM-1105 fuzz: `{$or: [{b: 3, a: 6}, ..],
                            // b: 4}` over `a_1`, `b_1`).
                            if m.choices.get(at)?.assignments.len() < 2 {
                                return None;
                            }
                            let own_only = parts[..own_parts].to_vec();
                            let own_doc = assemble(own_only.clone())?;
                            let own_query = Query {
                                canonical: &own_doc,
                                ..alone.clone()
                            };
                            let found_own = candidates(
                                &own_only,
                                &own_query,
                                &usable,
                                branch_cluster,
                                assemble(own_only.clone()),
                            );
                            choice_access(&m, at, &usable, &found_own)
                        })?),
                    },
                    None => (at < found.len()).then(|| found.swap_remove(at).0),
                }
            }
        };
        let tried_alone = plain
            .trial
            .filter(|_| alternatives.is_none())
            .and_then(|trial| {
                let kept = trial.ranked.replace(Vec::new());
                // A branch is planned, tried and cached with the query's
                // sort (measured 8.2.11, 2026-12-05, RM-982: `{$or: [{x:
                // 1}, {x: 8, y: 1}]}` sorted by `y` caches its branches
                // under `sort: {y: -1}`, and the second reads `y_1`, which
                // returns the sort, where unsorted it reads `x_1`). Only
                // the index the winner reads is kept: the `OR` is built
                // from the branch's unsorted plan over that index.
                let sorted = Query {
                    sort: q.sort,
                    ..alone.clone()
                };
                let found = tried(
                    &parts,
                    &sorted,
                    &usable,
                    branch_cluster,
                    trial,
                    assemble(parts.clone()),
                )
                .map(|won| match (&won.index, q.sort) {
                    (Some(ix), Some(_)) => candidates(
                        &parts,
                        &alone,
                        std::slice::from_ref(ix),
                        None,
                        assemble(parts.clone()),
                    )
                    .into_iter()
                    .map(|(a, _)| a)
                    .find(|a| a.index.as_ref().is_some_and(|i| Arc::ptr_eq(i, ix)))
                    .unwrap_or(won),
                    _ => won,
                });
                *trial.ranked.borrow_mut() = kept;
                found
            });
        let mut access = match (alternatives, tried_alone) {
            (Some(found), _) | (None, Some(found)) => found,
            (None, None) => match text_or(&parts) {
                Some(at) => text_or_plans(&parts, at, &alone, &usable, branch_cluster)
                    .into_iter()
                    .next()?,
                None => index_access(&parts, &plain, &usable).or_else(|| {
                    branch_cluster
                        .and_then(|c| clustered_scan(&parts, &plain, c, None))
                        .filter(bounded)
                })?,
            },
        };
        // A branch whose winner is a walk of the sort's index that no
        // predicate of the branch is tagged for has no index tags to build
        // the `OR` from (`tagAccordingToCache` fails), and the subplanner
        // plans the whole query instead (measured 8.2.11, 2026-12-10,
        // RM-1108: `{$or: [{d: {$gt: 2}}, {t: 6}]}` sorted by `a` over `a_1`
        // lists the walks of `a_1` and `a_1_b_1` and the `SORT` of the `OR`).
        if q.sort.is_some() && outer.is_empty() {
            if let Node::IxScan(ix) = &access.scan {
                let lead = ix.index.fields()[0].0;
                if !top.contains(lead) && ix.bounds.iter().all(|l| l.iter().all(Interval::is_all)) {
                    return None;
                }
            }
        }
        // An outer clause this branch's bounds leave to a filter is
        // rechecked, in the branch or above the `OR`.
        let mut pushed_inexact = false;
        // The clauses beside the `$or` this branch took into its own scan:
        // the branch is then an `AND` of its clauses and theirs, not a leaf,
        // and its scan merges with no other (`shouldMergeWithLeaf` joins
        // leaves of an `OR` only; measured 8.2.11, 2026-12-10, RM-1106:
        // `{$or: [{d: {$lt: 2}}, {d: {$gte: 6}}], d: {$gt: 1}}` over `d_1`
        // is an `OR` of `(1, 2)` and `[6, inf]`, not one scan of both).
        let mut took_outside = false;
        let mut pushed: Vec<Document> = Vec::new();
        if !outer.is_empty() {
            let mut left: Vec<Document> = access
                .fetch_filter
                .as_deref()
                .into_iter()
                .flat_map(clauses)
                .collect();
            if let Node::IxScan(ix) = &access.scan {
                left.extend(ix.filter.iter().flat_map(clauses));
            }
            if !matches!(access.scan, Node::IxScan(_)) {
                rechecked.iter_mut().for_each(|r| *r = true);
            }
            // The branch's filter holds a logical clause with its children
            // sorted as `residual` sorts them, so an outer `$or` is compared
            // in that order too.
            let sorted: Vec<Document> = outer
                .iter()
                .map(|c| {
                    let mut c = c.clone();
                    sort_by_tags(&mut c);
                    c
                })
                .collect();
            // A clause the branch's index bounds, inexactly, is rechecked
            // in a FETCH in that branch (mongod pushes it into the branch
            // with its tag); any other is rechecked above the `OR`
            // (measured 8.2.11, 2026-12-06, RM-907: `{$or: [{a: 3}, {b:
            // 5}], c: {$elemMatch: {$lt: 3}}}` over `a_1_c_1` and
            // `b_1_c_1` is `OR <- FETCH <- IXSCAN`, nothing above).
            // A field the branch names itself that the index holds as an
            // array cannot take the outside clause beside its own bounds
            // (the pushdown's `canCombineBounds` is false): it is not
            // pushed, and is rechecked above the `OR` (measured 8.2.11,
            // RM-1105: `{$or: [{c: 5, b: 2}, {t: 4, a: 0}], t: 3}` over a
            // multikey `t_1_a_1` reads `t: [4, 4]` and rechecks `t: 3`).
            let indexed: BTreeSet<&str> = match &access.scan {
                Node::IxScan(ix) => ix
                    .index
                    .fields()
                    .iter()
                    .enumerate()
                    .filter(|(at, (f, _))| {
                        !(top.contains(*f)
                            && ix.index.is_multikey()
                            && ix
                                .index
                                .multikey_paths
                                .get(*at)
                                .is_none_or(|paths| !paths.is_empty()))
                    })
                    .map(|(_, (f, _))| *f)
                    .collect(),
                _ => BTreeSet::new(),
            };
            // A field the index holds arrays of takes one predicate's bounds:
            // the others it leaves to a filter, which mongod rechecks above
            // the `OR`, not in the branch (measured 8.2.11, 2026-12-10,
            // RM-1113: `{$or: [..., {b: {$lt: 3}}], t: {$gte: 0, $lt: 3}}`
            // over a multikey `t_1_b_1` reads a bare `IXSCAN`).
            let multikey_field = |f: &str| match &access.scan {
                Node::IxScan(ix) => ix.index.position(f).is_some_and(|at| {
                    ix.index
                        .multikey_paths
                        .get(at)
                        .is_some_and(|p| !p.is_empty())
                }),
                _ => false,
            };
            let mut kept = Vec::new();
            for (k, clause) in outer.iter().enumerate() {
                let fields = clause_fields(clause);
                let undecided = left.contains(clause) || left.contains(&sorted[k]);
                let tagged = !fields.is_empty()
                    && fields.iter().all(|f| indexed.contains(f.as_str()))
                    // Two comparisons of one array field (`t: {$gte: 0, $lt: 3}`)
                    // are two clauses here, of which a scan's bounds take one.
                    && !(undecided
                        && fields.iter().any(|f| {
                            multikey_field(f)
                                && bounds_field(clause, f)
                                && outer.iter().filter(|o| bounds_field(o, f)).count() > 1
                        }));
                if tagged && !clause.contains_key("$or") {
                    kept.push(clause.clone());
                    kept.push(sorted[k].clone());
                    pushed.push(clause.clone());
                } else if left.contains(clause) || left.contains(&sorted[k]) {
                    rechecked[k] = true;
                }
            }
            let is_outer =
                |c: &Document| (outer.contains(c) || sorted.contains(c)) && !kept.contains(c);
            access.fetch_filter = access
                .fetch_filter
                .and_then(|f| assemble(clauses(&f).into_iter().filter(|c| !is_outer(c)).collect()))
                .map(Arc::new);
            pushed_inexact = access
                .fetch_filter
                .as_ref()
                .is_some_and(|f| clauses(f).iter().any(|c| kept.contains(c)));
            took_outside = !kept.is_empty();
        }
        let at = access
            .index
            .as_ref()
            .and_then(|ix| catalog.iter().position(|c| Arc::ptr_eq(c, ix)));
        match (access.scan, at) {
            (Node::IxScan(ix), Some(at))
                // An `$elemMatch` read through a path beneath its field is
                // a scan of its own, first among the `OR`'s inputs
                // (measured 8.2.11, RM-910).
                if own_parts == 1
                    && !pushed_inexact
                    && !took_outside
                    && top.contains(ix.index.fields()[0].0)
                    && ix
                        .bounds
                        .iter()
                        .skip(1)
                        .all(|l| l.len() == 1 && l[0].is_all()) =>
            {
                let exact = match (&access.fetch_filter, &ix.filter) {
                    (Some(_), _) => Tight::FetchFilter,
                    (None, Some(_)) => Tight::IndexFilter,
                    (None, None) => Tight::Exact,
                };
                match shared.iter_mut().find(|(i, _)| *i == at) {
                    Some((_, list)) => list.push((ix, exact, doc.clone())),
                    None => shared.push((at, vec![(ix, exact, doc.clone())])),
                }
            }
            (scan, _) => own.push((
                branch_tag(&parts[..own_parts], &pushed, &indexes_read(&scan, access.index.as_ref(), catalog)),
                match access.fetch_filter {
                    Some(f) => Node::fetch(Some(f), scan),
                    None => scan,
                },
            )),
        }
    }
    shared.sort_by_key(|(at, _)| *at);
    // A branch with a scan of its own comes in the order of the index it
    // reads too (measured 8.2.11), not the order it was written in.
    own.sort_by(|(a, _), (b, _)| tag_cmp(a, b));
    let mut scans: Vec<(usize, (Node, Option<Document>))> = shared
        .into_iter()
        .map(|(at, mut list)| {
            list.sort_by(|(_, _, a), (_, _, b)| secantus_core::residual_cmp(a, b));
            let loose = |tight: Tight| list.iter().any(|(_, t, _)| *t == tight);
            let fetch = loose(Tight::FetchFilter);
            let mut filter = (fetch || loose(Tight::IndexFilter)).then(|| {
                let all: Vec<Bson> = list
                    .iter()
                    .map(|(_, _, doc)| Bson::Document(doc.clone()))
                    .collect();
                // A lone branch of a larger `$or` keeps the `$or` around its
                // clause, as the filter of its FETCH (measured 8.2.11,
                // 2026-11-23: `{$or: [{a: null}, {b: 2}]}` filters `{$or:
                // [{a: {$eq: null}}]}`).
                match all.as_slice() {
                    [Bson::Document(one)] if branches.len() == 1 => one.clone(),
                    _ => doc! { "$or": all },
                }
            });
            let mut list = list.into_iter().map(|(ix, _, _)| ix);
            let mut scan = list.next().expect("a group holds a scan");
            for other in list {
                let mut joined = std::mem::take(&mut scan.bounds[0]);
                joined.extend(other.bounds[0].iter().cloned());
                scan.bounds[0] = union(joined);
            }
            // Rechecked on the keys where they answer every branch
            // (measured 8.2.11, 2026-12-29: `{$or: [{m: 1}, {m: {$type:
            // "string"}}]}` filters its IXSCAN).
            scan.filter = if fetch { None } else { filter.take() };
            (at, (Node::IxScan(scan), filter))
        })
        .collect();
    if own.is_empty() && scans.len() == 1 && searched.is_none() {
        return (scans.pop()).map(|(_, (scan, filter))| (scan, filter, rechecked));
    }
    let fetched = |(scan, filter): (Node, Option<Document>)| match filter {
        Some(f) => Node::fetch(Some(Arc::new(f)), scan),
        None => scan,
    };
    // The access planner holds a scan the leaves of one index share until a
    // leaf of another index comes, and adds a branch that is an `AND` as it
    // meets it, so ahead of the scan it holds (measured 8.2.11, 2026-12-29:
    // `{$or: [{a: 1}, {b: 1, x: 1}, {c: 1}]}` reads `b_1`, `a_1`, `c_1`).
    // A `$text` that is all of its branch is a leaf too: it ends the scan
    // held as its index's turn comes.
    let search_at = searched
        .as_ref()
        .and_then(|_| catalog.iter().position(|ix| ix.position("_fts").is_some()));
    let mut inputs: Vec<Node> = searched.into_iter().collect();
    let mut own = own.into_iter().peekable();
    let mut held: Option<(usize, Node)> = None;
    let release = |held: &mut Option<(usize, Node)>, inputs: &mut Vec<Node>, next: usize| {
        if let Some(text) = search_at.filter(|text| *text < next) {
            inputs.extend(held.take_if(|(at, _)| *at < text).map(|(_, node)| node));
        }
    };
    for (at, scan) in scans {
        while let Some((tag, node)) = own.next_if(|(tag, _)| tag.tag.is_some_and(|t| t <= (at, 0)))
        {
            release(&mut held, &mut inputs, tag.tag.map_or(at, |t| t.0));
            inputs.push(node);
        }
        inputs.extend(held.replace((at, fetched(scan))).map(|(_, node)| node));
    }
    for (tag, node) in own {
        release(&mut held, &mut inputs, tag.tag.map_or(usize::MAX, |t| t.0));
        inputs.push(node);
    }
    inputs.extend(held.map(|(_, node)| node));
    // The access planner collapses equivalent scans as it builds the `OR`,
    // before the sort is analysed: branches that read one scan are one scan
    // that may then give the order (measured 8.2.11, 2026-12-10, RM-1108:
    // `{$or: [{d: 0, a: 4}, {c: {$gte: 5}, d: 0}]}` sorted by `d` over `d_1`
    // is one `FETCH <- IXSCAN`, not a `SORT_MERGE`).
    let mut inputs = collapse_equivalent_scans(inputs);
    if inputs.len() == 1 {
        return inputs.pop().map(|only| (only, None, rechecked));
    }
    // `explodeForSort` only looks at a root that is the `OR` itself (or a
    // FETCH of one scan): a clause rechecked above the `OR` puts a FETCH
    // over it, so a branch whose points lead to the sort is not exploded
    // (the branches that give the sort as they are still merge, the access
    // planner's own `MERGE_SORT`) and the plan keeps the `OR` under a
    // `SORT` (measured 8.2.11, 2026-12-10, RM-1109: `{$or: [{a: 2}, {t:
    // {$in: [5, 3]}}], b: 1}` sorted by `a`).
    let fetched_above = rechecked.iter().any(|r| *r);
    if let Some(merged) = sort_of(q).and_then(|s| merge_branches(&inputs, s, q, !fetched_above)) {
        return Some((merged, None, rechecked));
    }
    Some((Node::Or(inputs), None, rechecked))
}

/// The branch of an `$or` whose own clauses hold the `$text`, with its place
/// among the branches (`None`: ahead of them all) and the clauses of `outer`
/// it leaves to test. `Some(None)`: it cannot be planned.
#[allow(clippy::option_option, clippy::type_complexity)]
fn text_branch(
    parts: &[Document],
    outer: &[Document],
    q: &Query,
    catalog: &[Arc<IndexInfo>],
) -> Option<Option<(Option<TagNode>, Node, Vec<Document>)>> {
    parts.iter().find(|p| p.contains_key("$text"))?;
    let mut all = parts.to_vec();
    all.extend(outer.iter().filter(|c| !c.contains_key("$or")).cloned());
    let access = text_access(&all, q)?;
    Some(access.ok().map(|access| {
        let Node::TextMatch { search, .. } = &access.scan else {
            unreachable!("a `$text` reads its index");
        };
        let tag = (parts.len() > 1).then(|| {
            let at = catalog.iter().position(|ix| ix.name == search.index);
            let index = at.map(|at| catalog[at].clone());
            branch_tag(
                parts,
                &[],
                &at.zip(index.as_deref()).into_iter().collect::<Vec<_>>(),
            )
        });
        // A recheck holds a logical clause with its children sorted.
        let mut sorted = parts.to_vec();
        sorted.iter_mut().for_each(sort_by_tags);
        // The clauses beside the `$or` are tested above it.
        let (mut own, left): (Vec<_>, _) = access
            .fetch_filter
            .as_deref()
            .into_iter()
            .flat_map(clauses)
            .partition(|c| parts.contains(c) || sorted.contains(c));
        // What an `$expr` derived is taken out as the filter is built.
        if own.iter().any(|c| c.contains_key("$expr")) {
            own.extend(parts.iter().filter(|c| is_expr_twin(c)).cloned());
        }
        let node = match assemble(own) {
            Some(filter) => Node::fetch(Some(Arc::new(filter)), access.scan),
            None => access.scan,
        };
        (tag, node, left)
    }))
}

/// Whether `clause` bounds `field` by a comparison (`{t: {$gte: 0}}`).
fn bounds_field(clause: &Document, field: &str) -> bool {
    matches!(clause.get(field), Some(Bson::Document(d))
        if d.keys().any(|k| matches!(k.as_str(), "$gt" | "$gte" | "$lt" | "$lte")))
}

/// One node of an `OR`'s child as `sortUsingTags` compares it: the index
/// tag the enumerator left on it (index, position in the key), its path, its
/// match type and its children.
struct TagNode {
    tag: Option<(usize, usize)>,
    path: String,
    kind: i32,
    children: Vec<TagNode>,
}

/// mongod's `tagComparison` (`index_tag.cpp`): by index (an untagged node
/// last), position in the index, path, match type, then the children one by
/// one, and the node with fewer children first.
fn tag_cmp(a: &TagNode, b: &TagNode) -> std::cmp::Ordering {
    let key = |n: &TagNode| n.tag.unwrap_or((usize::MAX, usize::MAX));
    key(a)
        .0
        .cmp(&key(b).0)
        .then(key(a).1.cmp(&key(b).1))
        .then_with(|| a.path.cmp(&b.path))
        .then(a.kind.cmp(&b.kind))
        .then_with(|| {
            a.children
                .iter()
                .zip(&b.children)
                .map(|(x, y)| tag_cmp(x, y))
                .find(|o| o.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .then(a.children.len().cmp(&b.children.len()))
}

/// The `OR` child a branch is when the access planner sorts its children:
/// the leaf of a branch of one clause, else an `AND` of its clauses and the
/// ones beside the `$or` pushed into it, its own tagged with the lowest
/// index its clauses use (`tagForSort`), or, when the pushdown made the
/// `AND` of a lone leaf, with that leaf's index at position 0
/// (`attachNode`). A clause is tagged with the index its scan reads when
/// the index holds its field (measured 8.2.11, 2026-12-10, RM-1106:
/// `{$or: [{b: {$in: [0, 1]}}, {t: 6, b: {$in: [2, 3]}}, {b: {$gte: 1},
/// c: {$lt: 0}}], b: 2}` over `b_1` reads the third branch first, the
/// first second, and so collapses no two scans).
fn branch_tag(own: &[Document], pushed: &[Document], indexes: &[(usize, &IndexInfo)]) -> TagNode {
    fn leaf(c: &Document, indexes: &[(usize, &IndexInfo)]) -> TagNode {
        let (kind, path, _) = secantus_core::clause_rank(c);
        // A `$not` is a node of its own over the predicate the index is
        // assigned to: no path, and its child's index at position 0
        // (`tagForSort`; measured 8.2.11, 2026-12-29: `{$or: [{q: 1, m:
        // {$ne: 2}}, {q: 1, m: {$gt: 5}}]}` over `q_1_m_1` reads the `$ne`'s
        // branch first).
        if let Some((_, Bson::Document(pred))) = c.iter().next() {
            if let (1, Some(inner)) = (pred.len(), pred.get("$not")) {
                let under = leaf(&doc! { path: inner.clone() }, indexes);
                return TagNode {
                    tag: under.tag.map(|(at, _)| (at, 0)),
                    path: String::new(),
                    kind,
                    children: vec![under],
                };
            }
        }
        let searches = c.contains_key("$text");
        let tag = indexes.iter().find_map(|(at, ix)| {
            ix.fields()
                .iter()
                .position(|(f, _)| if searches { *f == "_fts" } else { *f == path })
                .map(|pos| (*at, pos))
        });
        TagNode {
            tag,
            path,
            kind,
            children: Vec::new(),
        }
    }
    let mut leaves: Vec<TagNode> = own.iter().map(|c| leaf(c, indexes)).collect();
    if let ([only], true) = (leaves.as_slice(), pushed.is_empty()) {
        let _ = only;
        return leaves.pop().expect("one leaf");
    }
    let lowest = |nodes: &[TagNode]| {
        nodes
            .iter()
            .filter_map(|n| n.tag)
            .fold(None::<(usize, usize)>, |best, t| match best {
                Some(b) if b.0 <= t.0 => Some(b),
                _ => Some(t),
            })
    };
    let own_tag = lowest(&leaves);
    let pushed_leaves: Vec<TagNode> = pushed.iter().map(|c| leaf(c, indexes)).collect();
    let tag = if own.len() == 1 {
        own_tag
            .or_else(|| lowest(&pushed_leaves))
            .map(|(i, _)| (i, 0))
    } else {
        own_tag
    };
    leaves.extend(pushed_leaves);
    leaves.sort_by(tag_cmp);
    let (kind, _, _) = secantus_core::clause_rank(&doc! { "$and": [] });
    TagNode {
        tag,
        path: String::new(),
        kind,
        children: leaves,
    }
}

/// mongod's `collapseEquivalentScans`: neighbouring branches that read the
/// same index between the same bounds, the same way, are one scan, under
/// a FETCH filtering the `$or` of their filters (none when one has none).
/// mongod 8.2.11 plans `{$or: [{b: 3, a: 1}, {a: 2, b: 4}], $expr: {$gt:
/// ["$b", 4]}}` over `a_1` and `b_1` as one `IXSCAN { b: 1 }` under a
/// FETCH of `{a: {$in: [1, 2]}}` (RM-973, measured 2026-12-02).
fn collapse_equivalent_scans(inputs: Vec<Node>) -> Vec<Node> {
    fn parts(node: &Node) -> Option<(&IxScan, Option<&Document>)> {
        match node {
            Node::IxScan(ix) => Some((ix, None)),
            Node::Fetch { filter, input } => match input.as_ref() {
                Node::IxScan(ix) => Some((ix, filter.as_deref())),
                _ => None,
            },
            _ => None,
        }
    }
    fn same(a: &IxScan, b: &IxScan) -> bool {
        a.index.name == b.index.name
            && a.backward == b.backward
            && a.filter.is_none()
            && b.filter.is_none()
            && !a.no_bounds
            && !b.no_bounds
            && a.bounds == b.bounds
    }
    let mut out: Vec<Node> = Vec::with_capacity(inputs.len());
    for node in inputs {
        let merged = match (out.last().and_then(parts), parts(&node)) {
            (Some((last, kept)), Some((this, filter))) if same(last, this) => {
                let filter = match (kept, filter) {
                    // Optimised (an `$or` of equalities is an `$in`) but not
                    // sorted: the branches' filters keep their order
                    // (RM-1031, measured 8.2.11, 2026-12-05).
                    (Some(a), Some(b)) => Some(super::parsed::parsed_match_stage(
                        &doc! { "$or": [a.clone(), b.clone()] },
                    )),
                    _ => None,
                };
                let mut joined = last.clone();
                joined.built += this.built;
                // The scan kept stays under its FETCH, which loses its
                // filter when the other had none (`collapseIntoFetch->
                // filter.reset()`; measured 8.2.11, 2026-12-10, RM-1106),
                // and a bare scan stays bare.
                let fetched = matches!(out.last(), Some(Node::Fetch { .. }));
                Some(match filter {
                    Some(f) => Node::fetch(Some(Arc::new(f)), Node::IxScan(joined)),
                    None if fetched => Node::fetch(None, Node::IxScan(joined)),
                    None => Node::IxScan(joined),
                })
            }
            _ => None,
        };
        match merged {
            Some(m) => *out.last_mut().expect("a last branch") = m,
            None => out.push(node),
        }
    }
    out
}

/// The `$or`'s branches merged in the sort's order, when every branch's
/// scan gives it: mongod 8.2.11 plans `SORT_MERGE` over the branches (each
/// walked the way that gives the sort, a FETCH above one that filters) in
/// place of the `OR` and the blocking `SORT` above it.
fn merge_branches(inputs: &[Node], sort: &Document, q: &Query, may_explode: bool) -> Option<Node> {
    let mut merged = Vec::with_capacity(inputs.len());
    // `explodeForSort` caps the scans of every branch together.
    let mut scans = 0;
    for input in inputs {
        let mut input = input.clone();
        let ix = match &mut input {
            Node::IxScan(ix) => ix,
            Node::Fetch { input, .. } => match input.as_mut() {
                Node::IxScan(ix) => ix,
                _ => return None,
            },
            _ => return None,
        };
        if let Some(backward) = serves_sort(&ix.index, &ix.bounds, sort, q.collation) {
            ix.backward = backward;
            scans += 1;
            merged.push(input);
            continue;
        }
        // A branch whose points lead to the sort is exploded in place: a
        // scan per point (each under its own copy of the branch's FETCH),
        // merged with the other branches' (RM-1059, measured 8.2.11).
        if !may_explode {
            return None;
        }
        let (combos, backward) = explode_bounds(
            &ix.index,
            &ix.bounds,
            sort,
            200usize.saturating_sub(scans),
            q.collation,
        )?;
        scans += combos.len();
        for bounds in combos {
            let mut scan = input.clone();
            let ix = match &mut scan {
                Node::IxScan(ix) => ix,
                Node::Fetch { input, .. } => match input.as_mut() {
                    Node::IxScan(ix) => ix,
                    _ => unreachable!("matched above"),
                },
                _ => unreachable!("matched above"),
            };
            ix.bounds = bounds;
            ix.backward = backward;
            merged.push(scan);
        }
    }
    // Every branch's scans count, exploded or not (measured 8.2.11: 199
    // points and an equality merge; 200 and an equality sort).
    if scans > 200 {
        return None;
    }
    Some(Node::SortMerge {
        pattern: sort.clone(),
        dedup: true,
        inputs: merged,
    })
}

fn access(q: &Query, catalog: &[Arc<IndexInfo>], cluster: Option<&Arc<IndexInfo>>) -> Access {
    let always = q.canonical.len() == 1 && q.canonical.contains_key("$alwaysTrue");
    // Through `assemble`, which leaves out the twins `$expr` derives.
    let whole = || {
        (!q.canonical.is_empty() && !always)
            .then(|| assemble(clauses(q.canonical)))
            .flatten()
    };
    // Only a forward scan of the oplog has bounds, or waits.
    let oplog = |backward: bool| {
        let (min, max) = match (q.oplog, backward) {
            (OplogRead::No, _) => return None,
            (_, true) => (None, None),
            (_, false) => secantus_core::oplog_scan::ts_bounds(q.canonical),
        };
        Some(OplogScan {
            min,
            max,
            waits: !backward && q.oplog == OplogRead::Scan,
        })
    };
    let collscan = |subplan: bool, backward: bool| Access {
        scan: Node::CollScan {
            filter: whole().map(Arc::new),
            backward,
            range: None,
            oplog: oplog(backward),
        },
        fetch_filter: None,
        indexed: false,
        index: None,
        sorted: false,
        subplan,
    };
    // A clustered collection's scan, bounded by the `_id`s the query names
    // and in the direction its sort asks (or the hint's).
    let clustered = |backward: Option<bool>| {
        cluster.map(|c| {
            clustered_scan(&clauses(q.canonical), q, c, backward)
                .unwrap_or_else(|| collscan(false, backward.unwrap_or(false)))
        })
    };
    if let Hint::Natural(backward) = q.hint {
        return clustered(Some(backward)).unwrap_or_else(|| collscan(false, backward));
    }
    // A hint of the clustered key is the same scan.
    if let (Hint::Index(name), Some(c)) = (&q.hint, cluster) {
        if *name == c.name {
            return clustered(None).unwrap_or_else(|| collscan(false, false));
        }
    }
    let parts = clauses(q.canonical);
    // A `$near` is the geo index's ring search (RM-578).
    if let Some(found) = geo_near_access(&parts, q, catalog) {
        return found;
    }
    // A `$text` every document found must match: the text index and nothing
    // else.
    if let Some(Ok(found)) = text_access(&parts, q) {
        return found;
    }
    // A text index hinted for a query without a `$text` is read whole, its
    // keys neither bounded nor in any order asked for (measured 8.2.11,
    // 2026-12-29).
    if let Hint::Index(name) = &q.hint {
        if let Some(ix) = catalog
            .iter()
            .find(|ix| ix.whole_text.is_some() && ix.name == *name)
        {
            return Access {
                scan: Node::IxScan(IxScan {
                    no_bounds: q.min_max,
                    whole: !q.min_max,
                    ..IxScan::full(ix.clone())
                }),
                fetch_filter: whole().map(Arc::new),
                indexed: true,
                index: Some(ix.clone()),
                sorted: false,
                subplan: false,
            };
        }
    }
    // One that holds a `$text` whose score is read is planned whole.
    if let Some(at) = text_or(&parts) {
        if let Some(trial) = q.trial {
            if let Some(found) = tried(&parts, q, catalog, cluster, trial, whole()) {
                return found;
            }
        }
        let first = text_or_plans(&parts, at, q, catalog, cluster)
            .into_iter()
            .next();
        if let Some(found) = first {
            return found;
        }
    }
    let mut only_or = false;
    // A filter that is only an `$or` is planned branch by branch.
    if let [only] = parts.as_slice() {
        if let Ok(parsed) = only.get_array("$or") {
            // A hint is no subplanner's (`canUseSubplanning`), but the query
            // planner still builds the `OR` of the branches' scans from the
            // hinted index, the only one it is given (measured 8.2.11,
            // 2026-12-10: `{$or: [{x: 3, y: 1}, {x: 5}]}` hinted to
            // `x_1_y_1` is `FETCH <- OR <- 2 IXSCAN`).
            let hinted: Option<Vec<Arc<IndexInfo>>> = match &q.hint {
                Hint::Index(name) if !q.min_max => Some(
                    catalog
                        .iter()
                        .filter(|ix| &ix.name == name)
                        .cloned()
                        .collect(),
                ),
                _ => None,
            };
            let unhinted = q.hint == Hint::None;
            if unhinted || hinted.as_ref().is_some_and(|h| !h.is_empty()) {
                if let Some((mut scan, fetch_filter, _)) = or_access(
                    parsed,
                    &[],
                    q,
                    hinted.as_deref().unwrap_or(catalog),
                    cluster.filter(|_| unhinted),
                ) {
                    let mut sorted = matches!(scan, Node::SortMerge { .. });
                    // Branches that merged into one scan of one index take the
                    // sort from it when its bounds give the order (measured
                    // 8.2.11, 2026-12-10, RM-1108: `{$or: [{a: 0}, {a: {$lt:
                    // 6}}]}` sorted by `a` over `a_1` is one `IXSCAN`).
                    if let Some(sort) = sort_of(q) {
                        let one = match &mut scan {
                            Node::IxScan(ix) => Some(ix),
                            Node::Fetch { input, .. } => match input.as_mut() {
                                Node::IxScan(ix) => Some(ix),
                                _ => None,
                            },
                            _ => None,
                        };
                        if let Some(ix) = one {
                            if let Some(backward) =
                                serves_sort(&ix.index, &ix.bounds, sort, q.collation)
                            {
                                ix.backward = backward;
                                sorted = true;
                            }
                        }
                    }
                    // An `OR` of clustered scans returns documents: no
                    // FETCH above it (mongod 8.2.11, RM-817).
                    let indexed = !matches!(&scan, Node::Or(inputs)
                        if inputs.iter().all(|n| matches!(n, Node::CollScan { .. })));
                    return Access {
                        scan,
                        fetch_filter: fetch_filter.map(Arc::new),
                        indexed,
                        index: None,
                        sorted,
                        subplan: unhinted,
                    };
                }
                // A branch has no index: the whole `$or` is one filter.
                only_or = unhinted;
            }
        }
    }
    // Several plans could answer it: mongod tries them against each other.
    if let Some(trial) = q.trial {
        if let Some(found) = tried(&parts, q, catalog, cluster, trial, whole()) {
            return found;
        }
    }
    // With no collection to try them on, the scan between the `_id`s the
    // query names is taken over an index (a clustered collection's own
    // order costs no more than a key's).
    if q.hint == Hint::None && !only_or {
        if let Some(c) = cluster {
            if let Some(found) = clustered_scan(&parts, q, c, None).filter(bounded) {
                return found;
            }
        }
    }
    if let Some(found) = index_access(&parts, q, catalog) {
        return found;
    }
    // An `$or` beside other clauses: the branches' indexes, the rest rechecked.
    for (i, clause) in parts.iter().enumerate() {
        let Ok(branches) = clause.get_array("$or") else {
            continue;
        };
        if parts.len() > 1 && !each_names_an_index(branches, catalog) {
            continue;
        }
        if super::parsed::out_of_time() {
            break;
        }
        let mut rest: Vec<Document> = parts
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(_, c)| c.clone())
            .collect();
        if let Some((scan, recheck, kept)) = or_access(branches, &rest, q, catalog, cluster) {
            let mut kept = kept.into_iter();
            rest.retain(|_| kept.next().unwrap_or(true));
            sort_untagged(&mut rest);
            rest.extend(recheck);
            let sorted = matches!(scan, Node::SortMerge { .. });
            return Access {
                scan,
                fetch_filter: assemble(rest).map(Arc::new),
                indexed: true,
                index: None,
                sorted,
                subplan: false,
            };
        }
    }
    // No predicate has an index: one that returns the sort order still helps.
    if let Some(found) = sort_provider(q, catalog, whole(), only_or) {
        return found;
    }
    if !only_or {
        if let Some(found) = clustered(None) {
            return found;
        }
    }
    // An aggregate front mongod runs in SBE scans an `$or` a branch of
    // which has no index with no SUBPLAN above it (measured 8.2.11,
    // 2026-11-29, RM-071); `find` keeps the SUBPLAN.
    collscan(only_or && !q.sbe, false)
}

/// mongod's plan of a `$near` / `$nearSphere`: the ring search of a geo
/// index whose leading field the predicate names, GEO_NEAR_2D or
/// GEO_NEAR_2DSPHERE, the query's other clauses a FETCH's filter above it
/// (measured 8.2.11: `FETCH {z: {$eq: 1}} <- GEO_NEAR_2D`). The stage
/// returns documents, so there is no FETCH without them. A `2d` index is
/// preferred to a `2dsphere` one, as the order's search prefers it
/// (`geo::check_near_hint` has the same compatibility rule); a hint
/// restricts the choice to the index it names.
fn geo_near_access(parts: &[Document], q: &Query, catalog: &[Arc<IndexInfo>]) -> Option<Access> {
    let near_clause = |c: &Document| {
        c.len() == 1
            && c.values().next().is_some_and(|v| {
                matches!(v, Bson::Document(d) if ["$near", "$nearSphere", "$geoNear"]
                    .iter()
                    .any(|op| d.contains_key(op)))
            })
    };
    let at = parts.iter().position(near_clause)?;
    let found = crate::near::find_near(&parts[at]).ok()??;
    let leaves = leaves_of(parts);
    #[allow(clippy::type_complexity)]
    let mut candidates: Vec<NearUse> = catalog
        .iter()
        .filter(|ix| match &q.hint {
            Hint::Index(name) => &ix.name == name,
            _ => true,
        })
        .filter_map(|ix| {
            let geo = ix.geo.as_ref().filter(|g| g.geo_field() == found.field)?;
            let sphere = geo.is_sphere();
            if if sphere {
                !found.near.spherical
            } else {
                found.near.geojson
            } {
                return None;
            }
            // The fields before the geo one are bounded by the query's
            // predicates, and so are those after it that the stage's scans
            // can decide: the near stage reads them as its bounds.
            let collated = collation_differs(ix, q.collation);
            let mut absorbed: BTreeSet<usize> = BTreeSet::new();
            let mut tagged: BTreeSet<usize> = BTreeSet::new();
            let mut bounds: Vec<Vec<Interval>> = Vec::new();
            for (pos, (field, _)) in ix.fields().into_iter().enumerate() {
                if pos == geo.geo_at {
                    bounds.push(vec![Interval::all()]);
                    continue;
                }
                let multikey = !ix.multikey_paths[pos].is_empty();
                let mut list: Option<Vec<Interval>> = None;
                let ctx = Ctx {
                    multikey: !ix.multikey_paths[pos].is_empty(),
                    sparse: ix.sparse,
                    collated,
                    plain_strings: ix.collation.is_none(),
                    keys_only: q.keys_only
                        && super::bounds::keys_decide_null(
                            field,
                            !ix.multikey_paths[pos].is_empty(),
                        ),
                };
                let mut bounded = false;
                for leaf in leaves.iter().filter(|l| l.path == field && !l.derived) {
                    // A multikey field takes the bounds of ONE predicate:
                    // two may be met by different elements of an array, so
                    // the rest stay on the FETCH.
                    if multikey && list.is_some() {
                        continue;
                    }
                    // Nor does a negation bound one (hinted, with a field
                    // ahead of the geo one, mongod scans the whole index:
                    // `near_refusal`, RM-785).
                    if is_negation(&leaf.pred) {
                        continue;
                    }
                    if let Some((part, tight)) = leaf_bounds(&leaf.pred, ctx) {
                        list = Some(match list {
                            Some(have) => intersect(&have, &part),
                            None => part,
                        });
                        bounded = true;
                        tagged.insert(leaf.clause);
                        // A `2d` ring's IXSCAN rechecks an inexact one on
                        // its keys; a `2dsphere` search has no such filter,
                        // so mongod leaves it to the FETCH above the stage
                        // (measured 8.2.11, RM-1092). Nor has a `2d` index
                        // some document has several entries in.
                        let decided = if sphere {
                            tight == Tight::Exact
                        } else {
                            tight != Tight::FetchFilter && !ix.is_multikey()
                        };
                        if decided {
                            absorbed.insert(leaf.clause);
                        }
                    }
                }
                if !bounded && pos < geo.geo_at {
                    return None;
                }
                bounds.push(list.unwrap_or_else(|| vec![Interval::all()]));
            }
            Some((ix, sphere, absorbed, tagged, bounds))
        })
        .collect();
    candidates.sort_by_key(|(_, sphere, ..)| *sphere);
    let (index, sphere, absorbed, tagged, bounds) = candidates.into_iter().next()?;
    let mut rest: Vec<(usize, Document)> = parts
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != at && !absorbed.contains(i))
        .map(|(i, c)| (i, c.clone()))
        .collect();
    sort_tagged(&mut rest, index, &tagged);
    let rest: Vec<Document> = rest.into_iter().map(|(_, c)| c).collect();
    let fetch_filter = if rest.is_empty() {
        None
    } else {
        assemble(rest).map(Arc::new)
    };
    // A `2d` ring scans every key of the other fields and filters them by
    // the predicates the index decides (a `2dsphere` ring bounds them).
    let scan_filter = if sphere {
        None
    } else {
        assemble(absorbed.iter().map(|i| parts[*i].clone()).collect())
    };
    Some(Access {
        scan: Node::GeoNear {
            index: index.clone(),
            sphere,
            clause: parts[at].clone(),
            scan_filter,
            bounds,
        },
        indexed: fetch_filter.is_some(),
        fetch_filter,
        index: None,
        sorted: false,
        subplan: false,
    })
}

/// The access of a `$text` among the clauses: a scan of each term's keys,
/// backward, put together by an OR under a FETCH, or by a TEXT_OR when the
/// score is asked for, and what is left to look for in a TEXT_MATCH (mongod
/// 8.2.11, 2026-12-29). `Err`: why the planner has none.
fn text_access(parts: &[Document], q: &Query) -> Option<Result<Access, &'static str>> {
    let found = match crate::text::access(parts, q.implies)? {
        Ok(found) => found,
        Err(why) => return Some(Err(why)),
    };
    let terms: Vec<String> = secantus_core::fts::Clause::read(&found.argument)?
        .query
        .index_terms
        .iter()
        .cloned()
        .collect();
    let filter = assemble(found.on_keys.clone());
    let mut scans: Vec<Node> = terms
        .into_iter()
        .map(|term| {
            Node::IxScan(IxScan {
                index: Arc::new(IndexInfo {
                    name: found.name.clone(),
                    key: found.key.clone(),
                    unique: found.unique,
                    sparse: found.sparse,
                    partial: found.partial.clone(),
                    multikey_paths: Vec::new(),
                    version: 2,
                    collation: None,
                    plain: false,
                    geo: None,
                    wildcard: None,
                    text: Some(Arc::new(super::node::TextKeys {
                        argument: found.argument.clone(),
                        term,
                        prefix: found.prefix.clone(),
                    })),
                    whole_text: None,
                    text_multikey: found.multikey,
                    several_points: false,
                    clustered: None,
                }),
                bounds: Vec::new(),
                backward: true,
                filter: filter.clone(),
                no_bounds: true,
                whole: false,
                built: 1,
            })
        })
        .collect();
    let input = if scans.is_empty() {
        Node::fetch(None, Node::Eof("predicateEvalsToFalse"))
    } else if found.scored {
        Node::TextOr(scans)
    } else if scans.len() == 1 {
        Node::fetch(None, scans.swap_remove(0))
    } else {
        Node::fetch(None, Node::Or(scans))
    };
    let mut rest = found.rest;
    sort_untagged(&mut rest);
    let fetch_filter = assemble(rest);
    Some(Ok(Access {
        scan: Node::TextMatch {
            search: Arc::new(super::node::TextSearch {
                index: found.name,
                prefix: crate::text::shown_prefix(&found.argument, &found.prefix),
                argument: found.argument,
            }),
            input: Box::new(input),
        },
        indexed: fetch_filter.is_some(),
        fetch_filter: fetch_filter.map(Arc::new),
        index: None,
        sorted: false,
        subplan: false,
    }))
}

/// Why mongod's planner has no plan for a query with a `$text`, when `plan`,
/// ours, reads no text index: the `$text` cannot read one, or another branch
/// of its `$or` has no index.
pub(crate) fn text_refusal(q: &Query, plan: &Node) -> Option<&'static str> {
    fn searches(node: &Node) -> bool {
        match node {
            Node::TextMatch { .. } => true,
            Node::Fetch { input, .. }
            | Node::Sort { input, .. }
            | Node::Projection { input, .. }
            | Node::Skip(_, input)
            | Node::Limit(_, input)
            | Node::ReturnKey(input)
            | Node::SortKeyGenerator(input)
            | Node::Subplan(input)
            | Node::Count(input)
            | Node::Update(input)
            | Node::Delete { input, .. } => searches(input),
            Node::Or(inputs) | Node::SortMerge { inputs, .. } | Node::AndSorted(inputs) => {
                inputs.iter().any(searches)
            }
            // A filter no document passes is not planned.
            Node::Eof(_) => true,
            _ => false,
        }
    }
    fn why(filter: &Document, beside: &[Document], q: &Query) -> Option<&'static str> {
        let mut parts = clauses(filter);
        parts.extend(beside.iter().cloned());
        if let Some(access) = text_access(&parts, q) {
            return access.err();
        }
        parts.iter().enumerate().find_map(|(at, part)| {
            let branches = part.get_array("$or").ok()?;
            let mut beside = parts.clone();
            beside.remove(at);
            branches
                .iter()
                .filter_map(Bson::as_document)
                .find_map(|branch| why(branch, &beside, q))
        })
    }
    if !crate::text::holds(q.canonical) || searches(plan) {
        return None;
    }
    Some(why(q.canonical, &[], q).unwrap_or_else(|| {
        if crate::text::is_or_branch(q.canonical) {
            crate::text::OR_NOT_INDEXED
        } else {
            crate::text::NO_SOLUTIONS
        }
    }))
}

/// An index a `$near` can read: whether it is a `2dsphere` one, the clauses
/// its scans decide, those it was assigned, and the bounds of its fields.
type NearUse<'a> = (
    &'a Arc<IndexInfo>,
    bool,
    BTreeSet<usize>,
    BTreeSet<usize>,
    Vec<Vec<Interval>>,
);

/// Why mongod's planner finds no GEO_NEAR plan for a `$near`, which it
/// words two ways (measured 8.2.11, 2026-11-24).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NearRefusal {
    /// "unable to find index for $geoNear query": no index of the
    /// collection is relevant to the query, since none has a predicate on
    /// its leading field (or the one with a geo field leading is the wrong
    /// kind).
    NoIndex,
    /// "No query solutions": an index is relevant, but no predicate can be
    /// assigned to its leading field to bound the scan (`$ne`, `$nin`,
    /// `$not`, `$nor` or an `$or`, a predicate on a path it keys that
    /// cannot bound it).
    NoSolutions,
}

impl NearRefusal {
    /// The reason mongod gives.
    pub(crate) fn message(self) -> &'static str {
        match self {
            NearRefusal::NoIndex => "unable to find index for $geoNear query",
            NearRefusal::NoSolutions => "No query solutions",
        }
    }
}

/// Whether a predicate of the query is one mongod's planner counts as
/// relevant to an index keying its path: the operators it never tags an
/// index for are `$size`, the bit tests and an object-form `$elemMatch`.
fn near_relevant(pred: &Document) -> bool {
    let Some(op) = pred.keys().next() else {
        return false;
    };
    match op.as_str() {
        "$size" | "$bitsAllSet" | "$bitsAllClear" | "$bitsAnySet" | "$bitsAnyClear" | "$where"
        | "$text" => false,
        "$elemMatch" => pred
            .get_document("$elemMatch")
            .is_ok_and(|inner| inner.keys().any(|k| k.starts_with('$'))),
        _ => true,
    }
}

/// Whether anything under `clause` is a predicate relevant to `path`.
fn near_mentions(clause: &Bson, path: &str) -> bool {
    match clause {
        Bson::Document(d) => d.iter().any(|(k, v)| {
            if k == path {
                return match v {
                    Bson::Document(pred)
                        if pred.keys().next().is_some_and(|o| o.starts_with('$')) =>
                    {
                        pred.iter().any(|(op, arg)| {
                            let one = doc! { op.clone(): arg.clone() };
                            near_relevant(&one)
                        })
                    }
                    _ => true,
                };
            }
            near_mentions(v, path)
        }),
        Bson::Array(list) => list.iter().any(|c| near_mentions(c, path)),
        _ => false,
    }
}

/// mongod's refusal of a `$near` (or `$geoNear`) on `found`'s field when no
/// index can plan it, or `None` when one can. A geo index whose geo field
/// does not lead is relevant only when a predicate of the query bounds its
/// LEADING field (the fields between are free; measured over
/// `{z: 1, t: 1, pts: "2dsphere"}`, where `z` alone plans and `t` alone
/// does not); when only negations, an `$or` or the like touch it, mongod
/// reports [`NearRefusal::NoSolutions`], and a hint overrides all of it
/// (the caller's affair).
pub(crate) fn near_refusal(
    canonical: &Document,
    field: &str,
    near: &secantus_core::geoshape::Near,
    catalog: &[Arc<IndexInfo>],
    implies: &dyn Fn(&Document) -> bool,
    collation: Option<&Collation>,
) -> Option<NearRefusal> {
    let parts = clauses(canonical);
    // A query that matches nothing by its form (`$in: []`) is planned as
    // EOF, whatever its indexes.
    if parts.iter().any(|c| c.contains_key("$alwaysFalse")) {
        return None;
    }
    let leaves = leaves_of(&parts);
    let mut refusal = NearRefusal::NoIndex;
    let mut any = false;
    for ix in catalog {
        let Some(geo) = ix.geo.as_ref().filter(|g| g.geo_field() == field) else {
            continue;
        };
        if if geo.is_sphere() {
            !near.spherical
        } else {
            near.geojson
        } {
            continue;
        }
        any = true;
        if ix.partial.as_ref().is_some_and(|p| !implies(p)) {
            continue;
        }
        if geo.geo_at == 0 {
            return None;
        }
        let lead = ix.fields()[0].0;
        let ctx = Ctx {
            multikey: !ix.multikey_paths[0].is_empty(),
            sparse: ix.sparse,
            collated: collation_differs(ix, collation),
            plain_strings: ix.collation.is_none(),
            keys_only: false,
        };
        let mut relevant = false;
        for leaf in leaves.iter().filter(|l| l.path == lead && !l.derived) {
            // A sparse index is never read for what `$expr` derives.
            if ix.sparse
                && leaf
                    .pred
                    .keys()
                    .next()
                    .is_some_and(|k| k.starts_with("$_internalExpr"))
            {
                continue;
            }
            let negated = leaf.pred.keys().next().is_some_and(|k| k == "$not");
            if !negated && leaf_bounds(&leaf.pred, ctx).is_some() {
                return None;
            }
            relevant |= near_relevant(&leaf.pred);
        }
        // An `$or` or `$nor` over the leading field is relevant to the
        // index, though it bounds nothing.
        relevant |= parts.iter().any(|c| {
            c.keys().next().is_some_and(|k| k == "$or" || k == "$nor")
                && near_mentions(&Bson::Document(c.clone()), lead)
        });
        if relevant {
            refusal = NearRefusal::NoSolutions;
        }
    }
    any.then_some(refusal)
}

/// Why mongod will not plan a read under a hint to a wildcard index
/// (measured 8.2.11, 2026-11-24).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WildcardRefusal {
    /// "$hint: refusing to build whole-index solution, because it's a
    /// wildcard index": no predicate bounds a path the index keys, and
    /// the query names exactly one path the index could be expanded to.
    WholeIndex,
    /// "No query solutions": no plan, and none or several expanded entries.
    NoSolutions,
}

impl WildcardRefusal {
    /// The reason mongod gives.
    pub(crate) fn message(self) -> &'static str {
        match self {
            WildcardRefusal::WholeIndex => {
                "$hint: refusing to build whole-index solution, because it's a wildcard index"
            }
            WildcardRefusal::NoSolutions => "No query solutions",
        }
    }
}

/// The paths a query names, as mongod's planner collects them to expand a
/// wildcard index (`QueryPlannerIXSelect::getFields`): every path under
/// `$and`, `$or` and `$not`, an `$elemMatch`'s sub-paths beside its own;
/// not `$size` or the bit tests, which name none.
fn query_paths(node: &Document, prefix: &str, out: &mut BTreeSet<String>) {
    for (key, value) in node {
        if key.starts_with('$') {
            match value {
                Bson::Array(items) => items
                    .iter()
                    .filter_map(Bson::as_document)
                    .for_each(|d| query_paths(d, prefix, out)),
                Bson::Document(d) => query_paths(d, prefix, out),
                _ => {}
            }
            continue;
        }
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        let Bson::Document(pred) = value else {
            out.insert(path);
            continue;
        };
        let names = |op: &str| {
            !matches!(
                op,
                "$size" | "$bitsAllSet" | "$bitsAllClear" | "$bitsAnySet" | "$bitsAnyClear"
            )
        };
        let mut named = false;
        for (op, arg) in pred {
            match (op.as_str(), arg) {
                ("$not", Bson::Document(inner)) => {
                    let mut one = Document::new();
                    one.insert(key.clone(), Bson::Document(inner.clone()));
                    query_paths(&one, prefix, out);
                }
                ("$elemMatch", Bson::Document(inner)) => {
                    if inner.keys().any(|k| k.starts_with('$')) {
                        named = true;
                    } else {
                        query_paths(inner, &path, out);
                    }
                }
                (op, _) => named |= names(op),
            }
        }
        if named {
            out.insert(path);
        }
    }
}

/// mongod's refusal of a read hinted to the wildcard index `name` when no
/// predicate of the query bounds a path it keys (the planner expands such
/// an index into one entry per path the query names, and builds no
/// whole-index scan of one), or `None` when the read is planned. Whether it
/// words the refusal as the whole-index one or as "No query solutions"
/// depends on how many entries the expansion left it.
pub(crate) fn wildcard_hint_refusal(
    canonical: &Document,
    name: &str,
    catalog: &[Arc<IndexInfo>],
    implies: &dyn Fn(&Document) -> bool,
) -> Option<WildcardRefusal> {
    let index = catalog
        .iter()
        .find(|ix| ix.name == name && ix.is_wildcard_base())?;
    let wild = index.wildcard.as_ref()?;
    // A query that matches nothing by its form is planned as EOF.
    if clauses(canonical)
        .iter()
        .any(|c| c.contains_key("$alwaysFalse"))
    {
        return None;
    }
    let unmet = index.partial.as_ref().is_some_and(|p| !implies(p));
    if !unmet && hinted_scan_exists(canonical, name, catalog, implies) {
        return None;
    }
    // The entries the planner expands the index to (`expandWildcardIndexEntry`):
    // one per path the query names that the projection keeps, and for an index
    // with fields ahead of its wildcard field, the entry that names no path
    // where the query names one of those fields.
    let mut paths = BTreeSet::new();
    query_paths(canonical, "", &mut paths);
    let mut entries = paths.iter().filter(|p| wild.projection.covers(p)).count();
    let prefix_named = index
        .key
        .keys()
        .take_while(|f| !is_wildcard_field(f))
        .any(|f| paths.contains(f.as_str()));
    entries += usize::from(prefix_named);
    Some(if entries == 1 {
        WildcardRefusal::WholeIndex
    } else {
        WildcardRefusal::NoSolutions
    })
}

/// Whether the planner builds a scan of the hinted wildcard index `name` for
/// the query, as `QueryPlanner::plan` does before it falls back to (and, for
/// a wildcard index, refuses) a whole-index scan: the plan this planner
/// makes under the hint reads a bounded scan of one of its entries.
fn hinted_scan_exists(
    canonical: &Document,
    name: &str,
    catalog: &[Arc<IndexInfo>],
    implies: &dyn Fn(&Document) -> bool,
) -> bool {
    fn bounded(node: &Node, name: &str) -> bool {
        match node {
            Node::IxScan(scan) => scan.index.name == name && !scan.whole,
            Node::Fetch { input, .. }
            | Node::Skip(_, input)
            | Node::Limit(_, input)
            | Node::Projection { input, .. }
            | Node::Sort { input, .. }
            | Node::TextMatch { input, .. }
            | Node::SortKeyGenerator(input)
            | Node::Subplan(input) => bounded(input, name),
            Node::Or(inputs)
            | Node::TextOr(inputs)
            | Node::AndSorted(inputs)
            | Node::SortMerge { inputs, .. } => {
                !inputs.is_empty() && inputs.iter().all(|n| bounded(n, name))
            }
            _ => false,
        }
    }
    let q = Query {
        canonical,
        sort: None,
        projection: None,
        skip: 0,
        limit: 0,
        spent: false,
        hint: Hint::Index(name.to_string()),
        collation: None,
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
        implies,
        oplog: OplogRead::No,
        sbe: false,
        trial: None,
    };
    // A plan made to learn this is no part of the operation's planning: its
    // interrupt checks are counted for the plan it runs.
    let kept = (
        CHECKED.with(std::cell::Cell::get),
        MULTI.with(std::cell::Cell::get),
        ENUMERATED.with(std::cell::Cell::get),
        CACHE_SERVED.with(std::cell::Cell::get),
    );
    let node = find_plan(&q, catalog);
    CHECKED.with(|c| c.set(kept.0));
    MULTI.with(|c| c.set(kept.1));
    ENUMERATED.with(|c| c.set(kept.2));
    CACHE_SERVED.with(|c| c.set(kept.3));
    bounded(&node, name)
}

/// The walks of whole indexes that return the documents in the sort order,
/// each one checked against the query, in catalog order.
fn sort_walks(
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    filter: Option<Document>,
    subplan: bool,
) -> Vec<Access> {
    let Some(sort) = sort_of(q) else {
        return Vec::new();
    };
    let filter = filter.map(Arc::new);
    let full = |ix: &Arc<IndexInfo>| vec![vec![Interval::all()]; ix.key.len()];
    catalog
        .iter()
        .filter_map(|ix| {
            let usable = eligible(ix, q) && ix.geo.is_none() && !ix.sparse;
            let backward = usable
                .then(|| serves_sort(ix, &full(ix), sort, q.collation))
                .flatten()?;
            Some(Access {
                scan: Node::IxScan(IxScan {
                    backward,
                    whole: true,
                    ..IxScan::full(ix.clone())
                }),
                fetch_filter: filter.clone(),
                indexed: true,
                index: Some(ix.clone()),
                sorted: true,
                subplan,
            })
        })
        .collect()
}

/// The first walk of a whole index that returns the sort order.
fn sort_provider(
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    filter: Option<Document>,
    subplan: bool,
) -> Option<Access> {
    sort_walks(q, catalog, filter, subplan).into_iter().next()
}

/// The plans mongod tries for a conjunction, in the order it lists them:
/// one per index a predicate bounds, and when none of those returns the
/// sort, a walk of every index that does. Each with its standing in the
/// fixed preference; a walk has none.
///
/// A hint leaves only the hinted index's plans: its scans and their
/// intersection, never a walk for the sort or another index (measured
/// 8.2.1: `{s: {$gte: "a", $lte: "b"}}` hinted to a multikey `s_1` is
/// still two plans, `["", "b"]` winning over `["a", {})`).
fn candidates(
    parts: &[Document],
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    cluster: Option<&Arc<IndexInfo>>,
    filter: Option<Document>,
) -> Vec<(Access, Option<Preference>)> {
    if let Some(at) = text_or(parts) {
        let found = text_or_plans(parts, at, q, catalog, cluster);
        return found.into_iter().map(|access| (access, None)).collect();
    }
    let mut out = index_plans(parts, q, catalog, filter);
    // A clustered collection's scan is one more plan to try where it is
    // bounded by an `_id` the query names, or where it returns the sort
    // (`collscanIsBounded`; measured 8.2.11, 2026-11-26).
    if let Some(c) = cluster.filter(|_| {
        q.hint == Hint::None && !q.min_max && !parts.iter().any(|p| p.contains_key("$or"))
    }) {
        if let Some(scan) = clustered_scan(parts, q, c, None) {
            if bounded(&scan) || (scan.sorted && !out.is_empty()) {
                out.push((scan, None));
            }
        }
    }
    out
}

/// The indexes a branch's scans read, each with its place in the catalog:
/// an `AND_SORTED`'s several.
fn indexes_read<'a>(
    scan: &'a Node,
    index: Option<&'a Arc<IndexInfo>>,
    catalog: &[Arc<IndexInfo>],
) -> Vec<(usize, &'a IndexInfo)> {
    let read: Vec<&Arc<IndexInfo>> = match (index, scan) {
        (Some(ix), _) => vec![ix],
        (None, Node::AndSorted(scans)) => scans
            .iter()
            .filter_map(|s| match s {
                Node::IxScan(ix) => Some(&ix.index),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    read.into_iter()
        .filter_map(|ix| {
            let at = catalog.iter().position(|c| Arc::ptr_eq(c, ix))?;
            Some((at, ix.as_ref()))
        })
        .collect()
}

/// An `AND_SORTED`'s recheck: the clauses its scans were assigned first, in
/// the order of the scans, then the rest in the canonical order (measured
/// 8.2.11, 2026-12-01: `{$or: [{a: 1}, {b: 2}], e: 3, f: 4}` over the four
/// fields' indexes rechecks `e`, `f`, then the `$or` above `AND_SORTED(e_1,
/// f_1)`; 2026-12-29: `{m: 1, n: 1}` rechecks `n`, `m` above `AND_SORTED(n_1,
/// m_1)`).
fn own_first(parts: &[Document], own: &BTreeSet<usize>, scans: &[Node]) -> Vec<Document> {
    let read_by = |clause: &Document| {
        let path = secantus_core::clause_rank(clause).1;
        scans.iter().position(
            |s| matches!(s, Node::IxScan(ix) if ix.index.fields().iter().any(|(f, _)| *f == path)),
        )
    };
    let (mut first, rest): (Vec<_>, Vec<_>) = parts
        .iter()
        .cloned()
        .enumerate()
        .partition(|(i, _)| own.contains(i));
    first.sort_by_key(|(_, c)| read_by(c).unwrap_or(usize::MAX));
    first.extend(rest);
    first.into_iter().map(|(_, c)| c).collect()
}

fn index_plans(
    parts: &[Document],
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    filter: Option<Document>,
) -> Vec<(Access, Option<Preference>)> {
    // A `count`'s read (`keys_only`) has its candidates tried only where a
    // trial is to hand: the counted read of a contested `count` (RM-363).
    if q.min_max || (q.keys_only && q.trial.is_none()) || q.wanted.is_some() {
        return Vec::new();
    }
    let hinted = match &q.hint {
        Hint::None => None,
        Hint::Index(name) => match catalog.iter().find(|ix| &ix.name == name) {
            Some(index) => Some(index),
            None => return Vec::new(),
        },
        Hint::Natural(_) => return Vec::new(),
    };
    let leaves = leaves_of(parts);
    // An index whose leading field holds arrays takes the bounds of one
    // predicate on it, and mongod tries one plan per predicate (measured
    // 8.2.11: `{t: {$gt: 3, $lt: 9}}` over a multikey `t_1` is two plans,
    // `[-inf, 9)` and `(3, inf]`, in the order of the parsed query).
    let mut uses: Vec<IndexUse> = Vec::new();
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    let found = match hinted {
        Some(index) => uses_of(index, &leaves, parts, q)
            .into_iter()
            .filter(|u| u.leads)
            .collect(),
        None => candidate_uses(&leaves, parts, q, catalog),
    };
    for u in found {
        let index = u.index.clone();
        // The enumerator sees a wildcard entry without its `$_path` slot
        // (`{x: 1, y: 1}`, not `{$_path: 1, x: 1, y: 1}`): its lead is the
        // first field that is a field (RM-1121).
        let lead_at = usize::from(
            index.wildcard.is_some() && index.fields().first().is_some_and(|f| f.0 == "$_path"),
        );
        let lead = index.fields()[lead_at].0.to_string();
        let ctx_multikey = !index.multikey_paths[lead_at].is_empty();
        let on_lead: Vec<usize> = leaves
            .iter()
            .enumerate()
            .filter(|(_, l)| l.path == lead && !l.derived)
            .map(|(i, _)| i)
            .collect();
        if !ctx_multikey || on_lead.len() < 2 {
            uses.push(u);
            continue;
        }
        let start = uses.len();
        for &chosen in &on_lead {
            let kept: Vec<Leaf> = leaves
                .iter()
                .enumerate()
                .filter(|(i, l)| *i == chosen || l.path != lead || l.derived)
                .map(|(_, l)| l.clone())
                .collect();
            let one = use_index(&index, &kept, parts, q);
            if one.leads {
                uses.push(one);
            }
        }
        if uses.len() - start > 1 {
            groups.push(start..uses.len());
        }
    }
    let covered: Vec<BTreeSet<usize>> = uses.iter().map(|u| u.covered.clone()).collect();
    // What a hashed index decides is nothing outright (its bounds are the
    // hashes, rechecked on the document); it is intersected with the index of
    // another predicate all the same (measured 8.2.11, 2026-11-23), by the
    // predicates it was tagged with.
    let tagged: Vec<BTreeSet<usize>> = uses.iter().map(|u| u.tagged.clone()).collect();
    let mut out: Vec<(Access, Option<Preference>)> = uses
        .into_iter()
        .map(|u| {
            let standing = preference(&u, parts, q);
            (access_of(u, parts, q), Some(standing))
        })
        .collect();
    if out.is_empty() {
        if hinted.is_some() {
            return out;
        }
        // No predicate has an index: the walks that return the sort are
        // the candidates, unless an `$or` is planned on its own.
        if !parts.iter().any(|p| p.contains_key("$or")) {
            return sort_walks(q, catalog, filter, false)
                .into_iter()
                .map(|w| (w, None))
                .collect();
        }
        // An `$or` beside other clauses is still read branch by branch,
        // below.
        // With a sort, a rooted `$or` whose branch has no index tags to build
        // the `OR` from is planned whole (RM-1108): its `OR` is one of the
        // plans, beside the walks that return the sort.
        if parts.len() == 1 && q.sort.is_none() {
            return out;
        }
    }
    // Two scans that each return documents in RecordId order (every field
    // a point, the index holding a document once) are also intersected,
    // pair by pair in catalog order, unless one index already decides every
    // predicate the two do (measured 8.2.11: `{a: 1, b: 1}` over `a_1` and
    // `b_1` adds `AND_SORTED`; with `a_1_b_1` beside them it does not).
    let in_order = |a: &Access| match &a.scan {
        Node::IxScan(ix) => {
            // `IndexScanNode::sortedByDiskLoc`: one key, multikey or not
            // (measured 8.2.11: `{a: 4, t: 2}` over `a_1` and a multikey
            // `t_1` adds `AND_SORTED`).
            // ($** indexes are prohibited from AND_SORTED and AND_HASH,
            // `buildIndexedAnd`; measured 8.2.11, 2026-12-10: `{x: 3, y:
            // 1}` over `$**` and `y_1` lists no AND_SORTED.)
            ix.filter.is_none()
                && ix.index.wildcard.is_none()
                && ix
                    .bounds
                    .iter()
                    .all(|list| matches!(list.as_slice(), [one] if one.is_point()))
        }
        _ => false,
    };
    let singles = out.len();
    // The point scans one index makes of several predicates on its arrays
    // are intersected all together (measured 8.2.11: `{t: {$all: [3, 4,
    // 5]}}` adds one AND_SORTED of three scans of `t_1`).
    let points = |a: &Access| match &a.scan {
        Node::IxScan(ix) => {
            ix.filter.is_none()
                && ix.index.wildcard.is_none()
                && ix
                    .bounds
                    .iter()
                    .all(|list| matches!(list.as_slice(), [one] if one.is_point()))
        }
        _ => false,
    };
    // A front SBE runs is planned with no index intersection (measured
    // 8.2.11, 2026-11-08: `{t: {$all: [1, 2]}, a: {$lt: 50}}` behind a
    // `$group`, `t_1` multikey, tries the two `t_1` scans and `a_1`).
    let intersect = !q.sbe;
    for group in groups.iter().filter(|_| intersect) {
        if !group.clone().all(|at| points(&out[at].0)) {
            continue;
        }
        let scans: Vec<Node> = group.clone().map(|at| out[at].0.scan.clone()).collect();
        let own: BTreeSet<usize> = group.clone().flat_map(|at| tagged[at].clone()).collect();
        out.push((
            Access {
                fetch_filter: assemble(own_first(parts, &own, &scans)).map(Arc::new),
                scan: Node::AndSorted(scans),
                indexed: true,
                index: None,
                sorted: false,
                subplan: false,
            },
            None,
        ));
    }
    if hinted.is_some() {
        // A hinted wildcard index is one plan per path it serves, which
        // the enumerator offers (and counts) as several.
        if out.len() > 1 {
            MULTI.with(|m| m.set(true));
        }
        return out;
    }
    for x in (0..singles).filter(|_| intersect) {
        for y in x + 1..singles {
            if !in_order(&out[x].0) || !in_order(&out[y].0) {
                continue;
            }
            // Two scans of one index are intersected only all together,
            // above (an `$all` over a multikey index).
            let same = match (&out[x].0.index, &out[y].0.index) {
                // (A wildcard index's entries for two paths are one index.)
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.name == b.name,
                _ => false,
            };
            if same {
                continue;
            }
            // A hashed index decides nothing outright, so the predicates it
            // was tagged with stand in for the ones it decides, for every
            // index (measured 8.2.11, 2026-11-23: `{a: 3, b: 0}` over
            // `a_1`, `b_1` and `{b: 1, a: "hashed"}` adds no AND_SORTED).
            let decided = if out
                .iter()
                .any(|(a, _)| a.index.as_ref().is_some_and(|ix| ix.has_hashed()))
            {
                &tagged
            } else {
                &covered
            };
            let both: BTreeSet<usize> = decided[x].union(&decided[y]).copied().collect();
            if decided.iter().any(|c| c.is_superset(&both)) {
                continue;
            }
            let scans = vec![out[x].0.scan.clone(), out[y].0.scan.clone()];
            let own: BTreeSet<usize> = tagged[x].union(&tagged[y]).copied().collect();
            out.push((
                Access {
                    fetch_filter: assemble(own_first(parts, &own, &scans)).map(Arc::new),
                    scan: Node::AndSorted(scans),
                    indexed: true,
                    index: None,
                    sorted: false,
                    subplan: false,
                },
                None,
            ));
        }
    }
    // The pairs the enumerator offers are the ones mongod builds: its
    // `enumerateAndIntersect` compounds a second predicate into an index
    // only where the index is not multikey, so `{b: 2, a: 0, t: 4}` over
    // `a_1` and a multikey `b_1_t_1` scans `b_1_t_1` over `b` alone, which
    // no `AND_SORTED` can take (measured 8.2.11, 2026-12-09, RM-1106).
    if intersect && hinted.is_none() && !parts.iter().any(|p| p.contains_key("$or")) {
        retain_enumerated_intersections(&mut out, parts, catalog, q);
    }
    // An `$or` beside other clauses is also read branch by branch, the
    // other clauses pushed down into each branch and rechecked above the
    // `OR`, and mongod tries that plan against the others (measured 8.2.11:
    // `{$or: [{a: 3, b: 2}, {c: 5}, {d: 1, b: 3}], d: {$ne: 5}}` keeps the
    // branches' `a_1_b_1`, `d_1_b_1` and `c_1` over `d_1_b_1` alone).
    // mongod offers every combination of the branches' indexes
    // (`or_variants`).
    // Each `$or` of several is read so in turn, the others rechecked as any
    // clause beside it (measured 8.2.11, 2026-12-01: `{$and: [{$or: [{a:
    // 1}, {b: 2}]}, {$or: [{c: 3}, {d: 4}]}]}` over the four fields' indexes
    // tries a plan per `$or`, and never reads both in one).
    // They come before the plans of one index (`PlanEnumerator` lists an
    // `AND`'s subnodes first), so they win a tie (measured 8.2.11: `{$or:
    // [{a: {$gte: 0}}, {b: {$gte: 0}}], c: {$gte: 0}}` where every document
    // matches reads `a_1` and `b_1`, not `c_1`).
    let ors = or_plans(parts, q, catalog);
    // An `$or` whose branches all read one point of one index is a single
    // scan in `RecordId` order, which `AND_SORTED` takes beside a scan of
    // the other clauses: the enumerator's (subnode, index) choice, built
    // only when the `OR` collapses to one such scan (measured 8.2.11,
    // 2026-12-10, RM-1106: `{$or: [{d: {$gt: 4}}, {d: {$gt: 1}, b: 3}],
    // d: 6}` over `d_1` lists `AND_SORTED` of two `d_1` scans).
    let mut sorted_ors = Vec::new();
    if intersect && hinted.is_none() {
        for or in &ors {
            if !matches!(&or.scan, Node::IxScan(_)) || !points(or) {
                continue;
            }
            for single in out[..singles].iter().filter(|(a, _)| in_order(a)) {
                sorted_ors.push((
                    Access {
                        scan: Node::AndSorted(vec![or.scan.clone(), single.0.scan.clone()]),
                        fetch_filter: assemble(parts.to_vec()).map(Arc::new),
                        indexed: true,
                        index: None,
                        sorted: false,
                        subplan: false,
                    },
                    None,
                ));
            }
        }
    }
    out.extend(sorted_ors);
    out.splice(0..0, ors.into_iter().map(|a| (a, None)));
    out.truncate(MAX_INDEXED_SOLUTIONS);
    if sort_of(q).is_some() && !out.iter().any(|(a, _)| a.sorted) {
        out.extend(
            sort_walks(q, catalog, filter, false)
                .into_iter()
                .map(|w| (w, None)),
        );
    }
    // The subplanner's own whole-query plans are all listed under SUBPLAN.
    if q.sort.is_some() && matches!(parts, [only] if only.contains_key("$or")) {
        for (a, _) in &mut out {
            a.subplan = true;
        }
    }
    // mongod's planning checks once per scan of every plan it enumerates:
    // counted from the enumerator's own memo when the operation's plan is
    // made ([`plan`], RM-1102).
    if out.len() > 1 {
        MULTI.with(|m| m.set(true));
    }
    out
}

/// Drops the `AND_SORTED`s of two indexes that the enumerator's choices for
/// an `AND` of leaves do not hold buildable: a query the port does not model
/// keeps the planner's own list.
fn retain_enumerated_intersections(
    out: &mut Vec<(Access, Option<Preference>)>,
    parts: &[Document],
    catalog: &[Arc<IndexInfo>],
    q: &Query,
) {
    let usable: Vec<Arc<IndexInfo>> = catalog
        .iter()
        .filter(|ix| ix.partial.as_ref().is_none_or(|p| (q.implies)(p)))
        .cloned()
        .collect();
    let Some(m) = branch_choices(parts, parts.len(), &usable, q) else {
        return;
    };
    let names = |scans: &[Node]| -> Option<Vec<String>> {
        let mut names: Vec<String> = scans
            .iter()
            .map(|s| match s {
                Node::IxScan(ix) => Some(ix.index.name.clone()),
                _ => None,
            })
            .collect::<Option<_>>()?;
        names.sort_unstable();
        Some(names)
    };
    out.retain(|(a, _)| {
        let Node::AndSorted(scans) = &a.scan else {
            return true;
        };
        let Some(have) = names(scans) else {
            return true;
        };
        // Several scans of one index are its own self-intersection.
        if have.len() != 2 || have[0] == have[1] {
            return true;
        }
        m.choices.iter().any(|c| {
            let mut want: Vec<String> = c
                .assignments
                .iter()
                .map(|o| usable[o.index].name.clone())
                .collect();
            want.sort_unstable();
            want == have && super::enumerator::buildable(c, &m.preds, &m.indexes)
        })
    });
}

/// The plans that read an `$or` beside other clauses branch by branch, one
/// per combination of its branches' indexes ([`or_variants`]), the other
/// clauses rechecked above the `OR`; each `$or` of several in turn.
fn or_plans(parts: &[Document], q: &Query, catalog: &[Arc<IndexInfo>]) -> Vec<Access> {
    let mut ors = Vec::new();
    // A lone `$or` the subplanner could not build from its branches' tags
    // is planned whole, under a sort (RM-1108).
    let whole_or = q.sort.is_some() && matches!(parts, [only] if only.contains_key("$or"));
    if parts.len() < 2 && !whole_or {
        return ors;
    }
    if parts.iter().any(|p| p.contains_key("$or")) && read_by_unique(parts, q, catalog) {
        return ors;
    }
    for (at, part) in parts.iter().enumerate() {
        let Ok(branches) = part.get_array("$or") else {
            continue;
        };
        if parts.len() > 1 && !each_names_an_index(branches, catalog) {
            continue;
        }
        if ors.len() >= MAX_INDEXED_SOLUTIONS || super::parsed::out_of_time() {
            break;
        }
        let rest: Vec<Document> = parts
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != at)
            .map(|(_, c)| c.clone())
            .collect();
        for (scan, recheck, kept) in or_variants(branches, &rest, q, catalog, None) {
            let mut kept = kept.into_iter();
            let mut rest = rest.clone();
            rest.retain(|_| kept.next().unwrap_or(true));
            sort_untagged(&mut rest);
            // Branches sharing one scan whose bounds do not decide them are
            // rechecked in a FETCH of their own, under the one of the other
            // clauses (mongod 8.2.11: `FETCH(b, c) <- FETCH($or) <- IXSCAN
            // a_1` for `{$or: [{a: null}, {a: {$gt: 95}}], c: {$lt: 5}, b:
            // {$gt: 1}}`, RM-987).
            let (scan, recheck) = match (scan, recheck) {
                (scan @ Node::IxScan(_), Some(recheck)) if !rest.is_empty() => (
                    Node::Fetch {
                        filter: Some(Arc::new(recheck)),
                        input: Box::new(scan),
                    },
                    None,
                ),
                other => other,
            };
            rest.extend(recheck);
            // Leaves of one path read as one scan (`{$or: [{c: {$gt: 0}},
            // {c: {$gt: 4}}]}` over `c_1`) are an ordinary scan to the
            // sort, which that scan may return (measured 8.2.11,
            // 2026-12-10, RM-1112).
            let scan = match (scan, sort_of(q)) {
                (Node::IxScan(mut ix), Some(sort)) => {
                    if let Some(backward) = serves_sort(&ix.index, &ix.bounds, sort, q.collation) {
                        ix.backward = backward;
                    }
                    Node::IxScan(ix)
                }
                (scan, _) => scan,
            };
            let sorted = matches!(scan, Node::SortMerge { .. })
                || matches!((&scan, sort_of(q)), (Node::IxScan(ix), Some(sort))
                    if serves_sort(&ix.index, &ix.bounds, sort, q.collation).is_some());
            ors.push(Access {
                scan,
                fetch_filter: assemble(rest).map(Arc::new),
                indexed: true,
                index: None,
                sorted,
                subplan: false,
            });
        }
    }
    ors
}

/// Whether every plan mongod tries for the query reads through one index
/// (a scan, or an OR of scans of a contained `$or`): no index
/// intersection, and no rooted `$or`, whose branches are each tried apart.
pub(crate) fn single_index_candidates(q: &Query, catalog: &[Arc<IndexInfo>]) -> bool {
    let (cluster, catalog) = split_cluster(catalog);
    let catalog: &[Arc<IndexInfo>] = &catalog;
    let parts = clauses(q.canonical);
    if matches!(parts.as_slice(), [only] if only.contains_key("$or")) {
        return false;
    }
    candidates(&parts, q, catalog, cluster.as_ref(), None)
        .iter()
        .all(|(a, _)| !matches!(a.scan, Node::AndSorted(_)))
}

/// Whether mongod has more than one plan to try for the query, and so
/// which it reads depends on its trial.
pub(crate) fn contested(q: &Query, catalog: &[Arc<IndexInfo>]) -> bool {
    let (cluster, catalog) = split_cluster(catalog);
    let catalog: &[Arc<IndexInfo>] = &catalog;
    let parts = clauses(q.canonical);
    if let [only] = parts.as_slice() {
        // An `$or` is planned branch by branch, each with its own trial
        // where several plans could answer it (`or_access`).
        if let Ok(branches) = only.get_array("$or") {
            return branches.iter().filter_map(Bson::as_document).any(|b| {
                let alone = Query {
                    canonical: b,
                    sort: None,
                    projection: None,
                    limit: 0,
                    skip: 0,
                    hint: Hint::None,
                    ..q.clone()
                };
                candidates(&clauses(b), &alone, catalog, None, None).len() > 1
            });
        }
    }
    candidates(&parts, q, catalog, cluster.as_ref(), None).len() > 1
}

/// The plan mongod keeps for a conjunction after trying its candidates
/// against each other. `None`: there is one candidate or none, or the
/// collection is not to hand to count over.
fn tried(
    parts: &[Document],
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    cluster: Option<&Arc<IndexInfo>>,
    trial: &Trial,
    filter: Option<Document>,
) -> Option<Access> {
    let mut found = candidates(parts, q, catalog, cluster, filter);
    // A branch of an `$or` whose trial failed ended the planning.
    if found.len() < 2 || trial.failure.is_met() {
        return None;
    }
    let mut plans: Vec<Node> = found.iter().map(|(a, _)| wrap(a.clone(), q)).collect();
    if q.keys_only || q.no_fields {
        // A read that needs no field is tried without the FETCH its keys
        // make needless, and the first plan that is one run of keys counts
        // them: mongod keeps that COUNT_SCAN alone, with no trial and
        // nothing cached (measured 8.2.11, 2026-12-31).
        // A paged one is no COUNT_SCAN, and is tried as any other.
        plans = plans.into_iter().map(unfetched).collect();
        let paged = q.skip != 0 || q.limit != 0;
        if let Some(at) = plans
            .iter()
            .position(|p| !paged && matches!(p, Node::IxScan(ix) if counts_keys(ix)))
        {
            return Some(found.swap_remove(at).0);
        }
    }
    // mongod looks the query up in its plan cache before any trial: an
    // active entry's plan runs in place of the trial, as long as it does
    // no worse than ten times the works it was cached with
    // (`internalQueryCacheEvictionRatio`) -- in SBE, ten times the keys and
    // documents it read; a branch of an `$or` takes it as it is. A plan
    // that does worse sends the entry inactive and the query to a trial
    // whose winner is cached whatever happens.
    let looked = trial.cache.and_then(|c| c.lookup(q).map(|l| (c, l)));
    let mode = match follow_active(&plans, q, trial, looked.as_ref()) {
        Active::Ran(at) => return Some(found.swap_remove(at).0),
        Active::Failed => return None,
        Active::Try(mode) => mode,
    };
    // Without the cache, a walk of the sort's index against the scan of the
    // predicate's is decided without reading the documents when it can be.
    let shortcut = |found: &mut Vec<(Access, Option<Preference>)>| {
        if let [(scan, Some(_)), (walk, None)] = found.as_slice() {
            let began = std::time::Instant::now();
            if let Some((walk_wins, rounds, eof)) = counted(scan, walk, q, trial) {
                // The trial it stands for, counted as mongod counts it.
                let stopped = super::multi_planner::Stopped {
                    eof,
                    ..Default::default()
                };
                super::multi_planner::record(2, rounds, stopped, began.elapsed());
                return Some(found.swap_remove(usize::from(walk_wins)).0);
            }
        }
        None
    };
    if looked.is_none() {
        if let Some(found) = shortcut(&mut found) {
            return Some(found);
        }
    }
    let picked = pick(plans.clone(), q, trial);
    if trial.failure.is_met() {
        return None;
    }
    let Some((at, outcome)) = picked else {
        // The collection is not to hand to run the trial over.
        return shortcut(&mut found);
    };
    store_winner(looked.as_ref(), &plans, at, &outcome, q, mode);
    Some(found.swap_remove(at).0)
}

/// What the plan cache's active entry did for a query about to be tried.
enum Active {
    /// The entry's plan, at this index of the candidates, runs.
    Ran(usize),
    /// Its run failed: planning ends, the entry as it was.
    Failed,
    /// No entry ran: the trial follows, its winner cached in this mode.
    Try(CacheMode),
}

/// mongod looks the query up in its plan cache before any trial: an
/// active entry's plan runs in place of the trial, as long as it does no
/// worse than ten times the works it was cached with
/// (`internalQueryCacheEvictionRatio`) -- in SBE, ten times the keys and
/// documents it read; a branch of an `$or` takes it as it is. A plan that
/// does worse sends the entry inactive and the query to a trial whose
/// winner is cached whatever happens.
fn follow_active(
    plans: &[Node],
    q: &Query,
    trial: &Trial,
    looked: Option<&(&dyn CacheHook, Lookup)>,
) -> Active {
    let mut mode = CacheMode::Always;
    let Some((cache, l)) = looked else {
        return Active::Try(mode);
    };
    if l.branch {
        mode = CacheMode::Sometimes;
    }
    let Some((sig, works)) = &l.active else {
        return Active::Try(mode);
    };
    let Some(at) = plans.iter().position(|p| signature(p) == *sig) else {
        return Active::Try(mode);
    };
    let fits = l.branch
        || l.trusted
        || over_reach(trial.whole, &[&plans[at]], |docs| {
            let _engine = secantus_core::sbe::enter(q.sbe);
            let within = if q.sbe {
                super::trial::within_reads
            } else {
                super::trial::within
            };
            let env = trial.failure.env(docs);
            match within(&plans[at], &env, trial_need(q), works * 10) {
                Some((fits, used)) => Some((Some(fits), used)),
                None => Some((None, 0)),
            }
        })
        .flatten()
            != Some(false);
    if trial.failure.is_met() {
        trial.failure.cached.set(true);
        return Active::Failed;
    }
    if fits {
        trial.ranked.borrow_mut().clear();
        trial.cached_ran.set(!l.branch && !l.trusted);
        if !l.branch && DEPTH.with(std::cell::Cell::get) == 1 {
            CACHE_SERVED.with(|c| c.set(true));
        }
        cache.chose(l, sig.clone());
        return Active::Ran(at);
    }
    cache.deactivate(&l.key);
    Active::Try(CacheMode::Always)
}

/// Caches the trial's winner, `plans[at]`, for the query looked up.
fn store_winner(
    looked: Option<&(&dyn CacheHook, Lookup)>,
    plans: &[Node],
    at: usize,
    outcome: &super::trial::Outcome,
    q: &Query,
    mode: CacheMode,
) {
    let Some((cache, l)) = looked else {
        return;
    };
    cache.chose(l, signature(&plans[at]));
    let ranked = outcome
        .order
        .iter()
        .map(|&i| (&plans[i], outcome.scores[i], &outcome.stats[i]))
        .collect();
    // SBE keeps what the winner read in the trial: its keys and
    // documents (`worksType: "reads"`).
    let works = if q.sbe {
        let (keys, docs) = outcome.stats[at].totals();
        keys + docs
    } else {
        outcome.works
    };
    let d = Decision { ranked, works };
    cache.store(l, q, &d, mode);
}

/// The documents mongod's trial asks a plan for
/// (`trial_period::getTrialPeriodNumToReturn`): the query's limit, at most
/// 101.
pub(crate) fn trial_need(q: &Query) -> i64 {
    if q.limit > 0 {
        q.limit.min(101)
    } else {
        101
    }
}

/// Which of `plans` mongod's trial keeps: the best score, between equals
/// the fixed preference, then the first. What each plan did is recorded
/// on `trial` for `explain`, which lists the plans as they were tried, the
/// winner swapped with the first.
fn pick(plans: Vec<Node>, q: &Query, trial: &Trial) -> Option<(usize, super::trial::Outcome)> {
    tried_by(plans, trial_need(q), trial, false)
}

/// Which of `plans`, the candidates mongod tries for a `$group` it answers
/// from a DISTINCT_SCAN, its trial keeps, recorded on `trial` as [`pick`]
/// records them. `None`: the collection is not to hand.
/// With the winner, the works the trial ran, which the plan cache keeps.
pub(crate) fn pick_for_group(plans: Vec<Node>, trial: &Trial) -> Option<(usize, i64)> {
    tried_by(plans, 101, trial, true).map(|(at, outcome)| (at, outcome.works))
}

/// Whether the plan cache's active `plan` for a `$group` answered from a
/// DISTINCT_SCAN, cached at `works`, still does no worse than ten times
/// them (`internalQueryCacheEvictionRatio`), run over `trial`'s documents
/// as mongod's CACHED_PLAN stage runs it. Not to hand: it is taken.
pub(crate) fn group_cached_fits(plan: &Node, trial: &Trial, works: i64) -> bool {
    over_reach(trial.whole, &[plan], |docs| {
        let _engine = secantus_core::sbe::enter(false);
        let env = trial.failure.env(docs);
        match super::trial::within(plan, &env, 101, works * 10) {
            Some((fits, used)) => Some((Some(fits), used)),
            None => Some((None, 0)),
        }
    })
    .flatten()
        != Some(false)
}

fn tried_by(
    plans: Vec<Node>,
    need: i64,
    trial: &Trial,
    group: bool,
) -> Option<(usize, super::trial::Outcome)> {
    let all: Vec<&Node> = plans.iter().collect();
    let began = std::time::Instant::now();
    // Counted where the plan hands documents over, past any skip (measured
    // 8.2.11: `skip: 1, limit: 2` ends the trial at two documents).
    let outcome = over_reach(trial.whole, &all, |docs| {
        let total = docs.total.unwrap_or(0);
        // mongod tries its candidates in the classic engine, whichever
        // engine then runs the winner.
        let _engine = secantus_core::sbe::enter(false);
        let env = trial.failure.env(docs);
        let outcome = super::trial::run(&plans, &env, need, total, group)?;
        let works = outcome.works;
        Some((outcome, works))
    })?;
    if trial.failure.is_met() {
        return None;
    }
    super::multi_planner::record(plans.len(), outcome.works, outcome.stopped, began.elapsed());
    // The best score, mongod's tie-breaking bonuses included; between
    // plans those leave equal, the first.
    let at = outcome.order[0];
    let mut ranked: Vec<Ranked> = plans
        .into_iter()
        .enumerate()
        .map(|(i, plan)| Ranked {
            plan,
            score: outcome.base_scores[i],
            stats: outcome.stats[i].clone(),
        })
        .collect();
    ranked.swap(0, at);
    // Behind a blocking winner that returned nothing comes its backup, the
    // first plan that does not block (measured 8.2.12, 2026-12-30: three
    // `$or`s side by side, sorted by `a` over `a_1` and `b_1`, list the walk
    // of `a_1` first among the rejected plans and its place takes the
    // second `$or`).
    if super::order::has_sort(&ranked[0].plan) && ranked[0].stats.n_returned == 0 {
        if let Some(backup) = ranked.iter().position(|r| !super::order::has_sort(&r.plan)) {
            ranked.swap(1, backup);
        }
    }
    *trial.ranked.borrow_mut() = ranked;
    Some((at, outcome))
}

/// Whether mongod keeps the walk of the sort's index over `found`, the scan
/// of the predicate's index that then has to sort, counted without the
/// documents. `None`: the shapes need the documents to count.
///
/// A scan of one run of keys in an index that holds a document once, with
/// nothing left to recheck, reads a key for each document the query
/// matches, and one more work to find the run over. The sort then takes a
/// work for each document it hands over and one to report it is done. A
/// walk of such an index reads a key for each document of the collection,
/// and one work more. The plan that runs out first is kept; the walk when
/// both run out together, since it does not sort. With the answer, the
/// rounds the trial ran, and how many plans ran out in its last.
fn counted(found: &Access, walk: &Access, q: &Query, trial: &Trial) -> Option<(bool, i64, i64)> {
    let need = q
        .skip
        .saturating_add(if q.limit > 0 { q.limit } else { 101 });
    let once = |a: &Access| matches!(&a.scan, Node::IxScan(ix) if !ix.index.is_multikey() && ix.filter.is_none());
    let one_run = matches!(&found.scan, Node::IxScan(ix) if {
        let mut open = false;
        ix.bounds.iter().all(|list| match list.as_slice() {
            [one] => {
                let fits = !open || one.is_all();
                open |= !one.is_point();
                fits
            }
            _ => false,
        })
    });
    let whole = walk
        .index
        .as_ref()
        .is_some_and(|ix| !ix.sparse && ix.partial.is_none());
    let counted = once(found) && once(walk) && one_run && whole && found.fetch_filter.is_none();
    let matched = trial
        .matched
        .map(|m| m as i64)
        .filter(|m| counted && *m < need)?;
    let (walk_works, sort_works) = (trial.total? as i64 + 1, 2 * matched + 2);
    let eof = if walk_works == sort_works { 2 } else { 1 };
    Some((walk_works <= sort_works, walk_works.min(sort_works), eof))
}

fn truthy(v: &Bson) -> bool {
    match v {
        Bson::Boolean(b) => *b,
        Bson::Int32(n) => *n != 0,
        Bson::Int64(n) => *n != 0,
        Bson::Double(n) => *n != 0.0,
        _ => false,
    }
}

/// Whether a scan of `index` over `bounds` provides the value of `field`
/// (`IndexScanNode::getFieldAvailability`, r8.2.11): the index holds it, and
/// where the index has a collation, its bounds on the field hold no string,
/// document or array, whose keys are the collator's (RM-10073).
fn provides(index: &IndexInfo, bounds: &[Vec<Interval>], field: &str) -> bool {
    index.holds_value(field)
        && (index.collation.is_none()
            || index
                .position(field)
                .and_then(|at| bounds.get(at))
                .is_none_or(|list| !list.iter().any(can_hold_collatable)))
}

/// Whether the scan over `bounds` of `index` provides every field an
/// inclusion projection returns.
fn covers(index: &IndexInfo, bounds: &[Vec<Interval>], projection: &Document) -> bool {
    covers_with(projection, &|field| provides(index, bounds, field))
}

/// mongod's `QuerySolutionNode::fetched` for the scan an access reads: a
/// FETCH is, and an OR or a SORT_MERGE when every branch is (mongod
/// 8.2.11: `OR <- [FETCH <- IXSCAN, FETCH <- IXSCAN]` takes no FETCH above
/// it).
fn fetched(node: &Node) -> bool {
    match node {
        Node::Fetch { .. } | Node::TextMatch { .. } => true,
        Node::Or(inputs) | Node::SortMerge { inputs, .. } => {
            !inputs.is_empty() && inputs.iter().all(fetched)
        }
        _ => false,
    }
}

/// mongod's `QuerySolutionNode::hasField`: whether everything `node`
/// returns carries `field`. A fetched branch carries every field, an index
/// scan the fields its index holds, and an OR or a SORT_MERGE a field each
/// of its branches carries (mongod 8.2.11 answers `{_id: 0, x: 1}` from an
/// `OR` of `FETCH <- IXSCAN w_1` and `IXSCAN y_1_x_1` with no FETCH above
/// it).
fn has_field(node: &Node, field: &str) -> bool {
    match node {
        Node::IxScan(ix) => provides(&ix.index, &ix.bounds, field),
        Node::Fetch { .. } | Node::TextMatch { .. } => true,
        Node::Or(inputs) | Node::SortMerge { inputs, .. } => {
            !inputs.is_empty() && inputs.iter().all(|i| has_field(i, field))
        }
        _ => false,
    }
}

/// Whether what a scan returns carries every field an inclusion projection
/// returns, `holds` saying which fields it carries.
fn covers_with(projection: &Document, holds: &dyn Fn(&str) -> bool) -> bool {
    if projection.is_empty() {
        return false;
    }
    let mut id_out = false;
    // `{_id: 0}` alone is an exclusion projection, never answered from the
    // keys; `{_id: 1}` is, by an index that holds `_id` (mongod 8.2.11:
    // `find({y: 0}, {_id: 1})` over `{y: 1, _id: 1}` is
    // `PROJECTION_COVERED <- IXSCAN`, RM-573).
    // One that adds metadata and names no other field returns the whole
    // document too (measured 8.2.11, 2026-12-29).
    let adds = |v: &Bson| v.as_document().is_some_and(|d| d.contains_key("$meta"));
    if projection
        .iter()
        .all(|(f, v)| adds(v) || (f == "_id" && !truthy(v)))
    {
        return false;
    }
    for (field, value) in projection {
        // A computed field is answered from the keys when every field it
        // reads is (mongod 8.2.11: `{k: {$add: ["$x", 1]}}` over `{y: 1,
        // x: 1}` is `PROJECTION_DEFAULT <- IXSCAN`, RM-570).
        let expression = match value {
            Bson::Document(d) => d.len() == 1 && d.keys().all(|k| k.starts_with('$')),
            Bson::String(s) => s.starts_with('$'),
            _ => false,
        };
        if expression {
            let mut reads = std::collections::BTreeSet::new();
            if !secantus_core::expression_fields(value, &mut reads)
                || !reads.iter().all(|f| holds(f))
            {
                return false;
            }
            continue;
        }
        if matches!(value, Bson::Document(_) | Bson::Array(_) | Bson::String(_)) {
            return false;
        }
        if field == "_id" && !truthy(value) {
            id_out = true;
            continue;
        }
        if !truthy(value) || !holds(field) {
            return false;
        }
    }
    id_out || holds("_id")
}

/// mongod's name for a projection: `PROJECTION_DEFAULT` for one that
/// computes a value (a literal, a string, an operator) or names a dotted or
/// positional path, `PROJECTION_COVERED` for one that answers from the keys
/// of one index scan, else `PROJECTION_SIMPLE`.
fn projection_name(projection: &Document, covered: bool) -> &'static str {
    let general = projection
        .iter()
        .any(|(f, v)| f.contains('.') || !secantus_core::projection::is_flag_value(v));
    if general {
        "PROJECTION_DEFAULT"
    } else if covered {
        "PROJECTION_COVERED"
    } else {
        "PROJECTION_SIMPLE"
    }
}

/// The single equality a point lookup needs: `{path: {$eq: scalar}}`.
pub(super) fn point_lookup(canonical: &Document) -> Option<(&str, &Bson)> {
    if canonical.len() != 1 {
        return None;
    }
    let (path, pred) = canonical.iter().next()?;
    let pred = pred.as_document()?;
    if path.starts_with('$') || pred.len() != 1 {
        return None;
    }
    let value = pred.get("$eq")?;
    let scalar = !matches!(
        value,
        Bson::Null | Bson::Undefined | Bson::Array(_) | Bson::RegularExpression(_)
    );
    scalar.then_some((path.as_str(), value))
}

/// Whether `filter` is an equality on `_id` alone: the lookup a write reads
/// by IDHACK (see [`write`]).
pub(crate) fn is_id_point(filter: &Document) -> bool {
    let canonical = super::parsed::parsed_query(filter);
    matches!(point_lookup(&canonical), Some(("_id", _)))
}

/// Whether the query matches nothing by its form, which mongod plans as
/// EOF; but not over the oplog, which it scans all the same (measured
/// 8.2.11, 2026-12-01).
fn never(q: &Query) -> bool {
    q.oplog == OplogRead::No && q.canonical.len() == 1 && q.canonical.contains_key("$alwaysFalse")
}

/// A FETCH that rechecks nothing is dropped where no document is needed.
fn unfetched(node: Node) -> Node {
    match node {
        Node::Fetch {
            filter: None,
            input,
        } => *input,
        Node::Subplan(inner) => Node::Subplan(Box::new(unfetched(*inner))),
        Node::Skip(n, input) => Node::Skip(n, Box::new(unfetched(*input))),
        Node::Limit(n, input) => Node::Limit(n, Box::new(unfetched(*input))),
        other => other,
    }
}

/// Whether `ix` reads one run of keys, which a COUNT_SCAN counts.
fn counts_keys(ix: &IxScan) -> bool {
    ix.filter.is_none() && ix.single_range().is_some()
}

/// The plan for `count`.
pub(crate) fn count(q: &Query, catalog: &[Arc<IndexInfo>]) -> Node {
    let _timing = timing();
    let node = count_plan(q, catalog);
    planning_checks(&node, false);
    node
}

fn count_plan(q: &Query, catalog: &[Arc<IndexInfo>]) -> Node {
    if q.canonical.is_empty() && q.hint == Hint::None {
        return Node::FastCount;
    }
    if never(q) {
        return Node::Count(Box::new(Node::Eof("predicateEvalsToFalse")));
    }
    // A clustered collection's `_id` is its table's key, not an index: one
    // `_id` is counted by its bounded scan, not an IDHACK (measured 8.2.11,
    // 2026-11-30, RM-816).
    let (cluster, indexes) = split_cluster(catalog);
    let catalog: &[Arc<IndexInfo>] = &indexes;
    if let (None, Hint::None, Some(("_id", value))) = (&cluster, &q.hint, point_lookup(q.canonical))
    {
        return Node::Count(Box::new(Node::IdHack(value.clone())));
    }
    let bare = Query {
        sort: None,
        projection: None,
        skip: 0,
        limit: 0,
        keys_only: true,
        ..q.clone()
    };
    let node = match unfetched(wrap(access(&bare, catalog, cluster.as_ref()), &bare)) {
        Node::IxScan(ix) if counts_keys(&ix) => {
            // The planner returns the plan that counts keys alone
            // (`turnIxscanIntoCount`): nothing was tried against it
            // (measured 8.2.11, 2026-12-29).
            if let Some(trial) = q.trial {
                trial.ranked.borrow_mut().clear();
            }
            Node::CountScan(ix)
        }
        other => other,
    };
    Node::Count(Box::new(node))
}

/// The plan for `distinct` on `key`. `asked`: the command gave a query, empty
/// or not once normalised.
///
/// mongod 8.2.11's rules (measured 2026-10-16):
/// - a query whose normal form is empty (`{$and: [{}]}`) is still a query:
///   nothing bounds an index, and it scans the collection;
/// - with a query, an index on which the key is multikey serves no
///   DISTINCT_SCAN: its keys are the array's elements, where the query
///   selects documents;
/// - an index with a collation holds collation keys, which cannot be read
///   back as values: its DISTINCT_SCAN fetches the first document of each
///   key, and nothing is projected.
pub(crate) fn distinct(q: &Query, catalog: &[Arc<IndexInfo>], key: &str, asked: bool) -> Node {
    let _timing = timing();
    let node = distinct_plan(q, catalog, key, asked);
    if asked {
        // Its indexes are enumerated as a `find`'s of the same query are
        // (measured 8.2.11, 2027-01-01).
        let as_find = Query {
            sort: None,
            projection: None,
            wanted: None,
            ..q.clone()
        };
        note_enumerated(&as_find, catalog, &node);
    }
    planning_checks(&node, !asked);
    node
}

/// The DISTINCT_SCAN of `key` over `ix`, whose first `width` fields it
/// reads.
fn scan_of_key(ix: IxScan, width: usize, key: &str) -> Node {
    if ix.index.collation.is_some() {
        return Node::DistinctScan(ix, width, true);
    }
    Node::Projection {
        name: if key.contains('.') {
            "PROJECTION_DEFAULT"
        } else {
            "PROJECTION_COVERED"
        },
        spec: if key == "_id" {
            doc! { "_id": 1 }
        } else {
            doc! { "_id": 0, key: 1 }
        },
        input: Box::new(Node::DistinctScan(ix, width, false)),
    }
}

/// `found` as a `distinct` of `key` reads it: a DISTINCT_SCAN where its
/// index holds the key.
fn distinct_of(found: Access, key: &str, bare: &Query) -> Node {
    let position = found.index.as_ref().and_then(|ix| ix.position(key));
    match (&found.scan, position, &found.fetch_filter) {
        (Node::IxScan(ix), Some(pos), None)
            if ix.filter.is_none()
                && !collation_differs(&ix.index, bare.collation)
                && ix.index.multikey_paths.get(pos).is_none_or(Vec::is_empty) =>
        {
            scan_of_key(ix.clone(), pos + 1, key)
        }
        _ => wrap(found, bare),
    }
}

/// The plans mongod tries for a `distinct` of `key` with a query and no
/// hint, listed without a trial.
pub(crate) fn distinct_choices(q: &Query, catalog: &[Arc<IndexInfo>], key: &str) -> Vec<Node> {
    if q.hint != Hint::None || q.canonical.is_empty() {
        return Vec::new();
    }
    let bare = Query {
        sort: None,
        projection: None,
        skip: 0,
        limit: 0,
        wanted: Some(key),
        ..q.clone()
    };
    let (cluster, indexes) = split_cluster(catalog);
    distinct_candidates(
        &clauses(q.canonical),
        &bare,
        &indexes,
        cluster.as_ref(),
        key,
    )
}

/// The plans mongod tries for a `distinct` with a query over `parts`: each
/// index a predicate bounds, one that holds the key as a DISTINCT_SCAN.
fn distinct_candidates(
    parts: &[Document],
    bare: &Query,
    catalog: &[Arc<IndexInfo>],
    cluster: Option<&Arc<IndexInfo>>,
    key: &str,
) -> Vec<Node> {
    let leaves = leaves_of(parts);
    let uses = candidate_uses(&leaves, parts, bare, catalog);
    // The clustered collection's own scan is tried beside them.
    let scan = cluster
        .filter(|_| !parts.iter().any(|p| p.contains_key("$or")))
        .and_then(|c| clustered_scan(parts, bare, c, None))
        .filter(bounded);
    // An `$or` beside the other clauses is read branch by branch too,
    // and tried first, as a `find` tries it (measured 8.2.11,
    // 2026-12-01, RM-974: `{$or: [{b: 3, a: 1}, {a: 2, b: 4}], $expr:
    // {$gt: ["$b", 0]}}` over `a_1` and `b_1` reads the branches).
    // Its branches are planned as a `find`'s: the key asked for offers
    // no plan of its own there.
    let ors = or_plans(
        parts,
        &Query {
            wanted: None,
            ..bare.clone()
        },
        catalog,
    );
    // So are two indexes' points intersected (measured 8.2.11, 2027-01-01:
    // `{a: 3, s: 21}` over `a_1` and `s_1`).
    let crossed = index_plans(
        parts,
        &Query {
            wanted: None,
            ..bare.clone()
        },
        catalog,
        None,
    )
    .into_iter()
    .map(|(a, _)| a)
    .filter(|a| matches!(a.scan, Node::AndSorted { .. }));
    ors.into_iter()
        .map(|a| wrap(a, bare))
        .chain(
            uses.into_iter()
                .map(|u| distinct_of(access_of(u, parts, bare), key, bare)),
        )
        .chain(crossed.map(|a| wrap(a, bare)))
        .chain(scan.map(|s| wrap(s, bare)))
        .collect()
}

fn distinct_plan(q: &Query, catalog: &[Arc<IndexInfo>], key: &str, asked: bool) -> Node {
    if never(q) {
        return Node::Eof("predicateEvalsToFalse");
    }
    let bare = Query {
        sort: None,
        projection: None,
        skip: 0,
        limit: 0,
        wanted: Some(key),
        ..q.clone()
    };
    let express = plan(&bare, catalog);
    if matches!(express, Node::Express { .. }) || matches!(q.hint, Hint::Natural(_)) {
        return express;
    }
    // A clustered collection's key serves no DISTINCT_SCAN (RM-816).
    let (cluster, indexes) = split_cluster(catalog);
    let cluster = cluster.as_ref();
    let catalog: &[Arc<IndexInfo>] = &indexes;
    let parts = clauses(q.canonical);
    if parts.is_empty() && asked {
        return wrap(access(&bare, catalog, cluster), &bare);
    }
    if parts.is_empty() {
        let hinted = |ix: &&Arc<IndexInfo>| match &q.hint {
            Hint::Index(name) => &ix.name == name,
            _ => true,
        };
        let led = catalog.iter().filter(hinted).find(|ix| {
            ix.plain
                && ix.partial.is_none()
                && ix.position(key) == Some(0)
                && !collation_differs(ix, q.collation)
        });
        return match led {
            Some(ix) => scan_of_key(IxScan::full(ix.clone()), 1, key),
            None => wrap(access(&bare, catalog, cluster), &bare),
        };
    }
    // Several indexes a predicate bounds: mongod tries each, the one that
    // holds the key as a DISTINCT_SCAN.
    if let (Hint::None, Some(trial)) = (&q.hint, q.trial) {
        let mut plans = distinct_candidates(&parts, &bare, catalog, cluster, key);
        if plans.len() > 1 {
            // A contested `distinct` goes through the plan cache as a
            // `find` does, keyed and created with its key (measured 8.2.11,
            // 2026-12-07, RM-967).
            let looked = trial.cache.and_then(|c| c.lookup(&bare).map(|l| (c, l)));
            let mode = match follow_active(&plans, &bare, trial, looked.as_ref()) {
                Active::Ran(at) => return plans.swap_remove(at),
                Active::Failed => return distinct_of(access(&bare, catalog, cluster), key, &bare),
                Active::Try(mode) => mode,
            };
            if let Some((at, outcome)) = pick(plans.clone(), &bare, trial) {
                store_winner(looked.as_ref(), &plans, at, &outcome, &bare, mode);
                return plans.swap_remove(at);
            }
        }
    }
    distinct_of(access(&bare, catalog, cluster), key, &bare)
}

/// The plan for an update or a delete. `returns`: findAndModify, which hands
/// one document back and honours a sort. `batched`: a delete of many that
/// mongod batches (`Storage::batches_deletes`).
pub(crate) fn write(
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    delete: bool,
    batched: bool,
    upsert: bool,
    returns: bool,
    id_in: bool,
) -> Node {
    let _timing = timing();
    let node = write_plan(q, catalog, delete, batched, upsert, returns, id_in);
    note_enumerated(q, catalog, &node);
    planning_checks(&node, false);
    node
}

/// Whether a write reads its one document by its `_id` without the
/// planner (the express path or IDHACK), so that no other index is a
/// candidate whatever the sort or the indexes are (RM-357).
pub(crate) fn id_point_write(
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    upsert: bool,
    returns: bool,
) -> bool {
    let (Hint::None, Some(("_id", _))) = (&q.hint, point_lookup(q.canonical)) else {
        return false;
    };
    let projects = returns && q.projection.is_some_and(|p| !p.is_empty());
    catalog
        .iter()
        .find(|ix| ix.name == "_id_" && !collation_differs(ix, q.collation))
        .is_some_and(|ix| ix.clustered.is_none() || !(upsert || projects))
}

/// Whether a write's filter is `{_id: {$in: [one value]}}`, however many
/// values it lists once duplicates are gone: mongod reads it by IDHACK, not
/// the express path, which only an equality on `_id` reaches (measured
/// 8.2.11, 2026-12-10; a `find` of it is express all the same). A null, an
/// array or a regex as the one value is a lookup of the planner's.
pub(crate) fn id_in(filter: &Document, canonical: &Document) -> bool {
    filter.len() == 1
        && filter
            .get_document("_id")
            .is_ok_and(|p| p.len() == 1 && p.contains_key("$in"))
        && matches!(point_lookup(canonical), Some(("_id", _)))
}

fn write_plan(
    q: &Query,
    catalog: &[Arc<IndexInfo>],
    delete: bool,
    batched: bool,
    upsert: bool,
    returns: bool,
    id_in: bool,
) -> Node {
    // An `_id` point write skips the planner only under the `_id` index's
    // own collation: under another, a number's bounds still read the index
    // (UPDATE, FETCH, `IXSCAN { _id: 1 }`) and a string's do not (COLLSCAN),
    // an upsert included (measured 8.2.11, 2026-11-09, RM-376).
    let mut id_hack = None;
    if let (Hint::None, Some(("_id", value))) = (&q.hint, point_lookup(q.canonical)) {
        let id_index = catalog
            .iter()
            .find(|ix| ix.name == "_id_" && !collation_differs(ix, q.collation));
        // A clustered `_id` is no IDHACK: an upsert, or a findAndModify with
        // a projection, scans the one `_id` (measured 8.2.11, RM-816).
        let projects = returns && q.projection.is_some_and(|p| !p.is_empty());
        match id_index {
            Some(index) if index.clustered.is_some() && (upsert || projects) => {}
            Some(_) if upsert => {
                return Node::Update(Box::new(Node::IdHack(value.clone())));
            }
            // An `$in` of one value is read by IDHACK under the write
            // (and the projection).
            Some(index) if id_in && index.clustered.is_none() => {
                id_hack = Some(Node::IdHack(value.clone()))
            }
            // A findAndModify with a projection reads its `_id` by IDHACK
            // under the write and the projection, sorted or not (measured
            // 8.2.11, 2026-12-01, RM-981).
            Some(_) if projects => id_hack = Some(Node::IdHack(value.clone())),
            Some(index) => {
                return Node::ExpressWrite {
                    index: index.clone(),
                    value: value.clone(),
                    delete,
                }
            }
            None => {}
        }
    }
    // A findAndModify's sort, or an update's (8.0): a SORT of one document
    // over the read, or a read in the sort's order and a LIMIT of one
    // (measured 8.2.11, 2026-11-09, RM-376).
    let sorted = sort_of(q).is_some();
    let read = Query {
        sort: q.sort,
        projection: None,
        skip: 0,
        limit: i64::from(sorted),
        ..q.clone()
    };
    let input = if let Some(id_hack) = id_hack {
        id_hack
    } else if never(q) {
        Node::Eof("predicateEvalsToFalse")
    } else {
        // The point writes above look a clustered `_id` up by its key; any
        // other write scans the table between two `_id`s (RM-816).
        let (cluster, indexes) = split_cluster(catalog);
        sorts_for_write(wrap(access(&read, &indexes, cluster.as_ref()), &read))
    };
    let node = if delete {
        Node::Delete {
            batched,
            input: Box::new(input),
        }
    } else {
        Node::Update(Box::new(input))
    };
    match q.projection.filter(|p| returns && !p.is_empty()) {
        Some(p) => Node::Projection {
            name: "PROJECTION_DEFAULT",
            spec: p.clone(),
            input: Box::new(node),
        },
        None => node,
    }
}

/// The plan of a write's read, its SORT labelled as mongod labels the sort
/// of the one document a write takes (`default`), a rooted `$or`'s under
/// its SUBPLAN included (measured 8.2.11).
fn sorts_for_write(read: Node) -> Node {
    match read {
        Node::Sort {
            pattern,
            limit,
            keeps_metadata,
            input,
            ..
        } => Node::Sort {
            pattern,
            limit,
            on_keys: true,
            keeps_metadata,
            input,
        },
        Node::Subplan(input) => Node::Subplan(Box::new(sorts_for_write(*input))),
        other => other,
    }
}

/// A query planned with more than one candidate, or rooted at an `$or`, or
/// holding a mandatory predicate: its planning checks are the enumerator's
/// (`enumerated_scans`), noted for [`planning_checks`] to make. A read and a
/// write plan alike (`findAndModify` of `{x: 3, y: 0}` over `x_1` and `y_1`
/// counts 14, as a `find` of it does, RM-1103).
fn note_enumerated(q: &Query, catalog: &[Arc<IndexInfo>], node: &Node) {
    // The checks are made once per operation, and nothing else reads the
    // count: a plan after them (index-use counting, the `Slow query` line)
    // would work it out for nobody, at the cost of the plan itself.
    if CHECKED.with(std::cell::Cell::get) {
        return;
    }
    // The express executor serves a query on one `_id` before the planner
    // runs, sorted or not: it enumerates no plan, so the candidates the
    // port's list holds (an index's walk for a sort) cost no check
    // (measured 8.2.11, 2026-12-11: `{_id: 1}` sorted by an indexed field
    // counts 4, as one sorted by an unindexed field does).
    if matches!(node, Node::Express { .. } | Node::ExpressWrite { .. }) {
        MULTI.with(|m| m.set(false));
        return;
    }
    if DEPTH.with(std::cell::Cell::get) == 1 {
        let parts = clauses(q.canonical);
        let rooted = parts.iter().any(|c| c.len() == 1 && c.contains_key("$or"));
        // A `$near` has one plan, whose scan the enumerator's list holds.
        let mandatory = all_mandatory(&parts);
        if MULTI.with(std::cell::Cell::get) || rooted || mandatory {
            let scans = enumerated_scans(q, catalog, Some(node));
            ENUMERATED.with(|e| e.set(scans));
            // A rooted `$or` the port models counts as a plan with several
            // candidates: the subplanner's, not the planner's own.
            if scans.is_some() {
                MULTI.with(|m| m.set(true));
            }
        }
    }
}

/// The plan for a `find`-shaped query over a collection that exists.
pub(crate) fn plan(q: &Query, catalog: &[Arc<IndexInfo>]) -> Node {
    let _timing = timing();
    let node = if super::parsed::out_of_time() {
        Node::CollScan {
            filter: None,
            backward: false,
            range: None,
            oplog: None,
        }
    } else {
        find_plan(q, catalog)
    };
    if !super::parsed::out_of_time() {
        if UNTRIED.with(std::cell::Cell::get)
            && !CHECKED.with(std::cell::Cell::get)
            && enumerated_scans(q, catalog, Some(&node)).is_some()
        {
            MULTI.with(|m| m.set(true));
        }
        note_enumerated(q, catalog, &node);
    }
    // `min` / `max` bound the hinted index's scan directly, and the planner
    // counts no scan for it (mongod 8.2.11 counted 4 where a scan counts 5,
    // 2026-12-10).
    if q.min_max && DEPTH.with(std::cell::Cell::get) == 1 {
        ENUMERATED.with(|e| e.set(Some(0)));
        MULTI.with(|m| m.set(true));
    }
    planning_checks(&node, false);
    node
}

/// The index scans mongod's access planner makes over every plan its
/// enumerator offers for a `find`: one per assignment of each plan, an
/// intersection it then fails to build included (measured 8.2.11,
/// 2026-12-09: `{x: {$gt: 1}, y: 1}` over `x_1` and `y_1` makes four,
/// three single-field indexes make nine, and the log line's count is these
/// plus four). `None` for a shape the port does not model, whose line
/// prints no count.
fn enumerated_scans(q: &Query, catalog: &[Arc<IndexInfo>], node: Option<&Node>) -> Option<usize> {
    if matches!(q.hint, Hint::Natural(_)) || q.min_max || q.wanted.is_some() || q.keys_only {
        return None;
    }
    let (cluster, indexes) = split_cluster(catalog);
    if cluster.is_some() {
        return None;
    }
    // A hint leaves the planner the hinted index alone (`QueryPlanner::
    // plan` filters its list to it before the enumerator sees it).
    let indexes: Vec<Arc<IndexInfo>> = match &q.hint {
        Hint::Index(name) => vec![indexes.iter().find(|ix| &ix.name == name)?.clone()],
        _ => indexes.into_owned(),
    };
    let parts = clauses(q.canonical);
    // Indexes the planner takes no part of the query for are out of mongod's
    // relevant list; the ones it cannot model keep the line unprinted.
    let usable: Vec<Arc<IndexInfo>> = indexes
        .iter()
        .filter(|ix| ix.partial.as_ref().is_none_or(|p| (q.implies)(p)))
        .cloned()
        .collect();
    // A wildcard index is one entry per queried path it serves, each as
    // an index of that path alone (`expandWildcardIndexEntry`; measured
    // 8.2.11, 2026-12-10, RM-1102: `{x: 3, y: 1}` over `$**` and `y_1`
    // counts three singles and two pairs).
    let partial_dropped = usable.len() != indexes.len();
    let usable = expand_wildcards(&usable, &parts);
    let usable = if q.hint == Hint::None && q.strips(&parts) {
        served_by(&parts, usable)
    } else {
        usable
    };
    if usable.iter().any(|ix| {
        // A hashed field is the enumerator's like any other: an equality
        // bounds it (measured 8.2.11, 2026-12-10, RM-1102).
        !(ix.plain || ix.has_hashed() || ix.geo.is_some()) || ix.is_wildcard_base()
    }) {
        return None;
    }
    // `$near` and `$nearSphere` are mandatory predicates: the enumerator is
    // left the one index that serves it, whatever else the query names, so
    // one scan is built (measured 8.2.11, 2026-12-10, RM-1102: 5 checks for
    // a `$near` over `g_2dsphere` and `y_1`, beside `y: 1`, beside an `$or`
    // or over a compound geo index). A sort or a hint changes nothing: the
    // sort stage is built above the scan, and a hint leaves the planner the
    // hinted index alone, which the `$near` needs to be a geo index (a hint
    // to one that is not is refused, [`refused_plan`]; measured 8.2.11,
    // 2026-12-11: 5 checks under a sort on `x`, `{x: 1, y: 1}`, `g`, and
    // under a hint to the geo index). `$text` is not modelled.
    if all_mandatory(&parts) {
        let mut beside = Vec::new();
        let own: Vec<Document> = parts
            .iter()
            .filter(|p| !p.contains_key("$or"))
            .cloned()
            .collect();
        all_leaves(&own, &mut beside);
        let near = |l: &Leaf| {
            l.pred
                .keys()
                .any(|k| matches!(k.as_str(), "$near" | "$nearSphere"))
        };
        let mut all = Vec::new();
        all_leaves(&parts, &mut all);
        let once = beside.iter().filter(|l| near(l)).count() == 1
            && all.iter().filter(|l| near(l)).count() == 1;
        if once
            && !parts.iter().any(|p| p.contains_key("$text"))
            && usable.iter().any(|ix| ix.geo.is_some())
        {
            // A hinted index no predicate leads into leaves the enumerator
            // no assignment: the planner reverts to a scan of the whole
            // index (`buildWholeIXSoln`), which no leaf node built (measured
            // 8.2.11, 2026-12-11: `{g: {$near: ...}}` over `y_1_g_2dsphere`
            // hinted counts 4, beside a `y: 1` that bounds it, 5).
            let whole = matches!(q.hint, Hint::Index(_)) && node.is_some_and(reverts_to_whole);
            return Some(usize::from(!whole));
        }
        return None;
    }
    // A rooted `$or` is the subplanner's: each branch is planned apart.
    if parts.len() == 1 && parts[0].len() == 1 {
        if let Ok(branches) = parts[0].get_array("$or") {
            if partial_dropped {
                return None;
            }
            return rooted_or_scans(branches, &usable, node, q);
        }
    }
    and_scans(&parts, &usable, q.collation, true)?
}

/// The indexes of `usable` the enumerator is offered for an AND of `parts`
/// that [`Query::strips`] the others: the first equality an index unique on its one field
/// serves is the plan, and no other is enumerated (as [`candidate_uses`]
/// does for the plans it lists; measured 8.2.11, 2026-12-11: `{_id: 1, x:
/// 1}` over `_id_` and `x_1` counts 5 sorted by `x` or not, the one scan and
/// the planner's check).
fn served_by(parts: &[Document], usable: Vec<Arc<IndexInfo>>) -> Vec<Arc<IndexInfo>> {
    let unique = leaves_of(parts)
        .iter()
        .filter(|l| !l.derived && l.pred.len() == 1 && l.pred.contains_key("$eq"))
        .find_map(|l| {
            usable.iter().find(|ix| {
                ix.unique
                    && ix.key.len() == 1
                    && ix.position(&l.path) == Some(0)
                    && ix.clustered.is_none()
            })
        })
        .cloned();
    unique.map_or(usable, |ix| vec![ix])
}

/// Whether a plan reads the whole of an index (its scan has no bounds).
fn reverts_to_whole(node: &Node) -> bool {
    match node {
        Node::IxScan(scan) => scan.whole,
        Node::Fetch { input, .. }
        | Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::Projection { input, .. }
        | Node::Sort { input, .. }
        | Node::TextMatch { input, .. } => reverts_to_whole(input),
        _ => false,
    }
}

/// Whether a clause is a `$near` / `$nearSphere` / `$text`, at any depth.
fn all_mandatory(parts: &[Document]) -> bool {
    let mut leaves = Vec::new();
    all_leaves(parts, &mut leaves);
    parts.iter().any(|p| p.contains_key("$text"))
        || leaves.iter().any(|l| {
            l.pred
                .keys()
                .any(|k| matches!(k.as_str(), "$near" | "$nearSphere"))
        })
}

/// The leaf predicates of a query's clauses, those of an `$or`'s branches
/// included.
fn all_leaves(parts: &[Document], out: &mut Vec<Leaf>) {
    out.extend(leaves_of(parts));
    for part in parts {
        if let (1, Ok(branches)) = (part.len(), part.get_array("$or")) {
            for branch in branches.iter().filter_map(Bson::as_document) {
                all_leaves(&clauses(branch), out);
            }
        }
    }
}

/// The indexes with each plain wildcard index (`{$**: 1}`) replaced by the
/// entries mongod expands it to for the paths the query names that it
/// serves, in `FieldRef` order, each keyed by its path alone.
fn expand_wildcards(usable: &[Arc<IndexInfo>], parts: &[Document]) -> Vec<Arc<IndexInfo>> {
    let mut leaves = Vec::new();
    all_leaves(parts, &mut leaves);
    let mut out = Vec::new();
    for ix in usable {
        let Some(wild) = ix.wildcard.as_ref().filter(|_| ix.is_wildcard_base()) else {
            out.push(ix.clone());
            continue;
        };
        if ix.key.len() != 1 {
            // A compound wildcard index is not modelled: kept, and refused.
            out.push(ix.clone());
            continue;
        }
        let mut paths: Vec<&str> = Vec::new();
        for leaf in &leaves {
            if wild.projection.covers(&leaf.path)
                && wildcard_fits(&leaf.pred)
                && !paths.contains(&leaf.path.as_str())
            {
                paths.push(&leaf.path);
            }
        }
        paths.sort_by(|a, b| a.split('.').cmp(b.split('.')));
        for path in paths {
            let entry = wildcard_entry(ix, Some(path));
            let mut key = Document::new();
            key.insert(path, entry.key.get(path).cloned().unwrap_or(Bson::Int32(1)));
            out.push(Arc::new(IndexInfo {
                key,
                multikey_paths: vec![entry.multikey_paths.get(1).cloned().unwrap_or_default()],
                plain: true,
                // Kept, as a mark: `$**` entries are never intersected.
                wildcard: entry.wildcard.clone(),
                ..(*entry).clone()
            }));
        }
    }
    out
}

/// What mongod's subplanner counts for a rooted `$or` (measured 8.2.11,
/// 2026-12-09, RM-1102): each branch is planned as a query of its own, the
/// scans of all its enumerated plans counted; when every branch has an
/// index the winners are composed into one plan, whose scans are counted
/// again, and when one has none the composition fails and the whole
/// query is a collection scan, which has none. `node` is the plan this
/// planner chose, whose scans are the composed plan's. A `hinted` query is
/// planned whole: the composed plan's scans alone.
/// Whether a plan reads any of its scans through a wildcard index's entry.
fn uses_wildcard(node: &Node) -> bool {
    match node {
        Node::IxScan(scan) => scan.index.wildcard.is_some(),
        Node::Fetch { input, .. }
        | Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::Projection { input, .. }
        | Node::Sort { input, .. }
        | Node::TextMatch { input, .. }
        | Node::Subplan(input) => uses_wildcard(input),
        Node::Or(inputs)
        | Node::TextOr(inputs)
        | Node::AndSorted(inputs)
        | Node::SortMerge { inputs, .. } => inputs.iter().any(uses_wildcard),
        _ => false,
    }
}

fn rooted_or_scans(
    branches: &[Bson],
    usable: &[Arc<IndexInfo>],
    node: Option<&Node>,
    q: &Query,
) -> Option<usize> {
    let (hinted, collation) = (q.hint != Hint::None, q.collation);
    fn composed(node: &Node) -> Option<usize> {
        match node {
            Node::IxScan(scan) => Some(scan.built),
            Node::Fetch { input, .. }
            | Node::Skip(_, input)
            | Node::Limit(_, input)
            | Node::Projection { input, .. }
            | Node::Sort { input, .. }
            | Node::TextMatch { input, .. }
            | Node::Subplan(input) => composed(input),
            Node::Or(inputs)
            | Node::TextOr(inputs)
            | Node::AndSorted(inputs)
            | Node::SortMerge { inputs, .. } => inputs.iter().map(composed).sum::<Option<usize>>(),
            _ => None,
        }
    }
    let mut total = 0;
    let mut every_branch_indexed = true;
    for branch in branches {
        let parts = clauses(branch.as_document()?);
        if parts.iter().any(|c| c.contains_key("$or")) {
            return None;
        }
        let own = if hinted || !q.strips(&parts) {
            usable.to_vec()
        } else {
            served_by(&parts, usable.to_vec())
        };
        match and_scans(&parts, &own, collation, false)? {
            // A hint is no subplanner's (`canUseSubplanning`): the query is
            // planned whole, and only the plan it builds counts scans
            // (measured 8.2.11, 2026-12-10, RM-1102: `{$or: [{x: 3}, {x:
            // {$gt: 8}}]}` hinted to `x_1` counts one, the two leaves being
            // one scan).
            Some(n) => total += if hinted { 0 } else { n },
            None => every_branch_indexed = false,
        }
    }
    if every_branch_indexed {
        // A branch read through a wildcard index's entry has no index of the
        // list the subplanner composes from, so the composition fails and
        // the whole `$or` is planned like any other query: every plan the
        // enumerator offers, its scans counted (measured 8.2.11, 2026-12-10,
        // RM-1102: `{$or: [{x: 3}, {y: 1}]}` over `$**` and `y_1` counts the
        // branches' 1 and 2, then two plans of two scans, 7 before the 4).
        if !hinted && node.is_some_and(uses_wildcard) {
            let whole = vec![doc! { "$or": branches.to_vec() }];
            total += and_scans(&whole, usable, collation, true)?.unwrap_or(0);
        } else {
            total += composed(node?)?;
        }
    }
    Some(total)
}

/// The scans of every plan the enumerator offers for an `AND` of leaves and
/// contained `$or`s: `None` for a shape the port does not model, `Some(None)`
/// for one no index can serve.
fn and_scans(
    parts: &[Document],
    usable: &[Arc<IndexInfo>],
    collation: Option<&Collation>,
    merge_or_leaves: bool,
) -> Option<Option<usize>> {
    use super::enumerator::{and_choices, plans, AndInput, EPred, Memo};
    let eindexes = model_indexes(usable);
    let mut preds: Vec<EPred> = Vec::new();
    let add_leaves = |parts: &[Document], preds: &mut Vec<EPred>| -> Option<Vec<usize>> {
        let leaves = leaves_of(parts);
        // The predicates of an object-form `$elemMatch` are enumerated as
        // predicates on the paths below the array (measured 8.2.11,
        // 2026-12-10, RM-1102: `x.e_1` and `x.f_1` over `{x: {$elemMatch:
        // {e: {$gt: 1}, f: 1}}}` count as two predicates of an `AND`).
        if leaves.iter().any(|l| l.pred.len() != 1) {
            return None;
        }
        let start = preds.len();
        preds.extend(model_preds(&leaves, usize::MAX, usable, collation));
        let ids: Vec<usize> = (start..preds.len()).collect();
        Some(ids)
    };
    // Every clause is a predicate or an `$or` of branches of predicates.
    let mut own_parts = Vec::new();
    let mut ors: Vec<&Vec<Bson>> = Vec::new();
    for p in parts {
        match p.get_array("$or") {
            Ok(branches) if p.len() == 1 => ors.push(branches),
            // An `$expr` is no predicate the enumerator tags: its twin
            // predicates beside it are (`$_internalExprEq` and its range
            // siblings), planned as the equality or range they bound.
            _ if p.len() == 1 && p.contains_key("$expr") => {}
            _ if p.keys().any(|k| k.starts_with('$')) => return None,
            _ => own_parts.push(p.clone()),
        }
    }
    let top = add_leaves(&own_parts, &mut preds)?;
    let mut memo = Memo::new();
    let mut subnodes = Vec::new();
    let mut or_branches: std::collections::HashMap<usize, Vec<usize>> = Default::default();
    for branches in ors {
        let mut ids = Vec::new();
        let mut indexed = true;
        for branch in branches {
            let doc = branch.as_document()?;
            let b_parts = clauses(doc);
            if b_parts.iter().any(|c| c.contains_key("$or")) {
                return None;
            }
            let mine = add_leaves(&b_parts, &mut preds)?;
            let choices = and_choices(&AndInput {
                preds: &preds,
                indexes: &eindexes,
                indexed: &mine,
                outside: &top,
                subnodes: &[],
                intersect: true,
            });
            if choices.is_empty() {
                indexed = false;
                break;
            }
            ids.push(memo.add_and(choices));
        }
        if indexed {
            let or = memo.add_lockstep_or(ids.clone());
            or_branches.insert(or, ids);
            subnodes.push(or);
        }
    }
    let root_choices = and_choices(&AndInput {
        preds: &preds,
        indexes: &eindexes,
        indexed: &top,
        outside: &[],
        subnodes: &subnodes,
        intersect: true,
    });
    if root_choices.is_empty() {
        return Some(None);
    }
    let root = memo.add_and(root_choices);
    let mut total = 0;
    for tags in plans(&mut memo, root, 64) {
        let at = |id: usize| tags.iter().find(|(i, _)| *i == id).map(|t| t.1);
        let root_choice = memo.choice(root, at(root)?);
        // The access planner sorts the root's children by the lowest index
        // each uses (`sortUsingTags`; an `$or` takes the lowest of its
        // branches', `tagForSort`, and sorts before a predicate on a tie, its
        // path being empty), builds them in that order and gives up the
        // whole `AND` at the first `$or` it cannot build, so the scans of the
        // children after it are never made (measured 8.2.11, 2026-12-11,
        // RM-1102: `{$or: [{x: 3, y: 1}, {z: 0}], w: 1}` over `$**` and `w_1`
        // counts 29 with `$**` created first, 30 with `w_1` first).
        enum Child {
            Scan,
            Or(usize),
        }
        let mut children: Vec<(usize, u8, Child)> = Vec::new();
        for a in &root_choice.assignments {
            children.push((a.index, 1, Child::Scan));
        }
        for sub in &root_choice.subnodes {
            let mut lowest = usize::MAX;
            for b in &or_branches[sub] {
                let c = memo.choice(*b, at(*b)?);
                lowest = lowest.min(
                    c.assignments
                        .iter()
                        .map(|a| a.index)
                        .min()
                        .unwrap_or(usize::MAX),
                );
            }
            children.push((lowest, 0, Child::Or(*sub)));
        }
        children.sort_by_key(|(lowest, tie, _)| (*lowest, *tie));
        for (_, _, child) in children {
            let sub = match child {
                Child::Scan => {
                    total += 1;
                    continue;
                }
                Child::Or(sub) => sub,
            };
            // The `OR` builds its branches in the order of the lowest index
            // each reads and stops at the first it cannot build.
            let mut order: Vec<(usize, usize)> = Vec::new();
            for &b in &or_branches[&sub] {
                let c = memo.choice(b, at(b)?);
                order.push((
                    c.assignments
                        .iter()
                        .map(|a| a.index)
                        .min()
                        .unwrap_or(usize::MAX),
                    b,
                ));
            }
            order.sort_by_key(|(lowest, _)| *lowest);
            // Branches that are one predicate on an index's leading field
            // share ONE scan of it (the access planner joins their bounds).
            let mut shared: Vec<usize> = Vec::new();
            let mut built = true;
            for (_, b) in order {
                let c = memo.choice(b, at(b)?);
                let lone = match c.assignments.as_slice() {
                    [one] if one.preds.len() == 1 && one.positions == [0] => Some(one.index),
                    _ => None,
                };
                match lone {
                    Some(index) if merge_or_leaves && shared.contains(&index) => {}
                    Some(index) => {
                        shared.push(index);
                        total += 1;
                    }
                    None => total += c.assignments.len(),
                }
                if !super::enumerator::buildable(c, &preds, &eindexes) {
                    built = false;
                    break;
                }
            }
            if !built {
                break;
            }
        }
    }
    Some(Some(total))
}

fn find_plan(q: &Query, catalog: &[Arc<IndexInfo>]) -> Node {
    if never(q) {
        return Node::Eof("predicateEvalsToFalse");
    }
    // The `_id` of a clustered collection is the table itself, not an index
    // of the catalog: it is read as a scan of the collection between two
    // `_id`s, or one `_id`'s lookup (`EXPRESS_CLUSTERED_IXSCAN`).
    let (cluster, indexes) = split_cluster(catalog);
    let catalog: &[Arc<IndexInfo>] = &indexes;
    // An `_id` point lookup under `returnKey` is an IDHACK at any batch
    // size, under a limit or a sort, which it does not run (measured
    // 8.2.11, RM-567: `RETURN_KEY <- IDHACK`, and `RETURN_KEY <-
    // SORT_KEY_GENERATOR <- IDHACK` for a projection's `{$meta: "sortKey"}`);
    // not with a hint, a skip, `min` / `max`, `showRecordId` or a collation
    // the `_id` index does not have, which scan the index.
    if let (true, Some(("_id", value))) = (
        q.return_key && q.hint == Hint::None && q.skip == 0 && !q.min_max && !q.show_record_id,
        point_lookup(q.canonical),
    ) {
        let id_index = catalog.iter().any(|ix| {
            ix.plain
                && ix.key.len() == 1
                && ix.position("_id") == Some(0)
                && !collation_differs(ix, q.collation)
        });
        if id_index {
            let mut node = Node::IdHack(value.clone());
            let sort_key = q.projection.is_some_and(|p| {
                p.values()
                    .any(|v| secantus_core::projection::meta_spec(v) == Some("sortKey"))
            });
            if q.sort.is_some_and(|s| !s.is_empty()) && sort_key {
                node = Node::SortKeyGenerator(Box::new(node));
            }
            return Node::ReturnKey(Box::new(node));
        }
    }
    let simple = q.hint == Hint::None && q.skip == 0 && !q.min_max && !q.return_key;
    if let (true, Some((path, value))) = (simple && !q.show_record_id, point_lookup(q.canonical)) {
        // A clustered collection's `_id` lookup: not under a batch size or a
        // collation of its own, which scan the one `_id` instead (measured
        // 8.2.11, 2026-11-26).
        if let Some(cluster) = cluster
            .as_ref()
            .filter(|c| path == "_id" && !q.batch_size && !collation_differs(c, q.collation))
        {
            return Node::Express {
                index: cluster.clone(),
                value: value.clone(),
            };
        }
        // `getIndexForExpressEquality`: of the plain indexes keyed first by
        // the field, whose collation serves the value and whose partial
        // filter the query implies, those that are unique on that field
        // alone, or all of them under `limit: 1`; the one with the fewest
        // keys, the first of equals (mongod r8.2.11,
        // `plan_executor_express.cpp`).
        // An `_id` lookup is `IdPointQueryEligible` whatever its sort or
        // simple projection; any other field's needs neither.
        let bare = path == "_id"
            || (q.projection.is_none_or(|p| p.is_empty()) && q.sort.is_none_or(|s| s.is_empty()));
        let mut index: Option<&Arc<IndexInfo>> = None;
        for ix in catalog.iter().filter(|ix| {
            bare && ix.plain
                && ix.clustered.is_none()
                && ix.position(path) == Some(0)
                && ix.partial.as_ref().is_none_or(|p| (q.implies)(p))
                && !(collation_differs(ix, q.collation)
                    && matches!(value, Bson::String(_) | Bson::Document(_)))
        }) {
            let eligible = (ix.unique && ix.key.len() == 1) || q.limit == 1;
            if eligible && index.is_none_or(|best| best.key.len() > ix.key.len()) {
                index = Some(ix);
            }
        }
        if let Some(index) = index {
            if q.batch_size && path == "_id" {
                return Node::IdHack(value.clone());
            }
            if !q.batch_size {
                return Node::Express {
                    index: index.clone(),
                    value: value.clone(),
                };
            }
        }
    }
    wrap(access(q, catalog, cluster.as_ref()), q)
}

/// Whether the access scans a clustered collection between two `_id`s.
fn bounded(a: &Access) -> bool {
    matches!(a.scan, Node::CollScan { range: Some(_), .. })
}

/// What one clause of a conjunction says of a clustered collection's scan.
struct RidClause {
    range: RidRange,
    /// The range decides the clause: the scan does not recheck it.
    decided: bool,
    /// Some comparison of it bounds the scan by a value no collation
    /// orders: mongod's `hasCompatibleCollation`, without which a scan
    /// under another collation than the table's provides no sort.
    ordered: bool,
}

/// The `_id` range one clause of a conjunction bounds a clustered
/// collection's scan to, and whether the clause is decided by it (the scan
/// then does not recheck it): mongod's `handleRIDRangeScan` reads a
/// comparison of `_id` to a value as bounds, and an `$in` as the bounds of
/// its first and last value, rechecked (measured 8.2.11, 2026-11-26).
///
/// A value that holds a string, at any depth, is ordered by the query's
/// collation where that is not the table's (`collated`), so it bounds the
/// scan by its whole type, both ends included, whatever the comparison; an
/// `$in` then spans what its values bound, and an `$expr` comparison bounds
/// nothing. A value without a string (`{a: 1}`, `[1]`) bounds it as ever
/// (measured 8.2.11, 2026-12-01, RM-915).
fn rid_clause(clause: &Document, collated: bool) -> Option<RidClause> {
    let (path, pred) = clause.iter().next().filter(|_| clause.len() == 1)?;
    if path != "_id" {
        return None;
    }
    let pred = pred.as_document()?;
    let stringy = |v: &Bson| collated && super::bounds::has_string(v);
    let mut range: Option<RidRange> = None;
    let mut decided = true;
    let mut ordered = !collated;
    for (op, v) in pred {
        let across_types = op.starts_with("$_internalExpr");
        let op = match op.as_str() {
            "$_internalExprEq" => "$eq",
            "$_internalExprGt" => "$gt",
            "$_internalExprGte" => "$gte",
            "$_internalExprLt" => "$lt",
            "$_internalExprLte" => "$lte",
            other => other,
        };
        let one = match (op, v) {
            (_, Bson::RegularExpression(_)) => return None,
            ("$eq" | "$gt" | "$gte" | "$lt" | "$lte", v) if stringy(v) => {
                if across_types {
                    return None;
                }
                rid_type(v)?
            }
            // Under a collation of the query's own, mongod 8.2.11 prints
            // the number bracket's start, the double NaN, as the `minRecord`
            // of an `$eq` of Decimal128 NaN (RM-1091).
            ("$eq", v @ Bson::Decimal128(_))
                if collated && secantus_core::query::is_nan_bson(v) =>
            {
                RidRange {
                    keyed: Default::default(),
                    min: Bson::Double(f64::NAN),
                    min_incl: true,
                    max: v.clone(),
                    max_incl: true,
                }
            }
            ("$eq", v) => RidRange {
                keyed: Default::default(),
                min: v.clone(),
                min_incl: true,
                max: v.clone(),
                max_incl: true,
            },
            ("$gt" | "$gte" | "$lt" | "$lte", Bson::Null) if !across_types => RidRange {
                keyed: Default::default(),
                min: Bson::Null,
                min_incl: true,
                max: Bson::Null,
                max_incl: true,
            },
            ("$gt" | "$gte" | "$lt" | "$lte", v)
                if !(across_types && matches!(v, Bson::Array(_))) =>
            {
                let incl = matches!(op, "$gte" | "$lte");
                let own = if matches!(op, "$gt" | "$gte") {
                    RidRange {
                        keyed: Default::default(),
                        min: v.clone(),
                        min_incl: incl,
                        max: Bson::MaxKey,
                        max_incl: true,
                    }
                } else {
                    RidRange {
                        keyed: Default::default(),
                        min: Bson::MinKey,
                        min_incl: true,
                        max: v.clone(),
                        max_incl: incl,
                    }
                };
                // An `$expr` comparison holds across types: its other end is
                // open (measured 8.2.11; bounding it by the operand's type
                // lost the rows of every other). A query's is held to its
                // type bracket, and kept when that leaves nothing (`$gt:
                // Infinity`), which an index's intervals drop. NaN is a
                // number like any other here (RM-822, RM-853).
                if across_types {
                    own
                } else if matches!(v, Bson::MinKey | Bson::MaxKey) {
                    // mongod 8.2.11 bounds a comparison to MinKey or MaxKey
                    // by that one value at both ends, and does not recheck
                    // it: `{_id: {$gt: MinKey}}` reads nothing (RM-949).
                    RidRange {
                        keyed: Default::default(),
                        min: v.clone(),
                        min_incl: incl,
                        max: v.clone(),
                        max_incl: incl,
                    }
                } else {
                    // Where they meet, mongod prints the bracket's end.
                    tighten(rid_bracket(v)?, own)
                }
            }
            ("$in", Bson::Array(items)) => {
                if items
                    .iter()
                    .any(|i| matches!(i, Bson::RegularExpression(_)))
                {
                    return None;
                }
                decided = false;
                let mut span: Option<RidRange> = None;
                for item in items {
                    let one = if stringy(item) {
                        rid_type(item)?
                    } else {
                        RidRange {
                            keyed: Default::default(),
                            min: item.clone(),
                            min_incl: true,
                            max: item.clone(),
                            max_incl: true,
                        }
                    };
                    span = Some(match span {
                        None => one,
                        Some(s) => widen(s, one),
                    });
                }
                span?
            }
            _ => return None,
        };
        ordered |= match v {
            Bson::Array(items) if op == "$in" => !items.iter().any(stringy),
            v => !stringy(v),
        };
        // A comparison under a collation of the query's own is still
        // rechecked.
        decided &= !collated;
        range = Some(match range {
            None => one,
            Some(r) => tighten(r, one),
        });
    }
    range.map(|range| RidClause {
        range,
        decided,
        ordered,
    })
}

/// The `_id`s of the type of `v`, up to the first value of the next type.
fn rid_bracket(v: &Bson) -> Option<RidRange> {
    let (min, min_incl, max, max_incl) = match v {
        Bson::Array(_) => (
            Bson::Array(vec![]),
            true,
            Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: vec![],
            }),
            false,
        ),
        // Binary data runs from empty generic binary up to the zero
        // ObjectId, timestamps over every (t, i), code from empty code up to
        // empty code with scope (mongod 8.2.11, RM-1038).
        Bson::Binary(_) => (
            Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: vec![],
            }),
            true,
            Bson::ObjectId(bson::oid::ObjectId::from_bytes([0; 12])),
            false,
        ),
        Bson::Timestamp(_) => (
            Bson::Timestamp(bson::Timestamp {
                time: 0,
                increment: 0,
            }),
            true,
            Bson::Timestamp(bson::Timestamp {
                time: u32::MAX,
                increment: u32::MAX,
            }),
            true,
        ),
        Bson::JavaScriptCode(_) => (
            Bson::JavaScriptCode(String::new()),
            true,
            Bson::JavaScriptCodeWithScope(bson::JavaScriptCodeWithScope {
                code: String::new(),
                scope: Document::new(),
            }),
            false,
        ),
        // Code with scope is the last type before MaxKey (mongod 8.2.11,
        // RM-1091).
        Bson::JavaScriptCodeWithScope(_) => (
            Bson::JavaScriptCodeWithScope(bson::JavaScriptCodeWithScope {
                code: String::new(),
                scope: Document::new(),
            }),
            true,
            Bson::MaxKey,
            false,
        ),
        v => super::bounds::bracket(v)?,
    };
    // Numbers start at NaN, below minus infinity.
    let min = match min {
        Bson::Double(f64::NEG_INFINITY) => Bson::Double(f64::NAN),
        min => min,
    };
    Some(RidRange {
        keyed: Default::default(),
        min,
        min_incl,
        max,
        max_incl,
    })
}

/// The type of a value another collation orders, both ends included: the
/// scan reads the first value of the next type too, and its filter drops it.
fn rid_type(v: &Bson) -> Option<RidRange> {
    Some(RidRange {
        keyed: Default::default(),
        min_incl: true,
        max_incl: true,
        ..rid_bracket(v)?
    })
}

/// The range from the lower start of two inclusive ranges to the higher end.
fn widen(a: RidRange, b: RidRange) -> RidRange {
    use std::cmp::Ordering::{Greater, Less};
    RidRange {
        keyed: Default::default(),
        min: match super::bounds::cmp(&b.min, &a.min) {
            Less => b.min,
            _ => a.min,
        },
        min_incl: true,
        max: match super::bounds::cmp(&b.max, &a.max) {
            Greater => b.max,
            _ => a.max,
        },
        max_incl: true,
    }
}

/// The range both ranges hold: the higher start, the lower end, the
/// exclusive one where they meet.
fn tighten(a: RidRange, b: RidRange) -> RidRange {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let (min, min_incl) = match super::bounds::cmp(&a.min, &b.min) {
        Greater => (a.min, a.min_incl),
        Less => (b.min, b.min_incl),
        Equal => (a.min, a.min_incl && b.min_incl),
    };
    let (max, max_incl) = match super::bounds::cmp(&a.max, &b.max) {
        Less => (a.max, a.max_incl),
        Greater => (b.max, b.max_incl),
        Equal => (a.max, a.max_incl && b.max_incl),
    };
    RidRange {
        keyed: Default::default(),
        min,
        min_incl,
        max,
        max_incl,
    }
}

/// A scan of the clustered collection `cluster` for a conjunction: between
/// the `_id`s it names, when it names any, with the rest of the conjunction
/// as its filter (an `$and` of what is left, as mongod prints it when the
/// bounds took some clause away), in the direction of the sort on `_id` it
/// returns, or `backward` where that is given. `None`: no `_id` bounds the
/// scan, and no sort on it asks for it.
fn clustered_scan(
    parts: &[Document],
    q: &Query,
    cluster: &Arc<IndexInfo>,
    backward: Option<bool>,
) -> Option<Access> {
    let collated = collation_differs(cluster, q.collation);
    let mut range: Option<RidRange> = None;
    let mut kept: Vec<Document> = Vec::new();
    let mut ordered = !collated;
    for part in parts {
        match rid_clause(part, collated) {
            Some(RidClause {
                range: one,
                decided,
                ordered: o,
            }) => {
                ordered |= o;
                range = Some(match range {
                    None => one,
                    Some(r) => tighten(r, one),
                });
                if !decided {
                    kept.push(part.clone());
                }
            }
            None => kept.push(part.clone()),
        }
    }
    // `min` (inclusive) and `max` (exclusive) set the scan's ends where
    // they are tighter than the filter's (mongod 8.2.11: `{_id: {$gt: 3}}`
    // with `min({_id: 2})` is `minRecord: 3`); an end not given stays open.
    if let Some((lo, hi)) = q.clustered_ends {
        ordered |= [lo, hi]
            .into_iter()
            .flatten()
            .any(|v| !super::bounds::has_string(v));
        let given = RidRange {
            keyed: Default::default(),
            min: lo.cloned().unwrap_or(Bson::MinKey),
            min_incl: true,
            max: hi.cloned().unwrap_or(Bson::MaxKey),
            max_incl: false,
        };
        range = Some(match range {
            None => given,
            Some(r) => tighten(r, given),
        });
    }
    // The sort on `_id` the scan returns, in the order it reads: not where
    // the query's collation would order the `_id`s it reads otherwise
    // (measured 8.2.11, 2026-12-01, RM-915).
    let sort_on_id = sort_of(q).filter(|_| ordered).and_then(|s| {
        match s.iter().collect::<Vec<_>>().as_slice() {
            [(path, dir)] if *path == "_id" => crate::util::as_i64(dir),
            _ => None,
        }
    });
    let backward_by_sort = sort_on_id.map(|d| d < 0);
    if range.is_none() && sort_on_id.is_none() && backward.is_none() {
        return None;
    }
    // Under the collection's own collation the RecordIds are the `_id`s'
    // collation keys: the scan runs, and prints, its ends as keys too.
    if !collated {
        if let Some(r) = range.as_mut() {
            r.keyed = super::node::KeyedBy(cluster.collation.clone().map(Box::new));
        }
    }
    let filter = match range {
        // Nothing bounds it: the whole of the filter, as any scan's.
        None => assemble(parts.to_vec()),
        Some(_) => {
            let kept: Vec<Document> = kept.into_iter().filter(|c| !is_expr_twin(c)).collect();
            if parts.len() == 1 {
                kept.into_iter().next()
            } else if kept.is_empty() {
                None
            } else {
                Some(doc! { "$and": kept.into_iter().map(Bson::Document).collect::<Vec<_>>() })
            }
        }
    };
    Some(Access {
        scan: Node::CollScan {
            filter: filter.map(Arc::new),
            // The direction follows the sort only where the query's
            // collation is the table's (`determineClusteredScanDirection`,
            // r8.2.11): beside another one the scan reads forward though
            // the sort is taken as provided (measured 8.2.11, RM-1039).
            backward: backward
                .or(backward_by_sort.filter(|_| !collated))
                .unwrap_or(false),
            range,
            oplog: None,
        },
        fetch_filter: None,
        indexed: false,
        index: None,
        // A `$natural` hint that reads the way the sort asks keeps the
        // sort (mongod 8.2.11, RM-1040); one that reads against it does not.
        sorted: backward_by_sort.is_some_and(|b| backward.is_none_or(|h| h == b)),
        subplan: false,
    })
}

/// The clustered key of a catalog, and the indexes beside it.
fn split_cluster(
    catalog: &[Arc<IndexInfo>],
) -> (
    Option<Arc<IndexInfo>>,
    std::borrow::Cow<'_, [Arc<IndexInfo>]>,
) {
    let Some(at) = catalog.iter().position(|ix| ix.clustered.is_some()) else {
        return (None, std::borrow::Cow::Borrowed(catalog));
    };
    let rest = catalog
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != at)
        .map(|(_, ix)| ix.clone())
        .collect();
    (Some(catalog[at].clone()), std::borrow::Cow::Owned(rest))
}

/// Whether mongod's planner runs `projection` below a blocking sort by
/// `sort`, so the sort orders the projected documents (measured 8.2.11,
/// 2026-11-09): a projection that computes nothing -- every leaf an include
/// or exclude flag, a positional `$` and a dotted path included, where a
/// literal, an expression, `$slice`, `$elemMatch` or `$meta` keeps it above
/// -- and that hands on whole every path the sort orders by (`{a: 1}` hands
/// on `a.b`, `{"a.b": 1}` does not hand on `a`, `{"a.c": 0}` hands on `a.b`).
/// Whether a read's blocking sort keeps each member's metadata beside its
/// document. mongod's `canUseSimpleSort` (`planner_analysis.cpp`) takes the
/// `simple` sort, which discards all of it but the sort key, only when the
/// query depends on no metadata but `sortKey` and does not keep the
/// RecordId; otherwise the sort is `default` (measured 8.2.11, RM-472:
/// `showRecordId`, and a projection reading `{$meta: "recordId"}`,
/// `"indexKey"`, `"randVal"`, `"searchScore"` or `"geoNearDistance"`, sort
/// `default`; one reading only `{$meta: "sortKey"}` sorts `simple`).
/// `projection` is the one the plan runs (none under `returnKey`).
fn keeps_metadata(q: &Query, projection: Option<&Document>) -> bool {
    fn reads_metadata(v: &Bson) -> bool {
        match v {
            Bson::Document(d) => match d.get("$meta") {
                Some(Bson::String(kind)) if d.len() == 1 => kind != "sortKey",
                _ => d.values().any(reads_metadata),
            },
            Bson::Array(items) => items.iter().any(reads_metadata),
            _ => false,
        }
    }
    // `returnKey` keeps each member's index key, which the `simple` sort
    // would discard (measured 8.2.11, RM-566: `RETURN_KEY <- SORT default`).
    q.return_key
        || q.show_record_id
        || q.read_behind
        || projection.is_some_and(|p| p.values().any(reads_metadata))
        || sort_of(q).is_some_and(|s| s.values().any(reads_metadata))
}

/// A sort's pattern as mongod's `SORT` prints it: a `$meta` in it under a
/// made-up name (`SortPattern::serialize`; measured 8.2.11, 2026-12-28).
pub(super) fn sort_pattern(sort: &Document) -> Document {
    sort.iter()
        .enumerate()
        .map(|(at, (field, by))| match by {
            Bson::Document(_) => (format!("$computed{at}"), by.clone()),
            _ => (field.clone(), by.clone()),
        })
        .collect()
}

fn runs_below_sort(projection: &Document, sort: &Document) -> bool {
    fn leaves(spec: &Document, prefix: &str, out: &mut Vec<(String, bool)>) -> bool {
        spec.iter().all(|(k, v)| {
            let path = format!("{prefix}{k}");
            match v {
                v if secantus_core::projection::is_flag_value(v) => {
                    out.push((path, secantus_core::projection::flag_truthy(v)));
                    true
                }
                Bson::Document(d) if d.keys().all(|k| !k.starts_with('$')) => {
                    leaves(d, &format!("{path}."), out)
                }
                _ => false,
            }
        })
    }
    let mut flags = Vec::new();
    if !leaves(projection, "", &mut flags) {
        return false;
    }
    let within = |path: &str, of: &str| path == of || path.starts_with(&format!("{of}."));
    // `{_id: 1}` alone includes; beside an exclusion it only keeps `_id`.
    let inclusion = flags.iter().any(|(p, on)| *on && p != "_id")
        || flags.iter().all(|(p, on)| *on && p == "_id");
    sort.keys().all(|k| {
        if inclusion {
            let id_unnamed = !flags.iter().any(|(p, _)| p == "_id");
            (id_unnamed && within(k, "_id")) || flags.iter().any(|(p, on)| *on && within(k, p))
        } else {
            !flags
                .iter()
                .any(|(p, on)| !*on && (within(k, p) || within(p, k)))
        }
    })
}

/// Whether a scan's keys hold a sort's fields: its index and bounds.
type KeyHolds = dyn Fn(&Document, &IndexInfo, &[Vec<Interval>]) -> bool;

/// Sort, paging and projection around the scan, in mongod's nesting.
fn wrap(a: Access, q: &Query) -> Node {
    let sort = sort_of(q);
    // `returnKey` ignores the projection: mongod plans a RETURN_KEY in its
    // place (`QueryPlannerAnalysis::analyzeDataAccess`).
    let q_projection = q.projection.filter(|_| !q.return_key);
    let blocking = sort.filter(|_| !a.sorted);
    // A field the index holds provides its sort unless its own path is
    // multikey: `IndexScanNode::computeProperties` asks each path, not the
    // index (measured 8.2.11, RM-477: `{y: 1, x: 1}`, `y` multikey, sorts
    // `{x: 1}` on the keys below the FETCH).
    let in_key = |s: &Document, ix: &IndexInfo, bounds: &[Vec<Interval>]| {
        s.keys().all(|f| {
            ix.position(f).is_some_and(|at| {
                !ix.is_hashed(at) && ix.multikey_paths.get(at).is_none_or(Vec::is_empty)
            }) && provides(ix, bounds, f)
        })
    };
    // A sort on fields the index holds runs on the keys, below the fetch;
    // over an `$or` of scans, when every scan's index holds them (mongod
    // 8.2.11: `FETCH <- SORT <- OR <- IXSCAN...`).
    fn keys_hold(node: &Node, s: &Document, in_key: &KeyHolds) -> bool {
        match node {
            Node::IxScan(ix) => in_key(s, &ix.index, &ix.bounds),
            // A fetched branch carries every field (mongod 8.2.11's
            // `hasField`): an OR of it and index scans that hold the sort's
            // fields sorts below the FETCH (RM-575).
            Node::Fetch { .. } | Node::TextMatch { .. } => true,
            Node::Or(inputs) => inputs.iter().all(|i| keys_hold(i, s, in_key)),
            _ => false,
        }
    }
    let sort_on_keys = blocking.is_some_and(|s| {
        a.fetch_filter.is_none()
            && match &a.scan {
                // An `$or` of one index's predicates is one scan of their
                // intervals, planned with no `Access::index`: its keys sort
                // below the FETCH all the same (mongod 8.2.11: `SUBPLAN <-
                // FETCH <- SORT default <- IXSCAN`, RM-557).
                Node::IxScan(scan) => a
                    .index
                    .as_ref()
                    .map_or(in_key(s, &scan.index, &scan.bounds), |ix| {
                        in_key(s, ix, &scan.bounds)
                    }),
                // An OR whose every branch fetched returns documents.
                or @ Node::Or(_) => !fetched(or) && keys_hold(or, s, &in_key),
                _ => false,
            }
    });
    // A projection the scan's keys answer needs no FETCH: one index's, or
    // an `$or`'s whose every branch carries what it returns, a fetched
    // branch carrying everything (mongod 8.2.11's `analyzeProjection`:
    // `SUBPLAN <- PROJECTION_DEFAULT <- OR <- IXSCAN...`, no FETCH).
    let covered = a.indexed
        && a.fetch_filter.is_none()
        && match (&a.index, q_projection) {
            (Some(ix), Some(p)) => {
                let bounds: &[Vec<Interval>] = match &a.scan {
                    Node::IxScan(scan) => &scan.bounds,
                    _ => &[],
                };
                covers(ix, bounds, p) && blocking.is_none_or(|s| in_key(s, ix, bounds))
            }
            (None, Some(p)) => {
                !fetched(&a.scan)
                    && covers_with(p, &|f| has_field(&a.scan, f))
                    && (blocking.is_none() || sort_on_keys)
            }
            _ => false,
        };
    // A spent limit is a limit of 0: a sort keeps the documents the skip
    // takes, and nothing past them (measured 8.2.11, RM-10022: `SKIP` 5 over
    // `SORT` of 5).
    let absorbed = (q.limit > 0 || q.spent).then_some(q.limit.saturating_add(q.skip));
    let keeps_metadata = keeps_metadata(q, q_projection);
    let sort_node = |input: Node, on_keys: bool| Node::Sort {
        pattern: blocking.map(sort_pattern).unwrap_or_default(),
        limit: absorbed,
        on_keys,
        keeps_metadata,
        input: Box::new(input),
    };

    // A projection that keeps every path of a blocking sort without a limit
    // runs below it, and the sort orders what it projects (measured 8.2.11:
    // `SORT <- PROJECTION_SIMPLE <- COLLSCAN`; covered, `SORT <-
    // PROJECTION_COVERED <- IXSCAN`, the keys projected before they sort).
    let below = blocking.is_some_and(|s| {
        absorbed.is_none()
            && !q.return_key
            && !q.show_record_id
            && q_projection.is_some_and(|p| !p.is_empty() && runs_below_sort(p, s))
    });
    let keys_projected = covered && sort_on_keys && below;
    // Only one index scan's keys answer a covered projection: over an OR
    // or a SORT_MERGE of scans it is mongod's general one
    // (`produceCoveredKeyObj` wants a single leaf).
    let merged = covered && matches!(a.scan, Node::Or(_) | Node::SortMerge { .. });
    let projection = |p: &Document, input: Node| {
        if q.show_record_id {
            let mut spec = p.clone();
            spec.insert("$recordId", doc! { "$meta": "recordId" });
            return Node::Projection {
                name: "PROJECTION_DEFAULT",
                spec,
                input: Box::new(input),
            };
        }
        Node::Projection {
            name: if merged {
                "PROJECTION_DEFAULT"
            } else {
                projection_name(p, covered)
            },
            spec: p.clone(),
            input: Box::new(input),
        }
    };

    let mut node = a.scan;
    let mut skipped = q.skip == 0;
    let mut sorted = blocking.is_none();
    if a.indexed {
        if sort_on_keys && !keys_projected {
            node = sort_node(node, true);
            sorted = true;
        }
        if !skipped && sorted && a.fetch_filter.is_none() {
            node = Node::Skip(q.skip, Box::new(node));
            skipped = true;
        }
        // Under `returnKey` the keys are returned without a FETCH unless a
        // residual filter or a sort the keys do not hold reads the
        // documents (measured 8.2.11: `RETURN_KEY <- SORT <- FETCH <-
        // IXSCAN`, RM-470).
        if q.return_key {
            if a.fetch_filter.is_some() || !sorted {
                node = Node::fetch(a.fetch_filter, node);
            }
        } else if !covered && !(a.fetch_filter.is_none() && fetched(&node)) {
            // An OR whose every branch fetched returns documents already
            // (mongod 8.2.11: `SUBPLAN <- OR <- [FETCH <- IXSCAN...]`).
            node = Node::fetch(a.fetch_filter, node);
        }
    }
    let mut projected = false;
    if below && !sorted {
        if let Some(p) = q_projection {
            node = projection(p, node);
            projected = true;
        }
    }
    if !sorted {
        node = sort_node(node, keys_projected);
    }
    if !skipped {
        node = Node::Skip(q.skip, Box::new(node));
    }
    if let Some(p) = q_projection.filter(|p| !projected && !p.is_empty()) {
        node = projection(p, node);
    } else if q.show_record_id && !projected && !q.return_key {
        node = Node::Projection {
            name: "PROJECTION_DEFAULT",
            spec: doc! { "$recordId": { "$meta": "recordId" } },
            input: Box::new(node),
        };
    }
    // RETURN_KEY is the top of the plan, above its sort and skip, below a
    // limit no sort absorbed (`analyzeDataAccess`; measured 8.2.11: `RETURN_KEY
    // <- SORT <- COLLSCAN`, RM-470).
    if q.return_key {
        // A sort the index provides makes no sort keys, so a projection's
        // `{$meta: "sortKey"}` has a SORT_KEY_GENERATOR compute them
        // (measured 8.2.11: `RETURN_KEY <- SORT_KEY_GENERATOR <- IXSCAN`,
        // RM-706); a blocking SORT makes its own.
        let sort_key = q.projection.is_some_and(|p| {
            p.values()
                .any(|v| secantus_core::projection::meta_spec(v) == Some("sortKey"))
        });
        if blocking.is_none() && sort_key && q.sort.is_some_and(|s| !s.is_empty()) {
            node = super::sort_key_generator(node, None);
        }
        node = Node::ReturnKey(Box::new(node));
    }
    if (q.limit > 0 || q.spent) && (blocking.is_none() || absorbed.is_none()) {
        node = Node::Limit(q.limit, Box::new(node));
    }
    if a.subplan {
        node = Node::Subplan(Box::new(node));
    }
    node
}
