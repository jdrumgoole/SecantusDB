//! Putting a query's documents in the order mongod returns them.
//!
//! A query with no sort still comes back in an order: that of the index
//! mongod read, or of the collection. The same order decides which document
//! a `limit: 1` delete removes and which one an update without `multi`
//! changes. The store's index router picks its own way to the documents, so
//! its order is its own.
//!
//! Here the store is asked only WHICH documents match
//! (`Storage::matching_rows`), and the order comes from the plan mongod runs
//! ([`super::plan`]) walked over those documents with mongod's stage rules
//! ([`super::exec`]): an index scan returns its entries by key and then by
//! insertion, a backward scan the reverse, a multikey scan a document where
//! its first key in the bounds falls, and an `$or` its branches one after
//! another.
//!
//! A sort is the store's own comparison, as it was. The plan says only how
//! documents that compare EQUAL are left: under a limit, the order they
//! reached the sort in; without one, where mongod's sorter's `std::sort`
//! leaves them, which depends on the order every document reached it in
//! (RM-312). So a sort with no two documents equal needs no plan.
//!
//! The plan orders and never selects: a document the store matched and the
//! plan does not reach is still returned, after the rest.
//!
//! Two cases cost nothing beyond the read. The store reports the one index
//! its router read (`MatchedRows::via`); when that is the index the plan
//! scans, forward, and each document has one entry in it, the rows are
//! already in the plan's order. And a plan that scans the collection is the
//! order the rows come in.

use super::exec::{self, Env};
use super::geo;
use super::node::Node;
use super::plan::{self, Query};
use super::{catalog, parsed, resolve_hint};
use crate::storage::{Pulled, RawHint, RecordId, Storage, StorageError};
use bson::{doc, Bson, Document};
use secantus_core::collation::Collation;
use secantus_core::deadline::Pull;
use secantus_core::vars::Vars;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::sync::Arc;

/// One read of a collection.
#[derive(Clone, Copy)]
pub(crate) struct Ask<'a> {
    pub db: &'a str,
    pub coll: &'a str,
    pub filter: &'a Document,
    pub sort: Option<&'a Document>,
    pub hint: Option<RawHint<'a>>,
    pub collation: Option<&'a Collation>,
    pub vars: &'a Vars,
    /// How many documents the caller takes from the front (`skip` plus
    /// `limit`); 0 is all of them. It is part of which plan mongod keeps.
    pub limit: i64,
    /// The rest of what the read asked for, printed with a `$near` mongod
    /// cannot plan.
    pub asked: crate::near::Asked<'a>,
}

/// The largest collection read whole to count what each candidate plan
/// examines. Past it a trial reads only what the plans reach
/// ([`Lazy::reached`]).
const TRIAL_COLLECTION: usize = 2000;

pub(super) type Rows = Vec<(RecordId, Vec<u8>)>;

/// The stage under the ones that only pass documents along.
fn access(node: &Node) -> &Node {
    match node {
        Node::Projection { input, .. }
        | Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::ReturnKey(input)
        | Node::SortKeyGenerator(input)
        | Node::Subplan(input) => access(input),
        other => other,
    }
}

/// Whether the plan sorts whole documents in memory: a sort above its
/// FETCH, not one of index keys below it.
fn sorts_documents(node: &Node) -> bool {
    match access(node) {
        Node::Sort { on_keys, .. } => !on_keys,
        Node::Fetch { input, .. } => sorts_documents(input),
        _ => false,
    }
}

/// Whether the plan sorts what its scan returns.
pub(crate) fn has_sort(node: &Node) -> bool {
    match access(node) {
        Node::Sort { .. } => true,
        Node::Fetch { input, .. } => has_sort(input),
        _ => false,
    }
}

/// Whether the plan's `SORT` holds every document it is handed: one with
/// no limit, which mongod's sorter sorts with `std::sort`. A sort with a
/// limit keeps a heap of its best (section 7.075).
fn sorts_without_limit(node: &Node) -> bool {
    match access(node) {
        Node::Sort { limit, .. } => limit.is_none(),
        Node::Fetch { input, .. } => sorts_without_limit(input),
        _ => false,
    }
}

/// `arrival` (rows, in the order the plan hands them to its `SORT`) as
/// mongod's sorter leaves them. `std::sort` is not stable, so where two
/// documents that compare equal end up depends on the order every document
/// came in, not only theirs (RM-312). `order` and `tied` are the store's
/// sort of the same rows ([`Storage::sort_permutation`]): which runs of
/// equal documents there are, and in what order the runs go.
pub(super) fn std_sorted(arrival: &[usize], order: &[usize], tied: &[bool]) -> Vec<usize> {
    let mut run = vec![0usize; order.len()];
    let mut at_run = 0;
    for (at, &row) in order.iter().enumerate() {
        if at > 0 && !tied[at] {
            at_run += 1;
        }
        run[row] = at_run;
    }
    secantus_core::sorter::std_sort_order(arrival.len(), &|a, b| {
        run[arrival[a]].cmp(&run[arrival[b]])
    })
    .into_iter()
    .map(|at| arrival[at])
    .collect()
}

/// `arrival` as mongod's sorter with a limit of `k` leaves its first `k`
/// ([`secantus_core::sorter::top_k_order`]): a heap, so where equal
/// documents end up depends on every document that came (RM-860). The rows
/// it does not keep follow in `order`'s order, for the caller to cut.
pub(super) fn top_k_sorted(
    arrival: &[usize],
    order: &[usize],
    tied: &[bool],
    k: usize,
) -> Vec<usize> {
    let mut run = vec![0usize; order.len()];
    let mut at_run = 0;
    for (at, &row) in order.iter().enumerate() {
        if at > 0 && !tied[at] {
            at_run += 1;
        }
        run[row] = at_run;
    }
    let mut out: Vec<usize> = secantus_core::sorter::top_k_order(arrival.len(), k, &|a, b| {
        run[arrival[a]].cmp(&run[arrival[b]])
    })
    .into_iter()
    .map(|at| arrival[at])
    .collect();
    let mut kept = vec![false; order.len()];
    for &row in &out {
        kept[row] = true;
    }
    out.extend(order.iter().copied().filter(|&row| !kept[row]));
    out
}

/// The limit a plan's `SORT` keeps, when it has one.
fn sort_limit(node: &Node) -> Option<usize> {
    match access(node) {
        Node::Sort { limit, .. } => limit.map(|l| l as usize),
        Node::Fetch { input, .. } => sort_limit(input),
        _ => None,
    }
}

/// Whether the plan has an `$or` of scans. Its branches' filters say which
/// scan returns a document, so they are run, over whole documents.
fn has_or(node: &Node) -> bool {
    match access(node) {
        Node::Or(_) => true,
        Node::AndSorted(_) => false,
        Node::Fetch { input, .. } | Node::Sort { input, .. } | Node::TextMatch { input, .. } => {
            has_or(input)
        }
        Node::SortMerge { inputs, .. } => inputs.iter().any(has_or),
        _ => false,
    }
}

/// Whether the plan scans a compound wildcard index through its entry that
/// names no path: its keys are the leaves of whole documents, whatever the
/// fields its key pattern prints.
fn reads_wildcard_leaves(node: &Node) -> bool {
    match access(node) {
        Node::IxScan(ix) => ix
            .index
            .wildcard
            .as_ref()
            .is_some_and(|w| w.value_at.is_some()),
        Node::Fetch { input, .. } | Node::Sort { input, .. } | Node::TextMatch { input, .. } => {
            reads_wildcard_leaves(input)
        }
        Node::Or(inputs)
        | Node::TextOr(inputs)
        | Node::AndSorted(inputs)
        | Node::SortMerge { inputs, .. } => inputs.iter().any(reads_wildcard_leaves),
        _ => false,
    }
}

/// The top-level fields the plan's index scans read, into `out`.
fn key_fields(node: &Node, out: &mut BTreeSet<String>) {
    match access(node) {
        Node::IxScan(ix) => {
            for field in ix.index.key.keys() {
                out.insert(field.split('.').next().unwrap_or(field).to_string());
            }
        }
        Node::Fetch { input, .. } | Node::Sort { input, .. } | Node::TextMatch { input, .. } => {
            key_fields(input, out)
        }
        Node::Or(inputs)
        | Node::TextOr(inputs)
        | Node::AndSorted(inputs)
        | Node::SortMerge { inputs, .. } => inputs.iter().for_each(|n| key_fields(n, out)),
        _ => {}
    }
}

/// The plan with nothing in it that tests a document. Every row walked
/// already matches the query, so outside an `$or` a filter passes them all,
/// and a partial index holds them all: the plan then needs only the fields
/// its indexes are keyed on.
fn untested(node: &Node) -> Node {
    match access(node) {
        Node::IxScan(ix) => {
            let mut scan = ix.clone();
            scan.filter = None;
            if scan.index.partial.is_some() {
                let mut index = (*scan.index).clone();
                index.partial = None;
                scan.index = Arc::new(index);
            }
            Node::IxScan(scan)
        }
        Node::Fetch { input, .. } => Node::Fetch {
            filter: None,
            input: Box::new(untested(input)),
        },
        Node::Sort {
            pattern,
            limit,
            on_keys,
            keeps_metadata,
            input,
        } => Node::Sort {
            pattern: pattern.clone(),
            limit: *limit,
            on_keys: *on_keys,
            keeps_metadata: *keeps_metadata,
            input: Box::new(untested(input)),
        },
        Node::SortMerge {
            pattern,
            dedup,
            inputs,
        } => Node::SortMerge {
            pattern: pattern.clone(),
            dedup: *dedup,
            inputs: inputs.iter().map(untested).collect(),
        },
        other => other.clone(),
    }
}

/// Only `fields` of a stored document.
fn decode_fields(blob: &[u8], fields: &BTreeSet<String>) -> Option<Document> {
    let raw = bson::RawDocument::from_bytes(blob).ok()?;
    let mut out = Document::new();
    for elem in raw {
        let (key, val) = elem.ok()?;
        if fields.contains(key) {
            out.insert(key.to_string(), Bson::try_from(val).ok()?);
        }
    }
    Some(out)
}

/// The rows `node` returns, in the order they reach a sort or the client:
/// a sort is passed through, since the store does the sorting.
pub(super) fn reached(node: &Node, env: &Env, count: usize) -> Vec<usize> {
    let union = |inputs: &[Node]| {
        let mut seen = vec![false; count];
        let mut out = Vec::new();
        for input in inputs {
            for row in reached(input, env, count) {
                if !std::mem::replace(&mut seen[row], true) {
                    out.push(row);
                }
            }
        }
        out
    };
    match access(node) {
        Node::CollScan { backward: true, .. } => (0..count).rev().collect(),
        Node::IxScan(ix) => exec::scan_rows(ix, env),
        Node::Fetch { filter, input } => {
            let mut rows = reached(input, env, count);
            if filter.is_some() {
                rows.retain(|&r| env.matches(r, filter));
            }
            rows
        }
        Node::Sort { input, .. } => reached(input, env, count),
        Node::Or(inputs) => union(inputs),
        Node::TextOr(inputs) => env.text_or_order(union(inputs)),
        Node::TextMatch { search, input } => {
            let mut rows = reached(input, env, count);
            rows.retain(|&r| env.text_matches(r, &search.argument));
            rows
        }
        Node::Eof(_) => Vec::new(),
        and @ Node::AndSorted(_) => exec::rows(and, env),
        merge @ Node::SortMerge { .. } => exec::rows(merge, env),
        _ => (0..count).collect(),
    }
}

/// Whether a stored document matches `filter`.
pub(super) fn row_matches(blob: &[u8], filter: &Document, ask: &Ask) -> Result<bool, StorageError> {
    let doc = secantus_core::bsondoc::from_bytes(blob)
        .map_err(|e| StorageError::Internal(e.to_string()))?;
    secantus_core::query::matches(&doc, filter, ask.vars, ask.collation)
        .map_err(super::stream::fault)
}

/// Whether the plan merges sorted scans. Which of two equal documents a
/// merge hands over first depends on every document it holds, so all of
/// them are placed, not only those that compare equal.
fn has_merge(node: &Node) -> bool {
    match access(node) {
        Node::SortMerge { .. } => true,
        Node::Fetch { input, .. } | Node::Sort { input, .. } | Node::TextMatch { input, .. } => {
            has_merge(input)
        }
        Node::Or(inputs) => inputs.iter().any(has_merge),
        _ => false,
    }
}

/// Whether a stage of the plan runs a filter.
fn filtered(node: &Node) -> bool {
    match access(node) {
        Node::IxScan(ix) => ix.filter.is_some(),
        Node::Fetch { filter, input } => filter.is_some() || filtered(input),
        Node::Sort { input, .. } | Node::TextMatch { input, .. } => filtered(input),
        Node::Or(inputs)
        | Node::TextOr(inputs)
        | Node::AndSorted(inputs)
        | Node::SortMerge { inputs, .. } => inputs.iter().any(filtered),
        Node::CollScan { filter, .. } => filter.is_some(),
        _ => false,
    }
}

/// The plan cache entry of a `$lookup` sub-pipeline's query after a run
/// (RM-1101). The query's single plan is multi-planned each time the cache
/// holds no active entry for its shape, and the trial's works (`workAllPlans`
/// rounds, until the plan has handed over `need` results or run out) set
/// the entry (`plan_cache::forced_set`). An active entry's plan runs under
/// `CachedPlanStage::pickBestPlan`, within ten times its works
/// (`internalQueryCacheEvictionRatio`); one that does not hand over `need`
/// results or run out by then is deactivated and the query planned again.
/// A collection too large to read whole, or a stage this does not step,
/// leaves the entry as constant works would.
#[allow(clippy::too_many_arguments)]
pub(crate) fn settle_forced(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    shape: &str,
    vars: &secantus_core::vars::Vars,
    collation: Option<&Collation>,
    plan: &Node,
    need: i64,
    forced: super::plan_cache::Forced,
) {
    use super::plan_cache::{forced_deactivate, forced_set, Forced};
    if forced == Forced::Unplaced {
        return;
    }
    let solution = super::plan_cache::solution_hash(&plan::solution(plan));
    let docs = storage
        .collection_at_most(db, coll, TRIAL_COLLECTION)
        .ok()
        .flatten()
        .and_then(|all| {
            all.iter()
                .map(|(_, blob)| secantus_core::bsondoc::from_bytes(blob.as_slice()).ok())
                .collect::<Option<Vec<Document>>>()
        });
    let works = docs.as_ref().and_then(|docs| {
        let env = env_for(docs, vars, collation, storage, db, coll);
        if let Forced::Cached(works) = forced {
            let (done, _) = super::trial::within(plan, &env, need, works.saturating_mul(10))?;
            if done {
                return Some(None);
            }
            forced_deactivate(storage, db, coll, shape);
            super::replanned(plan);
        }
        let out = super::trial::run(std::slice::from_ref(plan), &env, need, docs.len(), false)?;
        Some(Some(out.works))
    });
    match works {
        // The cached plan served the run.
        Some(None) => {}
        Some(Some(works)) => forced_set(storage, db, coll, shape, works, solution),
        // No works known: a trial leaves what constant works would.
        None if forced == Forced::Trial => forced_set(storage, db, coll, shape, 0, solution),
        None => {}
    }
}

fn env_for<'a>(
    docs: &'a [Document],
    vars: &'a secantus_core::vars::Vars,
    collation: Option<&'a Collation>,
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Env<'a> {
    Env {
        ends: (None, None),
        rids: None,
        whole: None,
        failed: None,
        vars: Some(vars),
        docs,
        collation,
        skip: 0,
        limit: 0,
        multi: true,
        upsert: false,
        returns: false,
        upsert_returns: false,
        known: None,
        query: None,
        clustered: exec::is_clustered(storage, db, coll),
    }
}

/// Where the plan puts each document of the whole collection it returns,
/// by RecordId. `None`: the collection is too large to read for it, or a
/// document does not decode.
fn merge_ranks(
    storage: &dyn Storage,
    ask: &Ask,
    plan: &Node,
) -> Result<Option<std::collections::HashMap<RecordId, usize>>, StorageError> {
    let Some(all) = storage.collection_at_most(ask.db, ask.coll, TRIAL_COLLECTION)? else {
        return Ok(None);
    };
    let docs: Option<Vec<Document>> = all
        .iter()
        .map(|(_, blob)| secantus_core::bsondoc::from_bytes(blob.as_slice()).ok())
        .collect();
    let Some(docs) = docs else {
        return Ok(None);
    };
    let env = Env {
        ends: (None, None),
        rids: None,
        whole: None,
        failed: None,
        vars: Some(ask.vars),
        docs: &docs,
        collation: ask.collation,
        skip: 0,
        limit: 0,
        multi: true,
        upsert: false,
        returns: false,
        upsert_returns: false,
        known: None,
        query: None,
        clustered: exec::is_clustered(storage, ask.db, ask.coll),
    };
    Ok(Some(
        reached(plan, &env, docs.len())
            .into_iter()
            .enumerate()
            .map(|(rank, at)| (all[at].0.clone(), rank))
            .collect(),
    ))
}

/// Whether rows the router read through index `via` are in the plan's
/// order as they stand: the plan scans that index forward, and a document
/// has one entry inside the scan.
fn already_in_order(plan: &Node, via: &str) -> bool {
    let scan = match access(plan) {
        Node::Fetch { input, .. } => access(input),
        other => other,
    };
    let Node::IxScan(ix) = scan else {
        return false;
    };
    if ix.index.name != via || ix.backward {
        return false;
    }
    if !ix.index.is_multikey() {
        return true;
    }
    // A multikey index: each field is one value that is in the entries as
    // mongod holds it (a null or an array is not, see `values_at`).
    ix.bounds.iter().all(|list| {
        matches!(list.as_slice(), [one] if one.is_point()
            && !matches!(one.lo, Bson::Null | Bson::Undefined | Bson::Array(_) | Bson::Document(_)))
    })
}

/// The documents a trial of candidate plans runs over, read the first time
/// one needs them: the whole of a small collection, or of a large one what
/// each candidate's scans read from the store in the works asked for, as
/// mongod's trial reads only what its plans reach.
///
/// When which documents match is known, the candidates' filters are not
/// run and the documents need only their indexed fields. A partial index
/// tests a filter of its own, on whole documents.
struct Lazy<'a> {
    storage: &'a dyn Storage,
    ask: &'a Ask<'a>,
    /// What the query matches; `None` when it was not read first (a write
    /// of many tried before it writes, RM-390): the trial then runs the
    /// filters itself, as mongod's does.
    rows: Option<&'a Rows>,
    /// The trial needs whole documents and runs every filter: the matched
    /// set is not known, some index is partial (it tests a filter of its
    /// own), the query is a rooted `$or`, whose branches are each tried
    /// against their own filter, or it sorts, and a sort counts the bytes
    /// of what it holds.
    partial: bool,
    /// The top-level fields the indexes are keyed on.
    fields: BTreeSet<String>,
    /// The whole collection, when it is small (or a plan's scan cannot be
    /// read from the store a work at a time).
    whole: OnceCell<Whole>,
}

/// A collection's documents, and for each whether the query matches it
/// (absent when a partial index has its own filter to run).
type Loaded = (Vec<Document>, Option<Vec<bool>>);

/// What [`Lazy`] holds of the whole collection.
enum Whole {
    All(Loaded),
    /// Too large to read whole for a trial.
    Large,
    /// Not to hand.
    Unread,
}

impl<'a> Lazy<'a> {
    /// The collection of `ask`, whose query matches `rows` (`None`: not
    /// known), for a trial of the plans over `catalog`.
    fn new(
        storage: &'a dyn Storage,
        ask: &'a Ask<'a>,
        rows: Option<&'a Rows>,
        catalog: &[Arc<super::IndexInfo>],
        canonical: &Document,
    ) -> Lazy<'a> {
        Lazy {
            storage,
            ask,
            rows,
            partial: rows.is_none()
                || catalog.iter().any(|ix| ix.partial.is_some())
                || (canonical.len() == 1 && canonical.contains_key("$or"))
                || ask.sort.is_some_and(|s| !s.is_empty()),
            fields: catalog
                .iter()
                .flat_map(|ix| ix.key.keys())
                .map(|field| field.split('.').next().unwrap_or(field).to_string())
                .collect(),
            whole: OnceCell::new(),
        }
    }
}

impl Lazy<'_> {
    /// `all` (RecordId, document) decoded as the trial reads them.
    fn decode(&self, all: &[(RecordId, Vec<u8>)]) -> Option<Loaded> {
        let docs: Option<Vec<Document>> = all
            .iter()
            .map(|(_, blob)| {
                if self.partial {
                    secantus_core::bsondoc::from_bytes(blob.as_slice()).ok()
                } else {
                    decode_fields(blob, &self.fields)
                }
            })
            .collect();
        if self.partial {
            return Some((docs?, None));
        }
        let matched: BTreeSet<RecordId> = self
            .rows
            .into_iter()
            .flatten()
            .map(|(recordid, _)| recordid.clone())
            .collect();
        let known: Vec<bool> = all.iter().map(|(r, _)| matched.contains(r)).collect();
        Some((docs?, Some(known)))
    }

    /// The whole collection, when it holds no more than `cap` documents.
    fn read(&self, cap: usize) -> Whole {
        let all = match self
            .storage
            .collection_at_most(self.ask.db, self.ask.coll, cap)
        {
            Ok(Some(all)) => all,
            Ok(None) if cap < usize::MAX => return Whole::Large,
            _ => return Whole::Unread,
        };
        match self.decode(&all) {
            Some(loaded) => Whole::All(loaded),
            None => Whole::Unread,
        }
    }

    fn all<'s>(&'s self, loaded: &'s Loaded) -> plan::Docs<'s> {
        plan::Docs {
            whole: None,
            vars: Some(self.ask.vars),
            docs: Cow::Borrowed(loaded.0.as_slice()),
            known: loaded.1.as_deref().map(Cow::Borrowed),
            collation: self.ask.collation,
            reach: None,
            total: Some(loaded.0.len()),
            clustered: super::exec::is_clustered(self.storage, self.ask.db, self.ask.coll),
        }
    }

    /// The documents `plans` read from the store in their first `works`
    /// works each: every entry each index scan reads, inside its bounds or
    /// not, and the first `works` documents of a collection scan. Over these
    /// the plans do what they do over the whole collection, for that many
    /// works. `Err(())`: a scan the store does not read a work at a time.
    fn reached(&self, plans: &[&Node], works: i64) -> Result<Option<plan::Docs<'_>>, ()> {
        let (db, coll) = (self.ask.db, self.ask.coll);
        let mut leaves = Vec::new();
        if !plans.iter().all(|p| trial_leaves(p, &mut leaves)) {
            return Ok(None);
        }
        let mut ended = true;
        let mut blobs: std::collections::BTreeMap<RecordId, Option<Vec<u8>>> = Default::default();
        for leaf in leaves {
            let (ix, width) = match leaf {
                Node::CollScan { backward, .. } => {
                    let want = works as usize + 1;
                    let Ok(Some(rows)) =
                        self.storage.records_after(db, coll, None, want, *backward)
                    else {
                        return Ok(None);
                    };
                    ended &= rows.len() < want;
                    for (rid, blob) in rows {
                        blobs.insert(rid, Some(blob));
                    }
                    continue;
                }
                Node::IxScan(ix) => (ix, None),
                Node::DistinctScan(ix, width, _) => (ix, Some(*width)),
                _ => return Ok(None),
            };
            match super::stream::scan_reach(self.storage, db, coll, ix, width, works) {
                Ok(Some((rids, end))) => {
                    ended &= end;
                    for rid in rids {
                        blobs.entry(rid).or_insert(None);
                    }
                }
                Ok(None) => return Err(()),
                Err(_) => return Ok(None),
            }
        }
        let missing: Vec<RecordId> = blobs
            .iter()
            .filter(|(_, b)| b.is_none())
            .map(|(rid, _)| rid.clone())
            .collect();
        if !missing.is_empty() {
            let Ok(Some(found)) = self.storage.records_by_id(db, coll, &missing) else {
                return Ok(None);
            };
            for (rid, blob) in missing.iter().zip(found) {
                match blob {
                    Some(blob) => blobs.insert(rid.clone(), Some(blob)),
                    None => blobs.remove(rid),
                };
            }
        }
        let all: Vec<(RecordId, Vec<u8>)> = blobs
            .into_iter()
            .filter_map(|(rid, blob)| Some((rid, blob?)))
            .collect();
        let Some((docs, known)) = self.decode(&all) else {
            return Ok(None);
        };
        // The collection's size sets a trial's length only past
        // `internalQueryPlanEvaluationWorks`.
        let total = if works >= super::trial::max_works(0) {
            match self.storage.collection_count_at_most(db, coll, usize::MAX) {
                Ok(Some(n)) => Some(n),
                _ => return Ok(None),
            }
        } else {
            None
        };
        Ok(Some(plan::Docs {
            whole: None,
            vars: Some(self.ask.vars),
            docs: Cow::Owned(docs),
            known: known.map(Cow::Owned),
            collation: self.ask.collation,
            reach: (!ended).then_some(works),
            total,
            clustered: super::exec::is_clustered(self.storage, self.ask.db, self.ask.coll),
        }))
    }
}

/// The scans and collection scans `node`'s trial reads, into `out`; `false`
/// for a stage the trial does not step (`trial::Stage::new`).
fn trial_leaves<'n>(node: &'n Node, out: &mut Vec<&'n Node>) -> bool {
    match node {
        Node::IxScan(_) | Node::CollScan { .. } | Node::DistinctScan(..) => {
            out.push(node);
            true
        }
        Node::Fetch { input, .. }
        | Node::Sort { input, .. }
        | Node::TextMatch { input, .. }
        | Node::Projection { input, .. }
        | Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::ReturnKey(input)
        | Node::SortKeyGenerator(input)
        | Node::Subplan(input) => trial_leaves(input, out),
        Node::Or(inputs)
        | Node::TextOr(inputs)
        | Node::AndSorted(inputs)
        | Node::SortMerge { inputs, .. } => inputs.iter().all(|n| trial_leaves(n, out)),
        _ => false,
    }
}

impl plan::Whole for Lazy<'_> {
    fn docs(&self, plans: &[&Node], works: i64) -> Option<plan::Docs<'_>> {
        match self.whole.get_or_init(|| self.read(TRIAL_COLLECTION)) {
            Whole::All(loaded) => return Some(self.all(loaded)),
            Whole::Unread => return None,
            Whole::Large => {}
        }
        match self.reached(plans, works) {
            Ok(docs) => docs,
            // A scan the store cannot read a work at a time: the trial runs
            // over the whole collection, read for it alone.
            Err(()) => match self.read(usize::MAX) {
                Whole::All(loaded) => {
                    let docs = loaded.0.len();
                    let known = loaded.1.map(Cow::Owned);
                    Some(plan::Docs {
                        whole: None,
                        vars: Some(self.ask.vars),
                        docs: Cow::Owned(loaded.0),
                        known,
                        collation: self.ask.collation,
                        reach: None,
                        total: Some(docs),
                        clustered: super::exec::is_clustered(
                            self.storage,
                            self.ask.db,
                            self.ask.coll,
                        ),
                    })
                }
                _ => None,
            },
        }
    }
}

/// An explain's trial (RM-610): over what the candidate plans reach, read
/// from the store, as mongod's is; `fallback` when the plans' scans cannot
/// be read so.
pub(crate) struct Reaching<'a> {
    lazy: Lazy<'a>,
    fallback: &'a dyn plan::Whole,
}

impl<'a> Reaching<'a> {
    /// `None` when the trial cannot run the filters itself
    /// ([`trial_runs_filters`]).
    pub(crate) fn new(
        storage: &'a dyn Storage,
        ask: &'a Ask<'a>,
        query: &Query,
        catalog: &[Arc<super::IndexInfo>],
        canonical: &Document,
        fallback: &'a dyn plan::Whole,
    ) -> Option<Reaching<'a>> {
        (can_fail(ask.filter) || trial_runs_filters(ask, query, catalog)).then(|| Reaching {
            lazy: Lazy::new(storage, ask, None, catalog, canonical),
            fallback,
        })
    }
}

impl plan::Whole for Reaching<'_> {
    fn docs(&self, plans: &[&Node], works: i64) -> Option<plan::Docs<'_>> {
        self.lazy
            .docs(plans, works)
            .or_else(|| self.fallback.docs(plans, works))
    }
}

/// The indexes `ask` may be planned over: the collection's, or the ones an
/// index filter set for its shape leaves.
pub(crate) fn ask_catalog(
    storage: &dyn Storage,
    ask: &Ask,
) -> Result<Vec<std::sync::Arc<super::IndexInfo>>, StorageError> {
    let catalog = catalog(storage, ask.db, ask.coll, None)?;
    Ok(crate::index_filters::apply(
        storage,
        ask.db,
        ask.coll,
        ask.filter,
        ask.sort,
        ask.asked.projection,
        ask.collation,
        catalog,
    )
    .0)
}

/// The collection's indexes as the planner sees them, before any index
/// filter: what mongod's plan cache discriminates by and is cleared with.
fn catalog_of(
    storage: &dyn Storage,
    ask: &Ask,
) -> Result<Vec<Arc<super::IndexInfo>>, StorageError> {
    catalog(storage, ask.db, ask.coll, None)
}

/// mongod's plan cache as one read of a command consults and writes it
/// (`super::plan_cache`).
struct ReadCache<'a> {
    storage: &'a dyn Storage,
    place: super::plan_cache::Place<'a>,
    ask: &'a Ask<'a>,
    /// The query as parsed, which a rooted `$or`'s branches are found in.
    canonical: Document,
    catalog: Vec<Arc<super::IndexInfo>>,
    index_filter_set: bool,
    /// The read has consulted and written the cache already: it now only
    /// reads back the plans chosen.
    read_only: std::cell::Cell<bool>,
    /// The plan the read chose for each key (the query's, and a rooted
    /// `$or`'s branches').
    chosen: std::cell::RefCell<std::collections::HashMap<String, String>>,
}

impl<'a> ReadCache<'a> {
    /// `None` for a read that keeps no plan cache: one made to learn
    /// about the plan, or of a collection with no UUID.
    fn new(
        storage: &'a dyn Storage,
        ask: &'a Ask<'a>,
        canonical: Document,
        catalog: Vec<Arc<super::IndexInfo>>,
    ) -> Result<Option<ReadCache<'a>>, StorageError> {
        if !ask.asked.cached {
            return Ok(None);
        }
        let Ok(uuid) = storage.collection_uuid(ask.db, ask.coll) else {
            return Ok(None);
        };
        let index_filter_set = crate::index_filters::apply(
            storage,
            ask.db,
            ask.coll,
            ask.filter,
            ask.sort,
            ask.asked.projection,
            ask.collation,
            Vec::new(),
        )
        .1;
        Ok(Some(ReadCache {
            storage,
            place: super::plan_cache::Place {
                store: store_address(storage),
                db: ask.db,
                coll: ask.coll,
                uuid,
                catalog: super::plan_cache::fingerprint(storage, ask.db, ask.coll, &catalog)?,
            },
            ask,
            canonical,
            catalog,
            index_filter_set,
            read_only: std::cell::Cell::new(false),
            chosen: Default::default(),
        }))
    }
}

/// A read's consultation of mongod's plan cache: the query mongod plans --
/// its skip, limit and projection as the command gave them -- through the
/// cache, as mongod plans it before reading anything, whatever the read
/// then finds. `rows`: what the query matches, `None` when it is not read
/// yet, for a filter that can fail as it is read ([`can_fail`]). The hook it hands back reads
/// the plans it chose: the order is then worked out with them.
fn consult<'a>(
    storage: &'a dyn Storage,
    ask: &'a Ask<'a>,
    rows: Option<&Rows>,
) -> Result<Option<ReadCache<'a>>, StorageError> {
    if !ask.asked.cached || ask.hint.is_some() {
        return Ok(None);
    }
    let catalog = ask_catalog(storage, ask)?;
    let canonical = parsed::parsed_query_under(ask.filter, ask.collation);
    let implied = super::plan::answered_once(|partial: &Document| {
        storage.query_implies_partial(ask.filter, partial)
    });
    let query = |trial| Query {
        canonical: &canonical,
        sort: ask.sort,
        projection: ask.asked.projection,
        skip: ask.asked.skip,
        limit: ask.asked.limit,
        spent: false,
        hint: plan::Hint::None,
        collation: ask.collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: ask.asked.no_fields,
        projected: projected(ask),
        read_behind: false,
        wanted: None,
        sbe: ask.asked.sbe,
        implies: &implied,
        oplog: plan::OplogRead::of(ask.db, ask.coll, false),
        trial,
    };
    // One plan is all mongod has: it caches nothing.
    if !plan::contested(&query(None), &catalog) {
        return Ok(None);
    }
    let full = catalog_of(storage, ask)?;
    let Some(hook) = ReadCache::new(storage, ask, canonical.clone(), full)? else {
        return Ok(None);
    };
    let whole = Lazy::new(storage, ask, rows, &catalog, &canonical);
    let trial = plan::Trial {
        total: None,
        matched: rows.map(Vec::len),
        whole: &whole,
        ranked: Default::default(),
        cache: Some(&hook),
        cached_ran: Default::default(),
        failure: plan::Failure::watching(rows.is_none()),
    };
    let chosen = plan::plan(&query(Some(&trial)), &catalog);
    trial.failure.check()?;
    note_ran(ask, &chosen);
    // A contested read ran the cache's active plan, or a trial's winner.
    let from_plan_cache = trial.cached_ran.get();
    crate::opdebug::note_planned(crate::opdebug::Planned {
        from_multi_planner: !from_plan_cache,
        from_plan_cache,
    });
    hook.read_only.set(true);
    Ok(Some(hook))
}

/// The plan cache and a trial over the collection for the read of an
/// aggregate's `$group` mongod answers from a DISTINCT_SCAN (RM-989): the
/// cache as `ask` writes it, its entry created from `ask`'s query, sort,
/// projection and distinct key. `None`: a read that keeps no plan cache.
pub(crate) fn with_group_cache<R>(
    storage: &dyn Storage,
    ask: &Ask,
    canonical: &Document,
    go: impl FnOnce(&dyn plan::CacheHook, &plan::Trial) -> R,
) -> Result<Option<R>, StorageError> {
    let Some(hook) = ReadCache::new(storage, ask, canonical.clone(), catalog_of(storage, ask)?)?
    else {
        return Ok(None);
    };
    let catalog = ask_catalog(storage, ask)?;
    let whole = Lazy::new(storage, ask, None, &catalog, canonical);
    let trial = plan::Trial {
        total: None,
        matched: None,
        whole: &whole,
        ranked: Default::default(),
        cache: None,
        cached_ran: Default::default(),
        failure: Default::default(),
    };
    let out = go(&hook, &trial);
    crate::opdebug::note_planned(crate::opdebug::Planned {
        from_multi_planner: !trial.cached_ran.get(),
        from_plan_cache: trial.cached_ran.get(),
    });
    Ok(Some(out))
}

/// A plan as the plan cache's debug information holds it: the plan's stage
/// statistics, where a projection keeps no spec (mongod 8.2.11's
/// `$planCacheStats` prints `transformBy: {}`).
fn cached_stages(mut stage: Document) -> Document {
    if stage
        .get_str("stage")
        .is_ok_and(|s| s.starts_with("PROJECTION_"))
    {
        stage.insert("transformBy", Document::new());
    }
    if let Some(Bson::Document(input)) = stage.get("inputStage").cloned() {
        stage.insert("inputStage", cached_stages(input));
    }
    if let Ok(inputs) = stage.get_array("inputStages") {
        let inputs: Vec<Bson> = inputs
            .iter()
            .map(|i| match i {
                Bson::Document(d) => Bson::Document(cached_stages(d.clone())),
                other => other.clone(),
            })
            .collect();
        stage.insert("inputStages", inputs);
    }
    stage
}

/// A store's identity within the process, for the caches kept per store.
pub(crate) fn store_address(storage: &dyn Storage) -> usize {
    storage as *const dyn Storage as *const () as usize
}

/// Whether mongod caches the plan of a query (`shouldCacheQuery`): not a
/// hinted one, nor one that matches nothing by its form, nor an empty
/// query with no sort.
fn cacheable(q: &Query) -> bool {
    if q.hint != plan::Hint::None || q.min_max {
        return false;
    }
    if q.canonical.len() == 1 && q.canonical.contains_key("$alwaysFalse") {
        return false;
    }
    !(q.canonical.is_empty() && q.sort.is_none_or(|s| s.is_empty()))
}

/// Whether the read under way is one `explain` runs, which neither follows
/// the plan cache nor leaves an entry in it.
pub(crate) fn keeps_no_cache() -> bool {
    is_uncounted() && !CACHED_ANYWAY.with(std::cell::Cell::get)
}

impl plan::CacheHook for ReadCache<'_> {
    fn lookup(&self, q: &Query) -> Option<plan::Lookup> {
        // An explained query is not one mongod caches (`shouldCacheQuery`):
        // what `explain` runs neither follows an active plan nor leaves an
        // entry. Its trial still runs, for the plan and for its errors.
        if keeps_no_cache() {
            return None;
        }
        let top = *q.canonical == self.canonical;
        // A rooted `$or`'s branch, which the subplanner plans and caches
        // as a query of its own.
        let branch = !top
            && self.canonical.len() == 1
            && self.canonical.get_array("$or").is_ok_and(|branches| {
                branches
                    .iter()
                    .any(|b| b.as_document() == Some(q.canonical))
            });
        if !(top || branch) || !cacheable(q) {
            return None;
        }
        let parts = super::cache_key::Parts {
            // A branch is planned and keyed with the query's sort too
            // (measured 8.2.11, 2026-12-05, RM-982).
            sort: q.sort,
            // A branch is keyed with the query's projection (measured
            // 8.2.11, 2026-11-08: `find(rooted $or, {b: 1, _id: 0})`).
            projection: self.ask.asked.projection,
            collation: q.collation,
            distinct: if top { self.ask.asked.distinct } else { None },
            distinct_backward: false,
            // The subplanner plans a branch in the classic engine (so `q.sbe`
            // is false for it), but keys it by whether the query runs in SBE.
            sbe: if branch { self.ask.asked.sbe } else { q.sbe },
            subplanner: branch,
        };
        let filter = if top { self.ask.filter } else { q.canonical };
        let implies = super::plan::answered_once(|partial: &Document| {
            self.storage.query_implies_partial(filter, partial)
        });
        let ix = super::cache_key::Indexability {
            catalog: &self.catalog,
            collation: q.collation,
            implies: &implies,
        };
        let key = super::cache_key::key_for(q.canonical, &parts, &ix)?;
        // Read back, the plan this read chose; else the active entry's.
        let active = if self.read_only.get() {
            self.chosen
                .borrow()
                .get(&key.key)
                .map(|sig| (sig.clone(), 0))
        } else {
            super::plan_cache::get(&self.place, &key)
                .filter(|e| e.active)
                .map(|e| (e.signature, e.works))
        };
        if !branch && !self.read_only.get() {
            if is_uncounted() {
                JOINED.with(|j| j.set(Some(active.is_some())));
            } else if active.is_some() {
                note_followed();
            }
        }
        Some(plan::Lookup {
            key,
            active,
            branch,
            trusted: self.read_only.get(),
        })
    }

    fn chose(&self, l: &plan::Lookup, signature: String) {
        if !self.read_only.get() {
            self.chosen
                .borrow_mut()
                .insert(l.key.key.clone(), signature);
        }
    }

    fn deactivate(&self, key: &super::cache_key::CacheKey) {
        if !self.read_only.get() {
            super::plan_cache::deactivate(&self.place, key);
        }
    }

    fn store(&self, l: &plan::Lookup, q: &Query, d: &plan::Decision, mode: plan::CacheMode) {
        if self.read_only.get() {
            return;
        }
        let Some(&(winner, best, winner_stats)) = d.ranked.first() else {
            return;
        };
        if mode == plan::CacheMode::Sometimes {
            let tie = d
                .ranked
                .get(1)
                .is_some_and(|(_, second, _)| (best - second).abs() < 1e-10);
            if tie || winner_stats.n_returned == 0 {
                return;
            }
        }
        let projection: Document = self
            .ask
            .asked
            .projection
            .map(|p| {
                p.iter()
                    .filter(|(k, _)| !k.starts_with('$'))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let layout = super::entry_size::LAYOUT.as_ref();
        let debug = super::plan_cache::keeps_debug_info(&self.place).then(|| {
            // A branch is created from its own clause, with the sort it was
            // planned with and the query's projection (RM-982).
            let mut created_from = if l.branch {
                let sort = q.sort.cloned().unwrap_or_default();
                doc! { "query": q.canonical.clone(), "sort": sort, "projection": projection }
            } else {
                doc! {
                    "query": self.ask.filter.clone(),
                    "sort": self.ask.sort.cloned().unwrap_or_default(),
                    "projection": projection,
                }
            };
            if let Some(c) = q.collation {
                created_from.insert("collation", c.spec().clone());
            }
            if let (false, Some(key)) = (l.branch, self.ask.asked.distinct) {
                created_from.insert("distinct", doc! { "key": key });
            }
            let bytes = |d: &Document| crate::bsondoc::to_vec(d).ok();
            let mut creation = Vec::with_capacity(d.ranked.len());
            let mut sizes = Some(Vec::with_capacity(d.ranked.len()));
            for (node, _, stats) in &d.ranked {
                let (keys, docs) = stats.totals();
                let one = doc! {
                    "nReturned": super::node::num(stats.n_returned),
                    "executionTimeMillisEstimate": 0_i32,
                    "totalKeysExamined": super::node::num(keys),
                    "totalDocsExamined": super::node::num(docs),
                    "executionStages": cached_stages(node.to_doc(Some(stats))),
                };
                match layout.and_then(|l| super::entry_size::candidate(l, &one)) {
                    Some(size) => sizes.iter_mut().for_each(|s| s.push(size)),
                    None => sizes = None,
                }
                creation.push(bytes(&one)?);
            }
            let estimated_size = layout
                .zip(sizes)
                .and_then(|(l, s)| super::entry_size::debug_info(l, &created_from, &s))
                .and_then(|n| i64::try_from(n).ok());
            Some(Arc::new(super::plan_cache::DebugInfo {
                created_from: bytes(&created_from)?,
                cached_plan: bytes(&cached_stages(winner.to_doc(None)))?,
                creation,
                scores: d.ranked.iter().map(|(_, s, _)| *s).collect(),
                estimated_size,
            }))
        });
        let debug = debug.flatten();
        let e = super::cache_key::parse(q.canonical);
        let command_shape = e
            .map(|e| {
                super::cache_key::command_shape(
                    &e,
                    if l.branch { None } else { q.sort },
                    self.ask.asked.projection,
                    q.collation,
                )
            })
            .unwrap_or_default();
        let signature = plan::signature(winner);
        let solution = plan::solution(winner);
        let estimated_size = estimated_size(q, winner, &self.catalog);
        super::plan_cache::set(
            &self.place,
            super::plan_cache::Entry {
                key: l.key.key.clone(),
                shape_hash: l.key.shape_hash,
                key_hash: l.key.key_hash,
                command_shape,
                active: false,
                works: d.works,
                reads: q.sbe,
                created: bson::DateTime::now(),
                solution_hash: super::plan_cache::solution_hash(&solution),
                signature,
                solution,
                index_filter_set: self.index_filter_set,
                estimated_size,
                debug,
            },
        );
    }
}

/// The entry's `estimatedSizeBytes`, its `DebugInfo` aside, as mongod's build
/// for this platform estimates it (`super::entry_size`). `None` -- and no field -- where no
/// build of the platform is measured, or for a plan whose
/// `PlanCacheIndexTree` this does not build: one reading anything but one
/// index, or a query with a clause outside `entry_size::tagged_tree`.
fn estimated_size(q: &Query, winner: &Node, catalog: &[Arc<super::IndexInfo>]) -> Option<i64> {
    use super::entry_size::{ClauseTag, IndexCopy};
    let layout = super::entry_size::LAYOUT?;
    let copy = |index: &super::IndexInfo| -> Option<IndexCopy> {
        if !index.plain && !index.has_hashed() {
            return None;
        }
        Some(IndexCopy {
            name: index.name.clone(),
            key: index.key.clone(),
            // The `_id` index keeps no path-level multikey metadata, nor does
            // an index with a hashed field.
            multikey: if index.name == "_id_" || index.has_hashed() {
                vec![]
            } else {
                index.multikey_paths.iter().map(Vec::len).collect()
            },
            number: catalog.iter().position(|c| c.name == index.name)?,
        })
    };
    // A DISTINCT_SCAN over the whole index (no query): mongod caches a
    // `WholeIXSoln`, its tree one node naming the index (measured 8.2.11 on
    // macOS arm64: renaming the winner's index moves the entry by two name
    // copies, the loser's by one).
    if q.canonical.is_empty() {
        if let Some(Node::DistinctScan(ix, ..)) = plan::distinct_scan_of(winner) {
            let tree = super::entry_size::TreeNode {
                entry: Some(copy(&ix.index)?),
                ..Default::default()
            };
            let size = super::entry_size::estimate(&layout, &tree)?;
            return i64::try_from(size).ok();
        }
    }
    let clauses = plan::clauses(q.canonical);
    let mut tags = vec![ClauseTag::None; clauses.len()];
    if let Some((index, tagged)) = plan::index_tags(q, winner) {
        let one = copy(&index)?;
        for i in tagged {
            *tags.get_mut(i)? = ClauseTag::One(one.clone());
        }
    } else {
        let or = plan::or_tags(q, winner)?;
        let branches = or
            .branches
            .iter()
            .map(|(ix, tagged)| Some((copy(ix)?, tagged.clone())))
            .collect::<Option<Vec<_>>>()?;
        *tags.get_mut(or.at)? = ClauseTag::Or(branches);
        for (clause, dests) in &or.pushdowns {
            let dests = dests
                .iter()
                .map(|ix| copy(ix))
                .collect::<Option<Vec<_>>>()?;
            *tags.get_mut(*clause)? = ClauseTag::Pushdown(dests);
        }
    }
    let tree = super::entry_size::tagged_tree(q.canonical, &clauses, &tags)?;
    let size = super::entry_size::estimate(&layout, &tree)?;
    i64::try_from(size).ok()
}

/// A `$lookup`'s query of the shape of `ask` left an active entry in the
/// plan cache, which gives `ask` its plan: its planning checks are a cached
/// plan's (measured 8.2.11, 2027-01-01).
fn planned_by_join(storage: &dyn Storage, ask: &Ask) {
    let hinted = ask
        .hint
        .is_some_and(|h| !matches!(h, Bson::Document(d) if d.is_empty()));
    if !ask.asked.with_stages
        && plan::checks_owed()
        && !is_uncounted()
        && !hinted
        && !ask.asked.sbe
        && ask.asked.distinct.is_none()
        && super::plan_cache::forced_active(storage, ask)
    {
        plan::plan_is_cached();
    }
}

/// A command that reads no rows in order (`count`, an `update` of many
/// documents, a `delete` of many) still plans its query as mongod does, and
/// so consults and writes the plan cache: the read is planned here and its
/// rows dropped. Nothing is read when one plan is all mongod has: a query no
/// two plans contest, or a count a COUNT_SCAN answers.
pub(crate) fn through_cache(storage: &dyn Storage, ask: &Ask) -> Result<(), StorageError> {
    if !ask.asked.cached || ask.hint.is_some() || ask.filter.is_empty() {
        return Ok(());
    }
    let catalog = ask_catalog(storage, ask)?;
    let canonical = parsed::parsed_query_under(ask.filter, ask.collation);
    let implied = super::plan::answered_once(|partial: &Document| {
        storage.query_implies_partial(ask.filter, partial)
    });
    let query = Query {
        canonical: &canonical,
        sort: ask.sort,
        projection: None,
        skip: 0,
        limit: ask.limit,
        spent: false,
        hint: plan::Hint::None,
        collation: ask.collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: ask.asked.no_fields,
        projected: projected(ask),
        read_behind: false,
        wanted: None,
        sbe: ask.asked.sbe,
        implies: &implied,
        oplog: plan::OplogRead::of(ask.db, ask.coll, false),
        trial: None,
    };
    if !plan::contested(&query, &catalog) {
        return Ok(());
    }
    // What the read finds is not used: only the plan it chose is kept.
    ordered_rows(storage, ask).map(|_| ())
}

/// `rows` in the order `order` names them.
fn placed(rows: Rows, order: Vec<usize>) -> Rows {
    let mut slots: Vec<Option<(RecordId, Vec<u8>)>> = rows.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|r| slots.get_mut(r).and_then(Option::take))
        .collect()
}

/// `rows`, in the order they reach it, as a blocking sort leaves them:
/// sorted by `ask.sort` when there is one. Documents that compare equal are
/// where `std::sort` puts them when the sort has no limit, and where the
/// top-k heap does under one (RM-860).
pub(super) fn sorted_over(
    storage: &dyn Storage,
    rows: Rows,
    ask: &Ask,
) -> Result<Rows, StorageError> {
    let Some(sort) = ask.sort else {
        return Ok(rows);
    };
    let blobs: Vec<&[u8]> = rows.iter().map(|(_, b)| b.as_slice()).collect();
    let (mut order, tied) = storage.sort_permutation(&blobs, sort, ask.collation)?;
    if tied.iter().any(|t| *t) {
        let arrival: Vec<usize> = (0..rows.len()).collect();
        order = if ask.limit == 0 {
            std_sorted(&arrival, &order, &tied)
        } else {
            top_k_sorted(&arrival, &order, &tied, ask.limit as usize)
        };
    }
    Ok(placed(rows, order))
}

/// Whether a sort is one the planner reads: every key a field, every value
/// exactly 1 or -1. mongod takes `-1.5` for a descending sort and then does
/// not read it from an index.
pub(crate) fn plain_sort(sort: &Document) -> bool {
    !sort.is_empty()
        && sort.iter().all(|(k, v)| {
            !k.starts_with('$')
                && match v {
                    Bson::Int32(n) => n.abs() == 1,
                    Bson::Int64(n) => n.abs() == 1,
                    Bson::Double(d) => d.abs() == 1.0,
                    _ => false,
                }
        })
}

/// Whether a filter names a geo query operator anywhere.
fn mentions_geo(filter: &Document) -> bool {
    fn walk(v: &Bson) -> bool {
        match v {
            Bson::Document(d) => d.iter().any(|(k, v)| {
                matches!(
                    k.as_str(),
                    "$geoWithin" | "$geoIntersects" | "$within" | "$near" | "$nearSphere"
                ) || walk(v)
            }),
            Bson::Array(items) => items.iter().any(walk),
            _ => false,
        }
    }
    filter
        .iter()
        .any(|(k, v)| matches!(k.as_str(), "$geoWithin" | "$geoIntersects" | "$within") || walk(v))
}

/// What a `find` asks of its plan beyond its query (`min` / `max`,
/// `returnKey`, `showRecordId`).
#[derive(Clone, Copy, Default)]
pub(crate) struct StreamFlags {
    pub min_max: bool,
    pub return_key: bool,
    pub show_record_id: bool,
    /// A sort of whole documents streams too (`stream::Stage::SortDocs`):
    /// everything read for the first batch, as mongod's `SORT` reads it.
    pub sorts_documents: bool,
}

/// The plan mongod runs for a `find` that a streaming cursor can read
/// (`stream::Stream`), or `None` to read it as before: a collection that
/// streams, no geo predicate or `$near`, a plan nothing contests (choosing
/// among several needs mongod's trial over the collection, which
/// [`stream_tried`] runs) and no in-memory sort. Under a collation the plan
/// is the collated one.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_plan(
    storage: &dyn Storage,
    ask: &Ask,
    skip: i64,
    limit: i64,
    projection: Option<&Document>,
    batch_size: bool,
    flags: StreamFlags,
) -> Result<Option<Node>, StorageError> {
    let planned = planned_stream(
        storage, ask, skip, limit, projection, batch_size, flags, false,
    )?;
    Ok(planned.map(|(plan, _)| plan))
}

/// What mongod's trial of a contested plan left buffered for the read
/// after it (`MultiPlanStage`, `CachedPlanStage`): the winner's results,
/// returned first, and whether the winner had run to its end.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TrialBuffer {
    /// The results the winner handed over in its trial, past its skip.
    pub results: usize,
    /// The winner ran out in its trial: it reads nothing more.
    pub ended: bool,
    /// The winner is the plan cache's active plan, run in place of the
    /// trial under mongod's CACHED_PLAN stage, which hands the buffer out.
    pub cached: bool,
}

/// [`stream_plan`] for a `find`, or an unsorted `aggregate` (RM-363), a
/// contested plan included (RM-349): mongod
/// tries the candidates over the collection when the command runs (or runs
/// the plan its plan cache holds), keeps the winner's trial results and
/// returns them first, and then reads on from where the winner stopped.
/// The trial is run here as the read through the store runs it, through
/// the plan cache, and its buffer handed back with the plan. A rooted
/// `$or`'s branches are tried one by one and their results dropped, so its
/// plan buffers nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_tried(
    storage: &dyn Storage,
    ask: &Ask,
    skip: i64,
    limit: i64,
    projection: Option<&Document>,
    batch_size: bool,
    flags: StreamFlags,
) -> Result<Option<(Node, Option<TrialBuffer>)>, StorageError> {
    planned_stream(
        storage, ask, skip, limit, projection, batch_size, flags, true,
    )
}

#[allow(clippy::too_many_arguments)]
fn planned_stream(
    storage: &dyn Storage,
    ask: &Ask,
    skip: i64,
    limit: i64,
    projection: Option<&Document>,
    batch_size: bool,
    flags: StreamFlags,
    tries: bool,
) -> Result<Option<(Node, Option<TrialBuffer>)>, StorageError> {
    planned_by_join(storage, ask);
    if !storage.can_stream(ask.db, ask.coll)? {
        return Ok(None);
    }
    if ask.sort.is_some_and(|s| !plain_sort(s)) {
        return Ok(None);
    }
    if crate::near::find_near(ask.filter)?.is_some()
        || geo::hinted_geo(storage, ask.db, ask.coll, ask.hint)?.is_some()
    {
        return Ok(None);
    }
    let catalog = ask_catalog(storage, ask)?;
    let canonical = parsed::parsed_query_under(ask.filter, ask.collation);
    let implied = super::plan::answered_once(|partial: &Document| {
        storage.query_implies_partial(ask.filter, partial)
    });
    let Ok(hint) = resolve_hint(ask.hint, &catalog) else {
        return Ok(None);
    };
    let query = Query {
        canonical: &canonical,
        sort: ask.sort,
        projection,
        skip,
        limit,
        spent: false,
        hint,
        collation: ask.collation,
        min_max: flags.min_max,
        clustered_ends: None,
        return_key: flags.return_key,
        show_record_id: flags.show_record_id,
        batch_size,
        keys_only: false,
        no_fields: ask.asked.no_fields,
        projected: projection.is_some_and(|p| !p.is_empty()) || projected(ask),
        read_behind: false,
        wanted: None,
        sbe: ask.asked.sbe,
        implies: &implied,
        oplog: plan::OplogRead::of(ask.db, ask.coll, false),
        trial: None,
    };
    let (plan, buffer) = if !flags.min_max && plan::contested(&query, &catalog) {
        // Everything below that declines a plan is settled before the
        // trial, which writes the plan cache: a read that then declined
        // would consult it a second time as it reads as before. A read that
        // takes no sort of whole documents (an `aggregate`'s, RM-363) is
        // tried only when it asks for no sort, whose plan sorts nothing.
        let sorts = flags.sorts_documents || ask.sort.is_none();
        if !tries || !sorts || mentions_geo(ask.filter) {
            return Ok(None);
        }
        // A pipeline's front that SBE runs is tried with its skip; the
        // pipeline skips for itself, so the read's plan has none.
        let front = if skip == 0 && ask.asked.sbe {
            ask.asked.skip
        } else {
            0
        };
        let paged = Query {
            skip: skip.saturating_add(front),
            limit: if front > 0 { ask.asked.limit } else { limit },
            ..query.clone()
        };
        match tried(storage, ask, &paged, &catalog, &canonical, false)? {
            Some((plan, buffer)) if front > 0 => (
                unskipped(plan, front),
                buffer.map(|b| TrialBuffer {
                    results: b.results + front as usize,
                    ..b
                }),
            ),
            Some(tried) => tried,
            None => return Ok(None),
        }
    } else {
        (plan::plan(&query, &catalog), None)
    };
    // A sort of whole documents the plan does in memory reads them all for
    // the first batch, on mongod too (`stream::Stage::SortDocs`), when the
    // caller reads it so. A sort of index keys below the FETCH streams
    // (`stream::Stage::SortKeys`).
    if sorts_documents(&plan) && !flags.sorts_documents {
        return Ok(None);
    }
    // An `$or` with a geo branch is read with each branch's geo scan
    // (RM-151), which this planner does not plan: read as before.
    if matches!(plan, Node::Subplan(_)) && mentions_geo(ask.filter) {
        return Ok(None);
    }
    // A geo index that would order a scan of the collection.
    let elsewhere = !matches!(access(&plan), Node::CollScan { .. })
        || ask
            .hint
            .is_some_and(|h| !matches!(h, Bson::Document(d) if d.is_empty()));
    if geo::scan(storage, ask.db, ask.coll, ask.filter, None, elsewhere)?.is_some() {
        return Ok(None);
    }
    Ok(Some((plan, buffer)))
}

/// `plan` without its skip of `skip`, whose documents it hands over too: a
/// limit above it takes that many more.
fn unskipped(plan: Node, skip: i64) -> Node {
    let within = |input: Box<Node>| Box::new(unskipped(*input, skip));
    match plan {
        Node::Skip(_, input) => *input,
        Node::Limit(n, input) => Node::Limit(n.saturating_add(skip), within(input)),
        Node::Projection { name, spec, input } => Node::Projection {
            name,
            spec,
            input: within(input),
        },
        Node::Fetch { filter, input } => Node::Fetch {
            filter,
            input: within(input),
        },
        other => other,
    }
}

/// The plan mongod's trial keeps for the contested `query`, run over the
/// documents the query matches now and through the plan cache, with what
/// the trial left buffered. `None`: the store does not offer the matched
/// set, or the trial cannot run over it.
pub(super) fn tried(
    storage: &dyn Storage,
    ask: &Ask,
    query: &Query,
    catalog: &[Arc<super::IndexInfo>],
    canonical: &Document,
    lazy: bool,
) -> Result<Option<(Node, Option<TrialBuffer>)>, StorageError> {
    planned_by_join(storage, ask);
    // A trial that can run the filters itself reads only what its plans
    // reach, as mongod's does (RM-610); otherwise it is given every match.
    // (`lazy`: the collection offers no matched set, as a time-series
    // collection's buckets, and its trial runs the filters itself.)
    let fails = can_fail(ask.filter);
    let lazy = lazy || fails || trial_runs_filters(ask, query, catalog);
    let rows = if lazy {
        None
    } else {
        let Some(matched) = storage.matching_rows(
            ask.db,
            ask.coll,
            &super::stream::expr_last(ask.filter),
            ask.hint,
            ask.collation,
            ask.vars,
        )?
        else {
            return Ok(None);
        };
        Some(matched.rows)
    };
    let hook = if ask.hint.is_none() {
        ReadCache::new(storage, ask, canonical.clone(), catalog_of(storage, ask)?)?
    } else {
        None
    };
    let whole = Lazy::new(storage, ask, rows.as_ref(), catalog, canonical);
    let trial = plan::Trial {
        total: None,
        matched: rows.as_ref().map(|r| r.len()),
        whole: &whole,
        ranked: Default::default(),
        cache: hook.as_ref().map(|h| h as &dyn plan::CacheHook),
        cached_ran: Default::default(),
        failure: plan::Failure::watching(fails),
    };
    let plan = plan::plan(
        &Query {
            trial: Some(&trial),
            ..query.clone()
        },
        catalog,
    );
    trial.failure.check()?;
    note_ran(ask, &plan);
    if subplanned(&plan) {
        return Ok(Some((plan, None)));
    }
    // A read through the plan cache ran its active plan, or a trial's
    // winner (`fromPlanCache`, `fromMultiPlanner`).
    if hook.is_some() {
        let from_plan_cache = trial.cached_ran.get();
        crate::opdebug::note_planned(crate::opdebug::Planned {
            from_multi_planner: !from_plan_cache,
            from_plan_cache,
        });
    }
    let buffer = trial_buffer(&trial, plan::trial_need(query));
    Ok(Some((plan, Some(buffer))))
}

/// What `trial`, which asks a plan for `need` results, left buffered: what
/// the winner returned in it, or, with no trial run (the plan cache's plan
/// ran in its place, `CachedPlanStage`, or the winner was decided by
/// counting), what a plan run until it had `need` results or ran out did.
fn trial_buffer(trial: &plan::Trial, need: i64) -> TrialBuffer {
    match trial.ranked.borrow().first() {
        Some(winner) => TrialBuffer {
            results: winner.stats.n_returned.max(0) as usize,
            ended: winner.stats.work.is_some_and(|w| w.eof),
            cached: false,
        },
        None => TrialBuffer {
            results: need as usize,
            ended: false,
            cached: trial.cached_ran.get(),
        },
    }
}

/// A plan the subplanner made of a rooted `$or`, under the stages that
/// pass its documents along.
pub(crate) fn subplanned(node: &Node) -> bool {
    match node {
        Node::Subplan(_) => true,
        Node::Projection { input, .. }
        | Node::Limit(_, input)
        | Node::Skip(_, input)
        | Node::ReturnKey(input)
        | Node::SortKeyGenerator(input)
        | Node::Sort { input, .. }
        | Node::TextMatch { input, .. } => subplanned(input),
        _ => false,
    }
}

/// A `find` with a `$near` read as mongod's ring search runs, as `getMore`
/// asks (RM-347): `None` when the read is not one the search is replayed
/// for (a sort over it, a compound index bounded otherwise than this
/// replays, a collection past what it replays), which reads whole as
/// before. Refuses the `$near` as the whole read does.
pub(crate) fn near_stream(
    storage: &dyn Storage,
    ask: &Ask,
    skip: i64,
    limit: i64,
) -> Result<Option<super::stream::Stream>, StorageError> {
    let Some(near) = crate::near::find_near(ask.filter)? else {
        return Ok(None);
    };
    let hinted = geo::check_near_hint(storage, ask.db, ask.coll, ask.hint, &near, |why| {
        near.unplannable(ask.db, ask.coll, ask.asked, why)
    })?;
    near.check_index(
        storage,
        ask.db,
        ask.coll,
        ask.asked,
        hinted.is_some(),
        ask.collation,
    )?;
    if !storage.can_stream(ask.db, ask.coll)? || ask.sort.is_some_and(|s| !s.is_empty()) {
        return Ok(None);
    }
    // A hinted scan of the whole index is no near search: read in full.
    if hinted.is_some() && hinted_near_scans_whole_index(storage, ask, &near)? {
        return Ok(None);
    }
    let index = match hinted {
        Some(ix) => Some(ix),
        None => geo::near_index(storage, ask.db, ask.coll, &near.field, &near.near)?,
    };
    let Some(index) = index else {
        return Ok(None);
    };
    let Some((measure, base)) =
        geo::near_search(storage, ask.db, ask.coll, ask.filter, &index, &near.near)?
    else {
        return Ok(None);
    };
    Ok(Some(super::stream::Stream::of_near(
        ask.db, ask.coll, ask.filter, ask.vars, measure, base, skip, limit,
    )))
}

/// `rows` as a scan of a whole text index meets them: a document by the first
/// of its keys, and one with none not at all (measured 8.2.11, 2026-12-29).
fn in_text_index_order(
    rows: Rows,
    spec: &secantus_core::fts::TextSpec,
    key: &Document,
) -> Result<Rows, StorageError> {
    let backward: Vec<bool> = key
        .values()
        .map(|v| secantus_core::order::cmp(v, &Bson::Int32(0)).is_lt())
        .collect();
    let compare = |a: &Vec<Bson>, b: &Vec<Bson>| {
        (a.iter().zip(b).zip(&backward))
            .map(|((x, y), back)| {
                let order = secantus_core::order::cmp(x, y);
                if *back {
                    order.reverse()
                } else {
                    order
                }
            })
            .find(|order| order.is_ne())
            .unwrap_or(std::cmp::Ordering::Equal)
    };
    let mut keyed = Vec::with_capacity(rows.len());
    for row in rows {
        let doc = secantus_core::bsondoc::from_bytes(&row.1)
            .map_err(|e| StorageError::Internal(e.to_string()))?;
        let first = spec
            .keys(&doc)
            .ok()
            .and_then(|keys| keys.into_iter().min_by(compare));
        if let Some(first) = first {
            keyed.push((first, row));
        }
    }
    keyed.sort_by(|(a, x), (b, y)| compare(a, b).then_with(|| x.0.cmp(&y.0)));
    Ok(keyed.into_iter().map(|(_, row)| row).collect())
}

/// The documents `ask` matches with their RecordIds, in mongod's order.
/// `None`: the store does not offer the matched set for this collection, or
/// the sort is one this does not read; the caller reads as it did before.
pub(crate) fn ordered_rows(storage: &dyn Storage, ask: &Ask) -> Result<Option<Rows>, StorageError> {
    planned_by_join(storage, ask);
    // `local.oplog.rs` is read in the oplog's own order, which its read path
    // gives, `$natural: -1` reversed: no plan stands behind it, and ordering
    // its entries here lost the reversal (`find().sort({$natural: -1})`
    // answered the oldest entry, where mongod answers the newest).
    if ask.db == "local" && ask.coll == "oplog.rs" {
        return Ok(None);
    }
    if crate::text::holds(ask.filter) {
        return super::text::ordered(storage, ask);
    }
    if let Some(sort) = ask.sort {
        if !plain_sort(sort) {
            return Ok(None);
        }
    }
    let near = crate::near::find_near(ask.filter)?;
    let mut near_index = None;
    if let Some(near) = &near {
        near_index = geo::check_near_hint(storage, ask.db, ask.coll, ask.hint, near, |why| {
            near.unplannable(ask.db, ask.coll, ask.asked, why)
        })?;
        near.check_index(
            storage,
            ask.db,
            ask.coll,
            ask.asked,
            near_index.is_some(),
            ask.collation,
        )?;
    }
    // A hint to a geo index: the store reads such an index its own way, so
    // the matched set is asked for unhinted and ordered (and, for a scan of
    // the whole index, chosen) here.
    let hinted_geo = match &near {
        Some(_) => None,
        None => geo::hinted_geo(storage, ask.db, ask.coll, ask.hint)?,
    };
    let hinted_text = match &near {
        Some(_) => None,
        None => geo::hinted_text(storage, ask.db, ask.coll, ask.hint)?,
    };
    let store_hint = if near_index.is_some()
        || hinted_geo.is_some()
        || hinted_text.is_some()
        || (near.is_none() && geo::hinted_whole_hashed(storage, ask.db, ask.coll, ask.hint)?)
    {
        None
    } else {
        ask.hint
    };
    // mongod plans the query, through its plan cache, before it reads: a
    // filter that can fail as it is read is planned before its matches are
    // found, and fails as its plans meet the document (RM-937).
    let first = can_fail(ask.filter);
    let planned_first = if first {
        consult(storage, ask, None)?
    } else {
        None
    };
    let Some(matched) = storage.matching_rows(
        ask.db,
        ask.coll,
        &super::stream::expr_last(ask.filter),
        store_hint,
        ask.collation,
        ask.vars,
    )?
    else {
        return Ok(None);
    };
    let (mut rows, mut via) = (matched.rows, matched.via);
    let hook = if first {
        planned_first
    } else {
        consult(storage, ask, Some(&rows))?
    };
    // A `$near` is the order: mongod's ring search, nearest first, and a
    // sort over what it returns.
    if let Some(near) = &near {
        if via.take().is_some() {
            rows.sort_unstable_by_key(|(recordid, _)| recordid.clone());
        }
        // Hinted to a geo index whose leading field no predicate bounds,
        // mongod plans no near search but a FETCH over a scan of the whole
        // index, the `$near` its filter: the documents come in the index's
        // key order, not nearest first (measured 8.2.11, 2026-11-29, RM-785).
        if let Some(ix) = &near_index {
            if hinted_near_scans_whole_index(storage, ask, near)? {
                // Its bounds are `[MinKey, MaxKey]` on every field, whatever
                // the query: the scan is asked with no predicate.
                let scan = geo::scan(
                    storage,
                    ask.db,
                    ask.coll,
                    &Document::new(),
                    Some(ix.clone()),
                    true,
                )?;
                if let Some(ordered) = scan.and_then(|scan| scan.order(rows.clone())) {
                    return Ok(Some(sorted_over(storage, ordered, ask)?));
                }
            }
        }
        let index = match near_index {
            Some(ix) => Some(ix),
            None => geo::near_index(storage, ask.db, ask.coll, &near.field, &near.near)?,
        };
        rows = match index {
            Some(ix) => {
                match geo::near_rows(storage, ask.db, ask.coll, ask.filter, &ix, near, rows)? {
                    Ok(rows) => rows,
                    Err(rows) => near.nearest_first(rows),
                }
            }
            None => near.nearest_first(rows),
        };
        return Ok(Some(sorted_over(storage, rows, ask)?));
    }
    if let Some(index) = hinted_geo {
        rows.sort_unstable_by_key(|(recordid, _)| recordid.clone());
        let scan = geo::scan(storage, ask.db, ask.coll, ask.filter, Some(index), true)?;
        if let Some(ordered) = scan.and_then(|scan| scan.order(rows.clone())) {
            return Ok(Some(sorted_over(storage, ordered, ask)?));
        }
        // Not a scan this reads: as the store reads it.
        return Ok(None);
    }
    if let Some((spec, key)) = hinted_text {
        let rows = in_text_index_order(rows, &spec, &key)?;
        return Ok(Some(sorted_over(storage, rows, ask)?));
    }
    if rows.len() < 2 {
        // mongod builds a lone document's sort key too, and refuses one it
        // cannot build (two parallel arrays, RM-332): sorting the one row is
        // what asks the store for that key.
        return Ok(Some(sorted_over(storage, rows, ask)?));
    }
    // The sort is the store's. Past it, the plan says only how the documents
    // that compare equal are left; `tied` marks those.
    let mut sorted: Option<(Vec<usize>, Vec<bool>)> = None;
    if let Some(sort) = ask.sort {
        if via.take().is_some() {
            rows.sort_unstable_by_key(|(recordid, _)| recordid.clone());
        }
        let blobs: Vec<&[u8]> = rows.iter().map(|(_, b)| b.as_slice()).collect();
        let (order, tied) = storage.sort_permutation(&blobs, sort, ask.collation)?;
        if !tied.iter().any(|t| *t) {
            return Ok(Some(placed(rows, order)));
        }
        sorted = Some((order, tied));
    }

    let catalog = ask_catalog(storage, ask)?;
    let canonical = parsed::parsed_query_under(ask.filter, ask.collation);
    let implied = super::plan::answered_once(|partial: &Document| {
        storage.query_implies_partial(ask.filter, partial)
    });
    let hint = match resolve_hint(ask.hint, &catalog) {
        Ok(h) => h,
        // The store took the hint and the planner does not know it: read as
        // before.
        Err(_) => return Ok(None),
    };
    let query = |trial| Query {
        canonical: &canonical,
        sort: ask.sort,
        projection: None,
        skip: 0,
        limit: ask.limit,
        spent: false,
        hint: hint.clone(),
        collation: ask.collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: ask.asked.no_fields,
        projected: projected(ask),
        read_behind: false,
        wanted: None,
        sbe: ask.asked.sbe,
        implies: &implied,
        oplog: plan::OplogRead::of(ask.db, ask.coll, false),
        trial,
    };
    let mut plan = plan::plan(&query(None), &catalog);

    // A geo predicate no other index serves, and no hint: a scan of the
    // geo index.
    let elsewhere = !matches!(access(&plan), Node::CollScan { .. })
        || ask
            .hint
            .is_some_and(|h| !matches!(h, Bson::Document(d) if d.is_empty()));
    if ask.hint.is_none() && ask.filter.contains_key("$or") {
        let mut inserted = rows.clone();
        inserted.sort_unstable_by_key(|(recordid, _)| recordid.clone());
        if let Some(ordered) = geo_or_rows(storage, ask, &inserted)? {
            return Ok(Some(sorted_over(storage, ordered, ask)?));
        }
    }
    if let Some(scan) = geo::scan(storage, ask.db, ask.coll, ask.filter, None, elsewhere)? {
        rows.sort_unstable_by_key(|(recordid, _)| recordid.clone());
        if let Some(ordered) = scan.order(rows.clone()) {
            return Ok(Some(sorted_over(storage, ordered, ask)?));
        }
    }

    // Several plans could answer it, or the predicate's index leaves a sort
    // and a walk of another index returns it: which one mongod keeps depends
    // on its trial over the collection.
    let sorts = has_sort(&plan);
    if sorts || plan::contested(&query(None), &catalog) {
        // The count serves only the walk against a sort, which can be
        // decided without reading the documents.
        let total = if sorts {
            storage.collection_count_at_most(ask.db, ask.coll, TRIAL_COLLECTION)?
        } else {
            None
        };
        let whole = Lazy::new(storage, ask, Some(&rows), &catalog, &canonical);
        // The plans the read chose through the plan cache.
        let trial = plan::Trial {
            total,
            matched: Some(rows.len()),
            whole: &whole,
            ranked: Default::default(),
            cache: hook.as_ref().map(|h| h as &dyn plan::CacheHook),
            cached_ran: Default::default(),
            // The read is made: this only says in what order.
            failure: Default::default(),
        };
        plan = plan::plan(&query(Some(&trial)), &catalog);
    }

    if let Some(via) = &via {
        if already_in_order(&plan, via) {
            return Ok(Some(rows));
        }
        rows.sort_unstable_by_key(|(recordid, _)| recordid.clone());
    }
    // A scan of the collection is the order the rows are in.
    if sorted.is_none() {
        if let Node::CollScan { backward, .. } = access(&plan) {
            if *backward {
                rows.reverse();
            }
            return Ok(Some(rows));
        }
    }

    // The rows the plan has to place: all of them, or under a sort the ones
    // that compare equal to a neighbour.
    // The caller takes `limit` documents from the front, so only the runs
    // of equal documents that start before that are worth placing.
    let cut = match (&sorted, ask.limit) {
        (Some((order, tied)), limit) if limit > 0 => {
            let mut end = (limit as usize).min(order.len());
            while end < order.len() && tied[end] {
                end += 1;
            }
            end
        }
        _ => rows.len(),
    };
    let merged = has_merge(&plan);
    // A sort with no limit is `std::sort`'s: where equal documents end up
    // depends on every document it holds, so all of them are placed.
    // A sort with a limit keeps a heap, which moves equal documents by
    // every document it is handed as well (RM-860).
    let heap_k = sorted.as_ref().and(sort_limit(&plan));
    let unstable = sorted.is_some() && (sorts_without_limit(&plan) || heap_k.is_some());
    let cut = if merged || unstable { rows.len() } else { cut };
    let placing: Vec<usize> = match &sorted {
        None => (0..rows.len()).collect(),
        Some(_) if merged || unstable => (0..rows.len()).collect(),
        Some((order, tied)) => {
            let mut some: Vec<usize> = (0..cut)
                .filter(|&at| tied[at] || tied.get(at + 1).copied().unwrap_or(false))
                .map(|at| order[at])
                .collect();
            some.sort_unstable();
            some
        }
    };
    // A merge whose scans admit documents a filter then rejects holds those
    // in its heap too, and they move where equal documents come out: it is
    // run over the whole collection, filters and all.
    let whole_merge = if merged && filtered(&plan) {
        merge_ranks(storage, ask, &plan)?
    } else {
        None
    };
    let rank = if let Some(ranks) = whole_merge {
        let mut rank = vec![usize::MAX; rows.len()];
        for &row in &placing {
            rank[row] = ranks
                .get(&rows[row].0)
                .copied()
                .unwrap_or(usize::MAX / 2 + row);
        }
        rank
    } else {
        // Whole documents when an `$or` runs its branches' filters; otherwise
        // the fields the scans are keyed on, and none at all without a scan.
        let whole = has_or(&plan) || reads_wildcard_leaves(&plan);
        let plan = if whole { plan } else { untested(&plan) };
        let mut fields = BTreeSet::new();
        key_fields(&plan, &mut fields);
        let mut docs: Vec<Document> = Vec::new();
        if whole || !fields.is_empty() {
            docs.reserve(placing.len());
            for &row in &placing {
                let blob = rows[row].1.as_slice();
                let decoded = if whole {
                    secantus_core::bsondoc::from_bytes(blob).ok()
                } else {
                    decode_fields(blob, &fields)
                };
                match decoded {
                    Some(d) => docs.push(d),
                    // A document that does not decode: read as before.
                    None => return Ok(None),
                }
            }
        }
        let env = Env {
            ends: (None, None),
            rids: None,
            whole: None,
            failed: None,
            vars: Some(ask.vars),
            docs: &docs,
            collation: ask.collation,
            skip: 0,
            limit: 0,
            multi: true,
            upsert: false,
            returns: false,
            upsert_returns: false,
            known: None,
            query: None,
            clustered: super::exec::is_clustered(storage, ask.db, ask.coll),
        };
        // Where the plan puts each row among those it places. One it does not
        // reach goes after the rest, in insertion order: the plan never selects.
        let mut rank = vec![usize::MAX; rows.len()];
        let mut next = 0;
        for at in reached(&plan, &env, placing.len()) {
            let row = placing[at];
            if rank[row] == usize::MAX {
                rank[row] = next;
                next += 1;
            }
        }
        for &row in &placing {
            if rank[row] == usize::MAX {
                rank[row] = next;
                next += 1;
            }
        }
        rank
    };
    let order = match sorted {
        None => {
            let mut order = placing;
            order.sort_unstable_by_key(|&row| rank[row]);
            order
        }
        Some((order, tied)) if unstable => {
            // The rows in the order the plan hands them to its `SORT`, then
            // sorted as its sorter sorts them.
            let mut arrival = placing;
            arrival.sort_unstable_by_key(|&row| rank[row]);
            match heap_k {
                Some(k) => top_k_sorted(&arrival, &order, &tied, k),
                None => std_sorted(&arrival, &order, &tied),
            }
        }
        Some((mut order, tied)) => {
            // Each run of equal documents, in the order the plan left them.
            let mut start = 0;
            while start < cut {
                let mut end = start + 1;
                while end < order.len() && tied[end] {
                    end += 1;
                }
                order[start..end].sort_unstable_by_key(|&row| rank[row]);
                start = end;
            }
            order
        }
    };
    Ok(Some(placed(rows, order)))
}

/// An `$or` whose branches each read an index, a geo predicate among them:
/// mongod scans each branch's index and merges the scans in the catalog
/// order of the indexes they read, each document once (measured 8.2.11: an
/// `_id` branch comes before a geo branch, and two geo branches on one
/// index come in the order written). `None` for any other read, or a
/// branch no index serves (then the whole `$or` is a collection scan).
fn geo_or_rows(
    storage: &dyn Storage,
    ask: &Ask,
    rows: &Rows,
) -> Result<Option<Rows>, StorageError> {
    let branches = match ask.filter.get_array("$or") {
        Ok(b) if ask.filter.len() == 1 => b,
        _ => return Ok(None),
    };
    let names: Vec<String> = storage
        .list_indexes(ask.db, ask.coll)?
        .iter()
        .filter_map(|spec| spec.get_str("name").ok().map(str::to_string))
        .collect();
    let position = |name: &str| names.iter().position(|n| n == name);
    let decoded: Vec<Option<Document>> = rows
        .iter()
        .map(|(_, blob)| secantus_core::bsondoc::from_bytes(blob).ok())
        .collect();
    let mut any_geo = false;
    let mut scans: Vec<(usize, Rows)> = Vec::new();
    for branch in branches {
        let Some(b) = branch.as_document() else {
            return Ok(None);
        };
        let matching: Rows = rows
            .iter()
            .zip(&decoded)
            .filter(|(_, d)| {
                d.as_ref().is_some_and(|d| {
                    secantus_core::query::matches(d, b, ask.vars, ask.collation).unwrap_or(false)
                })
            })
            .map(|(row, _)| row.clone())
            .collect();
        if let Some(scan) = geo::scan(storage, ask.db, ask.coll, b, None, false)? {
            let (Some(at), Some(ordered)) = (position(scan.index_name()), scan.order(matching))
            else {
                return Ok(None);
            };
            any_geo = true;
            scans.push((at, ordered));
            continue;
        }
        let sub = Ask {
            db: ask.db,
            coll: ask.coll,
            filter: b,
            sort: None,
            hint: None,
            collation: ask.collation,
            vars: ask.vars,
            limit: 0,
            asked: Default::default(),
        };
        let Some(at) = plan_indexes(storage, &sub)
            .first()
            .and_then(|n| position(n))
        else {
            return Ok(None);
        };
        let Some(ordered) = ordered_rows(storage, &sub)? else {
            return Ok(None);
        };
        let keep: BTreeSet<RecordId> = matching.iter().map(|(r, _)| r.clone()).collect();
        scans.push((
            at,
            ordered
                .into_iter()
                .filter(|(r, _)| keep.contains(r))
                .collect(),
        ));
    }
    if !any_geo {
        return Ok(None);
    }
    scans.sort_by_key(|(at, _)| *at);
    let mut seen = BTreeSet::new();
    let mut out: Rows = Vec::with_capacity(rows.len());
    for (_, list) in scans {
        for row in list {
            if seen.insert(row.0.clone()) {
                out.push(row);
            }
        }
    }
    out.extend(rows.iter().filter(|(r, _)| !seen.contains(r)).cloned());
    Ok(Some(out))
}

/// The plan mongod runs for `ask`, without a trial of the candidates (a
/// fixed order of preference stands in); `None` for a collection with no
/// index, or a hint the planner does not know.
fn untried_plan(storage: &dyn Storage, ask: &Ask) -> Option<Node> {
    let catalog = ask_catalog(storage, ask).ok()?;
    if catalog.is_empty() {
        return None;
    }
    let canonical = parsed::parsed_query_under(ask.filter, ask.collation);
    let implied = super::plan::answered_once(|partial: &Document| {
        storage.query_implies_partial(ask.filter, partial)
    });
    let hint = resolve_hint(ask.hint, &catalog).ok()?;
    let query = Query {
        canonical: &canonical,
        sort: ask.sort,
        projection: None,
        skip: 0,
        limit: ask.limit,
        spent: false,
        hint,
        collation: ask.collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: ask.asked.no_fields,
        projected: projected(ask),
        read_behind: false,
        wanted: None,
        sbe: ask.asked.sbe,
        implies: &implied,
        oplog: plan::OplogRead::of(ask.db, ask.coll, false),
        trial: None,
    };
    Some(plan::plan(&query, &catalog))
}

/// Whether the plan for `ask` sorts in memory (a blocking `SORT`) rather
/// than reading its sort from an index. With no index at all to plan over,
/// it does.
pub(crate) fn sorts_in_memory(storage: &dyn Storage, ask: &Ask) -> bool {
    // A time-series sort on the meta field sorts the buckets, as their plan
    // does (RM-363).
    if let Some((buckets, filter, sort)) = crate::ts_store::meta_sorted_buckets(storage, ask) {
        if sort.is_empty() {
            return true;
        }
        let over = Ask {
            coll: &buckets,
            filter: &filter,
            sort: Some(&sort),
            asked: Default::default(),
            ..*ask
        };
        return untried_plan(storage, &over).is_none_or(|plan| has_sort(&plan));
    }
    ask.sort.is_some_and(|s| !s.is_empty())
        && untried_plan(storage, ask).is_none_or(|plan| has_sort(&plan))
}

/// [`sorts_in_memory`] for a time-series read whose leading `$sort` on the
/// meta field mongod pushed below the unpacking although a `$match` on
/// measurements follows it (`DocumentSourceInternalUnpackBucket::
/// doOptimizeAt`: the sort goes into the cursor over the buckets before the
/// `$match` can move ahead of it): the plan over the buckets is the sort's
/// alone, through the default index where there is one, and sorts nothing
/// (`[$sort {m}, $match {v}, $limit 7, $project {v}]`: no `hasSortStage`,
/// measured 8.2.11, 2026-12-16).
pub(crate) fn pushed_meta_sort_in_memory(storage: &dyn Storage, ask: &Ask) -> bool {
    if let Some((buckets, _, sort)) = crate::ts_store::meta_sorted_buckets(storage, ask) {
        if sort.is_empty() {
            let Some(layout) = crate::ts_store::layout_of(storage, ask.db, ask.coll) else {
                return true;
            };
            let Some(on_buckets) = ask
                .sort
                .and_then(|s| crate::ts_store::meta_sort(&layout, s))
            else {
                return true;
            };
            let none = Document::new();
            let over = Ask {
                coll: &buckets,
                filter: &none,
                sort: Some(&on_buckets),
                asked: Default::default(),
                ..*ask
            };
            return untried_plan(storage, &over).is_none_or(|plan| has_sort(&plan));
        }
    }
    sorts_in_memory(storage, ask)
}

/// The names of the indexes the plan for `ask` reads. A cursor left open
/// over that plan is killed when one of them is dropped, as mongod's is.
pub(crate) fn plan_indexes(storage: &dyn Storage, ask: &Ask) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(plan) = untried_plan(storage, ask) {
        index_names(&plan, &mut names);
    }
    names
}

/// The one index scan the plan reads its documents through, under the
/// stages that fetch and sort them; `None` for any other plan.
fn the_scan(node: &Node) -> Option<&super::node::IxScan> {
    match access(node) {
        Node::IxScan(ix) => Some(ix),
        Node::Fetch { input, .. } | Node::Sort { input, .. } | Node::TextMatch { input, .. } => {
            the_scan(input)
        }
        _ => None,
    }
}

/// The first of a document's keys in a text index of `pattern`.
pub(crate) fn first_text_key(
    spec: &secantus_core::fts::TextSpec,
    pattern: &Document,
    doc: &Document,
) -> Document {
    let keys = spec.keys(doc).unwrap_or_default();
    let ordered = |key: &Vec<Bson>| -> Vec<Vec<u8>> {
        key.iter()
            .zip(pattern.values())
            .map(|(value, by)| {
                let down = crate::util::as_i64(by).is_some_and(|by| by < 0);
                exec::directed(value, down, None)
            })
            .collect()
    };
    keys.into_iter()
        .min_by_key(ordered)
        .map(|key| pattern.keys().cloned().zip(key).collect())
        .unwrap_or_default()
}

/// mongod's `{$meta: "indexKey"}` for each of `docs`, the documents the
/// plan for `ask` returns: the key its index scan met the document at, its
/// fields in the key pattern's order (measured 8.2.11: `{z: 1, a: -1}`
/// gives `{z: .., a: ..}`). For a document an array gives several keys,
/// the first in the bounds in the scan's direction (`{t: [2, 12]}` read by
/// `t >= 3` is `{t: 12}`). `None` when the plan reads no single index scan
/// -- a collection scan, an `_id` lookup, several scans -- where mongod
/// adds nothing.
pub(crate) fn index_keys(
    storage: &dyn Storage,
    ask: &Ask,
    docs: &[Document],
) -> Option<Vec<Document>> {
    let plan = untried_plan(storage, ask)?;
    let ix = the_scan(&plan)?;
    if let Some(spec) = &ix.index.whole_text {
        return Some(
            docs.iter()
                .map(|d| first_text_key(spec, &ix.index.key, d))
                .collect(),
        );
    }
    if !ix.index.plain {
        return None;
    }
    let collation = ix.index.collation.as_ref();
    let fields = ix.index.fields();
    let within = |at: usize, v: &Bson| {
        if ix.no_bounds {
            return true;
        }
        ix.bounds.get(at).is_none_or(|list| {
            list.iter().any(|i| {
                let lo = super::bounds::cmp(&i.lo, v);
                let hi = super::bounds::cmp(v, &i.hi);
                (lo.is_lt() || (i.lo_incl && lo.is_eq()))
                    && (hi.is_lt() || (i.hi_incl && hi.is_eq()))
            })
        })
    };
    Some(
        docs.iter()
            .map(|doc| {
                let mut key = Document::new();
                for (at, (field, dir)) in fields.iter().enumerate() {
                    let values = exec::values_at(doc, field).0;
                    let reversed = (*dir < 0) != ix.backward;
                    let inside: Vec<&Bson> = values.iter().filter(|v| within(at, v)).collect();
                    let pool: Vec<&Bson> = if inside.is_empty() {
                        values.iter().collect()
                    } else {
                        inside
                    };
                    let first = pool
                        .into_iter()
                        .min_by_key(|v| exec::directed(v, reversed, collation))
                        .cloned()
                        .unwrap_or(Bson::Null);
                    key.insert(field.to_string(), first);
                }
                key
            })
            .collect(),
    )
}

/// The indexes a plan's scans read, into `out`.
fn index_names(node: &Node, out: &mut Vec<String>) {
    match access(node) {
        Node::IxScan(ix) => out.push(ix.index.name.clone()),
        Node::Express { index, .. } => out.push(index.name.clone()),
        Node::Fetch { input, .. } | Node::Sort { input, .. } | Node::TextMatch { input, .. } => {
            index_names(input, out)
        }
        Node::Or(inputs)
        | Node::TextOr(inputs)
        | Node::AndSorted(inputs)
        | Node::SortMerge { inputs, .. } => inputs.iter().for_each(|n| index_names(n, out)),
        _ => {}
    }
}

thread_local! {
    /// Set while `explain` runs a command for what it says of itself: an
    /// explained plan uses no index (measured 8.2.11).
    static UNCOUNTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set inside [`uncounted_but_cached`]: the plan cache is consulted and
    /// written all the same.
    static CACHED_ANYWAY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`uncounted`] for a read mongod's plan cache serves all the same: a
/// `$lookup`'s sub-pipeline query, whose indexes `$indexStats` counts where
/// the `$lookup` runs them (RM-966) but whose plans are the collection's
/// plan cache's (RM-1101). Inside an `explain` it stays uncounted whole.
pub(crate) fn uncounted_but_cached<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CACHED_ANYWAY.with(|u| u.set(self.0));
        }
    }
    let _restore = Restore(CACHED_ANYWAY.with(|u| u.replace(!is_uncounted())));
    uncounted(f)
}

/// Run `f` without counting the indexes its plans read, and without
/// consulting or writing the plan cache.
pub(crate) fn uncounted<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            UNCOUNTED.with(|u| u.set(self.0));
        }
    }
    let _restore = Restore(UNCOUNTED.with(|u| u.replace(true)));
    f()
}

/// Inside [`uncounted`]: a run `explain` (or the server itself) makes for
/// what it says of itself, not the operation the client sent.
pub(crate) fn is_uncounted() -> bool {
    UNCOUNTED.with(std::cell::Cell::get)
}

/// The indexes of the plan a contested read ran, and which read that was.
struct Ran {
    db: String,
    coll: String,
    filter: Document,
    indexes: Vec<String>,
    /// Its collection scans (`metrics.queryExecutor`, RM-846).
    scans: i64,
}

thread_local! {
    /// The plan the running command's last contested read kept, a trial's
    /// winner or the plan cache's, until [`count_index_use`] counts it.
    static RAN: std::cell::RefCell<Option<Ran>> = const { std::cell::RefCell::new(None) };
    /// The running read found an active entry in the plan cache for its whole
    /// query, until [`count_index_use`] counts it.
    static FOLLOWED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether a `$lookup`'s contested query ([`uncounted_but_cached`]) found
    /// an active entry; `None`: it had one plan.
    static JOINED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// The contested read `ask` ran `plan`. A read replaces what one before it
/// noted: an aggregate that reads again without its sort ran the second.
fn note_ran(ask: &Ask, plan: &Node) {
    if is_uncounted() {
        return;
    }
    let mut indexes = Vec::new();
    used_indexes(plan, &mut indexes);
    let ran = Ran {
        db: ask.db.to_string(),
        coll: ask.coll.to_string(),
        filter: ask.filter.clone(),
        indexes,
        scans: collection_scans(plan),
    };
    RAN.with(|r| r.replace(Some(ran)));
}

/// What [`note_ran`] noted last, taken: a command starts with nothing
/// noted, and one read's plan is counted once.
fn take_ran() -> Option<Ran> {
    RAN.with(std::cell::RefCell::take)
}

/// The running read found an active entry in the plan cache.
pub(crate) fn note_followed() {
    if !is_uncounted() {
        FOLLOWED.with(|f| f.set(true));
    }
}

/// A `$group` was answered from a DISTINCT_SCAN, whose plan was looked for
/// once.
pub(crate) fn note_group_scan(hint: Option<&Bson>) {
    use super::plan_cache::Found;
    if is_uncounted() {
        return;
    }
    let followed = FOLLOWED.with(|f| f.replace(false));
    super::plan_cache::note_found(match hint {
        Some(Bson::Document(d)) if d.is_empty() => Found::Miss,
        Some(_) => Found::Skipped,
        None if followed => Found::Hit,
        None => Found::Miss,
    });
}

/// What the `$lookup` query planned last found, taken (`JOINED`).
pub(crate) fn take_joined() -> Option<bool> {
    JOINED.with(std::cell::Cell::take)
}

/// Forget the plan an earlier command noted and, having failed, did not count.
pub(crate) fn forget_ran() {
    take_ran();
    FOLLOWED.with(|f| f.set(false));
}

/// What a command does with the documents a plan reads, for counting the
/// indexes it uses.
#[derive(Clone, Copy)]
pub(crate) enum Uses<'a> {
    Find,
    /// A `find` mongod keeps out of its plan cache whatever it asks: one over
    /// a tailable cursor, or between a `min` and a `max`.
    Uncached,
    /// An aggregate's front, which mongod runs in SBE or not. `grouped`: it
    /// first looked for a DISTINCT_SCAN that would answer the `$group`
    /// behind it (`explain::tries_distinct_group`).
    Front {
        sbe: bool,
        grouped: bool,
    },
    /// A `$lookup`'s own query, which looks for its plan where it is run
    /// (`plan_cache::note_forced`), or a view's read, counted as its
    /// aggregate's.
    Joined,
    Count,
    Distinct(&'a str),
    /// An update (`delete` false) or a delete; `returns`: findAndModify.
    Write {
        delete: bool,
        multi: bool,
        upsert: bool,
        returns: bool,
    },
}

/// Count one use of each index the plan for `ask` reads, as mongod counts
/// one per plan it runs, however many documents or batches it returns
/// (`$indexStats`' `accesses.ops`; measured 8.2.11: two finds through
/// `a_1` are 2, a `getMore` and an `explain` count nothing). Where several
/// plans could serve, that is the one the read ran ([`note_ran`]), so it is
/// called once the read has chosen it. Returns that plan's indexes, for
/// the cursor left open over it; `None` where nothing was contested, and
/// the plan is [`plan_indexes`]'.
pub(crate) fn count_index_use(storage: &dyn Storage, ask: &Ask, uses: Uses) -> Option<Vec<String>> {
    if !matches!(uses, Uses::Front { sbe: true, .. }) {
        planned_by_join(storage, ask);
    }
    if UNCOUNTED.with(std::cell::Cell::get) {
        return None;
    }
    let followed = FOLLOWED.with(|f| f.replace(false));
    for found in found_in_cache(storage, ask, uses, followed) {
        super::plan_cache::note_found(found);
    }
    if let Some(ran) = take_ran() {
        if ran.db == ask.db && ran.coll == ask.coll && ran.filter == *ask.filter {
            record_use(storage, ask, ran.indexes.clone());
            note_scans(ask.coll, ran.scans);
            return Some(ran.indexes);
        }
    }
    if parsed::out_of_time() {
        return None;
    }
    // A read of everything in storage order reads no index.
    if ask.filter.is_empty()
        && ask.sort.is_none_or(|s| s.is_empty())
        && ask.hint.is_none()
        && !matches!(uses, Uses::Distinct(_))
    {
        // A count of everything reads the collection's count, not its
        // documents (`RECORD_STORE_FAST_COUNT`).
        if !matches!(uses, Uses::Count) {
            note_scans(ask.coll, 1);
        }
        return None;
    }
    let Ok(catalog) = ask_catalog(storage, ask) else {
        return None;
    };
    if catalog.is_empty() {
        return None;
    }
    // `{_id: <value>}` with no hint or sort is a lookup in the `_id` index
    // for every command (mongod's express and IDHACK plans), when the value
    // is one no collation compares differently.
    if ask.hint.is_none()
        && ask.sort.is_none_or(|s| s.is_empty())
        && ask.filter.len() == 1
        && ask.filter.get("_id").is_some_and(|v| {
            !matches!(
                v,
                Bson::Document(_)
                    | Bson::Array(_)
                    | Bson::String(_)
                    | Bson::Symbol(_)
                    | Bson::RegularExpression(_)
            )
        })
        && catalog.iter().any(|ix| ix.name == "_id_")
    {
        note_index_use(storage, ask.db, ask.coll, vec!["_id_".to_string()]);
        return None;
    }
    let canonical = parsed::parsed_query_under(ask.filter, ask.collation);
    let implied = super::plan::answered_once(|partial: &Document| {
        storage.query_implies_partial(ask.filter, partial)
    });
    let Ok(hint) = resolve_hint(ask.hint, &catalog) else {
        return None;
    };
    let query = Query {
        canonical: &canonical,
        sort: ask.sort,
        projection: None,
        skip: 0,
        limit: ask.limit,
        spent: false,
        hint,
        collation: ask.collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: ask.asked.no_fields,
        projected: projected(ask),
        read_behind: false,
        wanted: None,
        sbe: ask.asked.sbe,
        implies: &implied,
        oplog: plan::OplogRead::of(ask.db, ask.coll, false),
        trial: None,
    };
    let node = match uses {
        Uses::Find | Uses::Uncached | Uses::Front { .. } | Uses::Joined => {
            plan::plan(&query, &catalog)
        }
        Uses::Count => plan::count(&query, &catalog),
        Uses::Distinct(key) => plan::distinct(&query, &catalog, key, !ask.filter.is_empty()),
        Uses::Write {
            delete,
            multi,
            upsert,
            returns,
        } => plan::write(
            &query,
            &catalog,
            delete,
            multi,
            upsert,
            returns,
            plan::id_in(ask.filter, &canonical),
        ),
    };
    let mut names = Vec::new();
    used_indexes(&node, &mut names);
    record_use(storage, ask, names);
    note_scans(ask.coll, collection_scans(&node));
    None
}

/// What the read `ask` found in the plan cache, one for each time mongod
/// looks for its plan there (measured 8.2.11, 2026-12-31, over 380
/// operations): `followed` says it found an active entry. A read answered
/// without a planner -- a write or a one-document `find` by an indexed value
/// (the express plans), a count of everything, a `distinct` its index
/// answers -- does not look.
pub(crate) fn found_in_cache(
    storage: &dyn Storage,
    ask: &Ask,
    uses: Uses,
    followed: bool,
) -> Vec<super::plan_cache::Found> {
    use super::plan_cache::Found::{Hit, Miss, Skipped};
    if matches!(uses, Uses::Joined) {
        return Vec::new();
    }
    let grouped = matches!(uses, Uses::Front { grouped: true, .. });
    if followed {
        return if grouped { vec![Hit, Miss] } else { vec![Hit] };
    }
    let write = matches!(uses, Uses::Write { .. });
    if !storage.collection_exists(ask.db, ask.coll).unwrap_or(true) {
        return match uses {
            Uses::Write { .. } | Uses::Count => Vec::new(),
            _ => vec![Skipped],
        };
    }
    let hinted = ask
        .hint
        .is_some_and(|h| !matches!(h, Bson::Document(d) if d.is_empty()));
    let natural = ask.sort.is_some_and(|s| s.contains_key("$natural"));
    if hinted || natural || matches!(uses, Uses::Uncached) {
        return vec![Skipped];
    }
    let unsorted = ask.sort.is_none_or(|s| s.is_empty());
    if ask.filter.is_empty() && unsorted {
        return match uses {
            Uses::Count => Vec::new(),
            Uses::Front { sbe: true, .. } => vec![Miss],
            Uses::Distinct(key) if distinct_scans(storage, ask, key) => Vec::new(),
            _ => vec![Skipped],
        };
    }
    if ask.filter.len() == 1 && ask.filter.contains_key("$alwaysFalse") {
        return vec![Skipped];
    }
    if let Some(value) = id_value(ask.filter) {
        match (ask.collation.is_some(), write) {
            (false, true) => return Vec::new(),
            (false, false) if ask.asked.skip == 0 => return vec![Skipped],
            // The collation leaves a value with no string in it as it is.
            (true, false)
                if matches!(uses, Uses::Find)
                    && ask.asked.skip == 0
                    && !matches!(value, Bson::String(_) | Bson::Symbol(_) | Bson::Document(_)) =>
            {
                return Vec::new()
            }
            _ => {}
        }
    }
    if matches!(uses, Uses::Find) && ask.asked.limit == 1 && is_express(storage, ask) {
        return Vec::new();
    }
    // A `$lookup`'s query of the same shape left an entry, which a read that
    // the slot-based engine runs has no use for: its key holds its stages.
    let sbe = matches!(uses, Uses::Front { sbe: true, .. });
    let found = if !sbe && super::plan_cache::forced_active(storage, ask) {
        Hit
    } else {
        Miss
    };
    if grouped {
        vec![Miss, found]
    } else {
        vec![found]
    }
}

/// The value of a query by `_id` alone that mongod answers from the `_id`
/// index with no planner (`isIdHackEligibleQuery`).
pub(super) fn id_value(filter: &Document) -> Option<&Bson> {
    if filter.len() != 1 {
        return None;
    }
    let value = match filter.get("_id")? {
        Bson::Document(d) if d.keys().next().is_some_and(|k| k.starts_with('$')) => {
            (d.len() == 1).then(|| d.get("$eq")).flatten()?
        }
        value => value,
    };
    (!matches!(
        value,
        Bson::Null | Bson::Undefined | Bson::Array(_) | Bson::RegularExpression(_)
    ))
    .then_some(value)
}

/// A one-document `find` mongod answers with an express plan.
fn is_express(storage: &dyn Storage, ask: &Ask) -> bool {
    let Ok(catalog) = ask_catalog(storage, ask) else {
        return false;
    };
    let canonical = parsed::parsed_query_under(ask.filter, ask.collation);
    let implied = super::plan::answered_once(|partial: &Document| {
        storage.query_implies_partial(ask.filter, partial)
    });
    let query = Query {
        limit: ask.asked.limit,
        skip: ask.asked.skip,
        projection: ask.asked.projection,
        ..plain_query(ask, &canonical, &implied)
    };
    matches!(plan::plan(&query, &catalog), Node::Express { .. })
}

/// A `distinct` of everything that an index's distinct keys answer.
fn distinct_scans(storage: &dyn Storage, ask: &Ask, key: &str) -> bool {
    let Ok(catalog) = ask_catalog(storage, ask) else {
        return false;
    };
    let canonical = Document::new();
    let implied = |_: &Document| false;
    let node = plan::distinct(
        &plain_query(ask, &canonical, &implied),
        &catalog,
        key,
        false,
    );
    fn scans(node: &Node) -> bool {
        match node {
            Node::DistinctScan(..) => true,
            Node::Fetch { input, .. } | Node::Projection { input, .. } => scans(input),
            _ => false,
        }
    }
    scans(&node)
}

/// Whether the read has a projection (`plan::Query::projected`), as the
/// branches of a `distinct`'s rooted `$or` are planned (measured 8.2.11,
/// 2027-01-01: `{$or: [{_id: 3, a: 3}, {k: 1}]}` over `a_1` and `k_1` counts
/// 11, a `find` 8).
pub(super) fn projected(ask: &Ask) -> bool {
    ask.asked.projection.is_some_and(|p| !p.is_empty())
        || (ask.asked.distinct.is_some() && ask.filter.len() == 1 && ask.filter.contains_key("$or"))
}

/// `ask` as the planner takes it, with nothing asked of the results.
fn plain_query<'q>(
    ask: &'q Ask,
    canonical: &'q Document,
    implies: &'q dyn Fn(&Document) -> bool,
) -> Query<'q> {
    Query {
        canonical,
        sort: ask.sort,
        projection: None,
        skip: 0,
        limit: 0,
        spent: false,
        hint: plan::Hint::None,
        collation: ask.collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: ask.asked.no_fields,
        projected: projected(ask),
        read_behind: false,
        wanted: None,
        sbe: ask.asked.sbe,
        implies,
        oplog: plan::OplogRead::of(ask.db, ask.coll, false),
        trial: None,
    }
}

/// The collection scans a plan runs, as mongod's `PlanSummaryStats`
/// counts its `COLLSCAN` stages.
fn collection_scans(node: &Node) -> i64 {
    match node {
        Node::CollScan { .. } => 1,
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
        | Node::Delete { input, .. } => collection_scans(input),
        Node::Or(inputs)
        | Node::TextOr(inputs)
        | Node::AndSorted(inputs)
        | Node::SortMerge { inputs, .. } => inputs.iter().map(collection_scans).sum(),
        _ => 0,
    }
}

/// One use of each of `names`, however many of the plan's scans read it.
fn record_use(storage: &dyn Storage, ask: &Ask, mut names: Vec<String>) {
    names.sort();
    names.dedup();
    note_index_use(storage, ask.db, ask.coll, names);
}

/// What a read counts: what it found in the plan cache, the indexes it uses
/// and the collections it scans.
enum Tally {
    Found(super::plan_cache::Found),
    Uses(String, String, Vec<String>),
    Scans(String, i64),
}

thread_local! {
    /// The counts of a read that may yet be given up ([`counted_if_kept`]).
    static HELD: std::cell::RefCell<Option<Vec<Tally>>> = const { std::cell::RefCell::new(None) };
}

/// Hold `tally` when the running read may be given up; else hand it back.
fn hold(tally: Tally) -> Option<Tally> {
    HELD.with(|h| match h.borrow_mut().as_mut() {
        Some(held) => {
            held.push(tally);
            None
        }
        None => Some(tally),
    })
}

fn count(storage: &dyn Storage, tally: Tally) {
    match hold(tally) {
        Some(Tally::Found(found)) => super::plan_cache::add_found(found),
        Some(Tally::Uses(db, coll, names)) => storage.record_index_use(&db, &coll, &names),
        Some(Tally::Scans(coll, scans)) => {
            crate::query_executor::note_collection_scans(&coll, scans)
        }
        None => {}
    }
}

/// Count `found`, now or once the read it is of is kept.
pub(super) fn count_found(found: super::plan_cache::Found) {
    if hold(Tally::Found(found)).is_some() {
        super::plan_cache::add_found(found);
    }
}

/// Count one use of each of `names`, indexes of `db.coll`.
pub(crate) fn note_index_use(storage: &dyn Storage, db: &str, coll: &str, names: Vec<String>) {
    count(
        storage,
        Tally::Uses(db.to_string(), coll.to_string(), names),
    );
}

fn note_scans(coll: &str, scans: i64) {
    if hold(Tally::Scans(coll.to_string(), scans)).is_some() {
        crate::query_executor::note_collection_scans(coll, scans);
    }
}

/// `open`, a way of reading a pipeline that may be given up (`Ok(None)`) for
/// another once its read is open: what the read counts is counted only when
/// it is kept, so that the other's is not a second one.
pub(crate) fn counted_if_kept<T, E>(
    storage: &dyn Storage,
    open: impl FnOnce() -> Result<Option<T>, E>,
) -> Result<Option<T>, E> {
    struct Outer(Option<Vec<Tally>>);
    impl Drop for Outer {
        fn drop(&mut self) {
            HELD.with(|h| *h.borrow_mut() = self.0.take());
        }
    }
    let outer = Outer(HELD.with(|h| h.borrow_mut().replace(Vec::new())));
    let opened = open();
    let held = HELD.with(|h| h.borrow_mut().take()).unwrap_or_default();
    drop(outer);
    if !matches!(opened, Ok(None)) {
        for tally in held {
            count(storage, tally);
        }
    }
    opened
}

/// Every index a plan reads, into `out`: its scans, and the `_id` index a
/// lookup by `_id` reads.
fn used_indexes(node: &Node, out: &mut Vec<String>) {
    match node {
        Node::IxScan(ix) | Node::CountScan(ix) | Node::DistinctScan(ix, _, _) => {
            out.push(ix.index.name.clone())
        }
        Node::Express { index, .. } | Node::ExpressWrite { index, .. } => {
            out.push(index.name.clone())
        }
        Node::IdHack(_) => out.push("_id_".to_string()),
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
        | Node::Delete { input, .. } => used_indexes(input, out),
        Node::Or(inputs)
        | Node::TextOr(inputs)
        | Node::AndSorted(inputs)
        | Node::SortMerge { inputs, .. } => inputs.iter().for_each(|n| used_indexes(n, out)),
        _ => {}
    }
}

/// `Storage::find_collated`, in mongod's order.
pub(crate) fn find(storage: &dyn Storage, ask: &Ask) -> Result<Vec<Vec<u8>>, StorageError> {
    // A time-series collection's measurements are in its buckets.
    if let Some(found) = crate::ts_store::find(storage, ask)? {
        return Ok(found);
    }
    match ordered_rows(storage, ask)? {
        Some(rows) => Ok(rows.into_iter().map(|(_, blob)| blob).collect()),
        None => {
            let found = storage.find_collated(
                ask.db,
                ask.coll,
                ask.filter,
                ask.sort,
                ask.hint,
                ask.collation,
                ask.vars,
            )?;
            if ask.sort.is_some_and(|s| !s.is_empty()) || ask.hint.is_some() {
                return Ok(found);
            }
            Ok(in_clustered_order(
                storage,
                ask.db,
                ask.coll,
                ask.collation,
                found,
            ))
        }
    }
}

/// A clustered collection's documents, read unsorted and unhinted, come in
/// `_id` order: mongod keys a clustered collection's records by their `_id`
/// (measured 8.2.11: `_id`s inserted 3, 1, 2 read back 1, 2, 3). The store
/// keeps them in insertion order.
pub(crate) fn in_clustered_order(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    collation: Option<&Collation>,
    found: Vec<Vec<u8>>,
) -> Vec<Vec<u8>> {
    if found.len() < 2
        || !storage
            .get_collection_options(db, coll)
            .is_ok_and(|o| o.contains_key("clusteredIndex"))
    {
        return found;
    }
    let _active = secantus_core::collation::activate(collation);
    let mut keyed: Vec<(Bson, Vec<u8>)> = found
        .into_iter()
        .map(|raw| {
            let id = secantus_core::bsondoc::from_bytes(&raw[..])
                .ok()
                .and_then(|d| d.get("_id").cloned())
                .unwrap_or(Bson::Null);
            (id, raw)
        })
        .collect();
    keyed.sort_by(|a, b| secantus_core::order::cmp(&a.0, &b.0));
    keyed.into_iter().map(|(_, raw)| raw).collect()
}

/// Run `f`, a write through `storage`, over the documents `pin` names.
/// A pending read is run as the write takes its documents; when it fails
/// part-way the write keeps what it wrote before, and its failure is the
/// write's.
pub(crate) fn pinned<T>(
    storage: &dyn Storage,
    pin: Pin,
    f: impl FnOnce() -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let (mut order, matched) = match pin {
        Pin::Store(matched) => (None, matched),
        Pin::Rows(rows) => (
            Some(rows.iter().map(|(rid, _)| rid.clone()).collect()),
            rows,
        ),
        Pin::Read(read) => return streamed(storage, *read, f),
    };
    let mut f = Some(f);
    let mut out = None;
    // The rows the read matched are not tested again (RM-391).
    storage.with_matched_rows(matched, &mut || match order.take() {
        Some(order) => storage.with_candidate_order(order, &mut || {
            if let Some(run) = f.take() {
                out = Some(run());
            }
        }),
        None => {
            if let Some(run) = f.take() {
                out = Some(run());
            }
        }
    });
    match out {
        Some(v) => v,
        // A store that did not call back: run it unpinned.
        None => (f.take().expect("the write ran or it did not"))(),
    }
}

/// Run `f`, a write through `storage`, knowing that `rows` matched its
/// filter as the bytes given: those it reads unchanged are not tested
/// again, as mongod tests a write's filter once per document (RM-391).
/// Beside its answer, the first row as the write read it.
pub(crate) fn with_matched<T>(
    storage: &dyn Storage,
    rows: Vec<(RecordId, Vec<u8>)>,
    f: impl FnOnce() -> T,
) -> (T, Option<Vec<u8>>) {
    let first = rows.first().map(|(rid, _)| rid.clone());
    let mut f = Some(f);
    let mut out = None;
    let mut row = None;
    storage.with_matched_rows(rows, &mut || {
        if let Some(run) = f.take() {
            out = Some(run());
            row = first.as_ref().and_then(|rid| storage.matched_as(rid));
        }
    });
    match out {
        Some(v) => (v, row),
        None => (f.take().expect("the write ran or it did not")(), None),
    }
}

/// [`pinned`] over a pending read: the store pulls from it as it writes,
/// and the read's counts are the statement's (RM-023).
fn streamed<T>(
    storage: &dyn Storage,
    mut read: PendingRead,
    f: impl FnOnce() -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let mut failed: Option<StorageError> = None;
    let (mut keys_examined, mut docs_examined) = (0i64, 0i64);
    let mut out = None;
    let mut untried = read.buffer;
    let mut tried_at = None;
    let mut pulled = 0usize;
    {
        let stream = &mut read.stream;
        let (plan, upsert, profiled) = (write_read(&read.plan), read.upsert, read.profiled);
        let batched = matches!(read.plan, Node::Delete { batched: true, .. });
        let mut source = |want: usize, max_bytes: usize, pull: Pull| {
            // The read may have failed already, on a document past the ones
            // the write has yet to take: those are still to be written, and
            // only what the yield itself finds ends the write before them.
            if pull == Pull::Yield {
                let yielded = stream.yield_for_write(storage);
                let stopped = yielded.is_err();
                if let Err(e) = yielded {
                    failed = Some(e);
                }
                return Pulled {
                    rows: Vec::new(),
                    yields: Vec::new(),
                    exhausted: false,
                    stopped,
                };
            }
            if failed.is_some() {
                return Pulled {
                    rows: Vec::new(),
                    yields: Vec::new(),
                    exhausted: true,
                    stopped: true,
                };
            }
            // The trial ran before the write took its first document: one
            // that fails has written nothing.
            if let Some(buffer) = untried.take() {
                if let Err(e) = buffer_write_trial(stream, storage, plan, buffer, upsert, batched) {
                    failed = Some(e);
                    return Pulled {
                        rows: Vec::new(),
                        yields: Vec::new(),
                        exhausted: true,
                        stopped: true,
                    };
                }
                tried_at = profiled.then(|| stream.works(plan));
            }
            let (batch, error) =
                stream.pull_for_write(storage, want, max_bytes, pull == Pull::RowsAtBoundaries);
            let (rows, yields, exhausted) = match batch {
                Ok(batch) => {
                    keys_examined += batch.keys_examined;
                    docs_examined += batch.docs_examined;
                    pulled += batch.docs.len();
                    (
                        batch.rids.into_iter().zip(batch.docs).collect(),
                        batch.yields,
                        batch.exhausted,
                    )
                }
                Err(e) => {
                    failed = Some(e);
                    (Vec::new(), Vec::new(), true)
                }
            };
            if error.is_some() {
                failed = error;
            }
            Pulled {
                rows,
                yields,
                exhausted,
                stopped: failed.is_some(),
            }
        };
        let mut f = Some(f);
        storage.with_candidate_source(&mut source, &mut || {
            if let Some(run) = f.take() {
                out = Some(run());
            }
        });
        if out.is_none() && failed.is_none() {
            // A store that did not call back: run it unpinned.
            out = f.take().map(|run| run());
        }
    }
    let tried = tried_at.zip(read.buffer).map(|(at, buffer)| {
        let handed = pulled.min(buffer.results) as i64;
        read.stream.tried_run(write_read(&read.plan), at, handed)
    });
    crate::profiler::note_statement_exec(crate::profiler::StatementExec {
        summary: Some(read.summary.clone()),
        keys_examined,
        docs_examined,
        run: read.profiled.then(|| super::stream::WriteRun {
            delete_batch_docs: storage.batched_delete_targets().batch_docs,
            read: read
                .stream
                .report_with(write_read(&read.plan), Default::default()),
            plan: read.plan.clone(),
            examined: 0,
            started_ms: read.started_ms,
            tried,
        }),
    });
    // The read is ahead of the write: it may have failed on a document past
    // the one the write itself failed on, whose error came first. A write
    // its read stopped says only that it is out of time.
    let out_of_time = secantus_core::deadline::MaxTimeMsExpired::CODE;
    let stopped_by_read = |e: &StorageError| matches!(e, StorageError::WriteError { code, .. } if *code == out_of_time);
    match (failed, out) {
        (Some(_), Some(Err(e))) if !stopped_by_read(&e) => Err(e),
        (Some(e), _) => Err(e),
        (None, Some(out)) => out,
        (None, None) => unreachable!("the write ran"),
    }
}

/// Run `f`, an unbounded delete through `storage`, removing its matches in
/// mongod's batches (`Storage::batched_delete_targets`), each in reverse.
pub(crate) fn in_delete_batches<T>(storage: &dyn Storage, f: impl FnOnce() -> T) -> T {
    let mut f = Some(f);
    let mut out = None;
    storage.with_reversed_delete_batches(&mut || {
        if let Some(run) = f.take() {
            out = Some(run());
        }
    });
    match out {
        Some(v) => v,
        None => (f.take().expect("the delete ran or it did not"))(),
    }
}

/// Every row `ask` matches, in mongod's order, for a delete that removes
/// them all: the order its batches are formed in, each row with the bytes
/// it matched as. `None`: the
/// store's own order is the plan's (a whole collection read in storage
/// order, or the one index both read), or nothing matched.
pub(crate) fn delete_order(storage: &dyn Storage, ask: &Ask) -> Result<Option<Rows>, StorageError> {
    if ask.filter.is_empty() && ask.hint.is_none() {
        return Ok(None);
    }
    if store_order_is_the_plans(storage, ask)? || paged_order_is_the_plans(storage, ask)? {
        return Ok(None);
    }
    let Some(rows) = ordered_rows(storage, ask)? else {
        return Ok(None);
    };
    if rows.is_empty() {
        return Ok(None);
    }
    Ok(Some(rows))
}

/// Whether the store's own paged read of a delete's documents is the plan's
/// order, so none is read ahead to learn it (RM-390).
///
/// That holds for a lone `$geoWithin` over the one `2d` / `2dsphere` index
/// of its field, and for a lone `$in` holding a regex over the one
/// ascending single-field index of its field: mongod's IXSCAN reads the
/// cells (or the `$in`'s intervals) in key order and the store reads the
/// same index, spans in order, a page at a time
/// (`Storage::bounded_span_pages`, `geo_and_elem_match_pages`). Reading
/// every match first to place it deleted nothing within a `maxTimeMS` that
/// mongod's streaming delete keeps part of; the removal order is the same
/// (`tests/mongod_live/test_delete_order_through_geo_and_regex_plans.py`).
/// A hint, a collation, a sort, a second index on the field or an index
/// that is compound, sparse, partial or wildcard each leave the order to be
/// worked out.
fn paged_order_is_the_plans(storage: &dyn Storage, ask: &Ask) -> Result<bool, StorageError> {
    if ask.sort.is_some_and(|s| !s.is_empty()) || ask.hint.is_some() || ask.collation.is_some() {
        return Ok(false);
    }
    let [(field, Bson::Document(ops))] = ask.filter.iter().collect::<Vec<_>>()[..] else {
        return Ok(false);
    };
    if field.starts_with('$') || field == "_id" || ops.len() != 1 {
        return Ok(false);
    }
    let (op, arg) = ops.iter().next().expect("one operator");
    let geo = match (op.as_str(), arg) {
        ("$geoWithin", Bson::Document(_)) => true,
        ("$in", Bson::Array(values)) => {
            if !values
                .iter()
                .any(|v| matches!(v, Bson::RegularExpression(_)))
            {
                return Ok(false);
            }
            false
        }
        _ => return Ok(false),
    };
    let catalog = ask_catalog(storage, ask)?;
    let mut naming = catalog.iter().filter(|ix| ix.position(field).is_some());
    let (Some(index), None) = (naming.next(), naming.next()) else {
        return Ok(false);
    };
    Ok(index.key.len() == 1
        && !index.sparse
        && index.partial.is_none()
        && index.collation.is_none()
        && index.wildcard.is_none()
        && index.clustered.is_none()
        && if geo {
            index.geo.is_some()
        } else {
            index.plain
                && crate::util::as_i64(index.key.get(field).unwrap_or(&Bson::Null)) == Some(1)
        })
}

/// Whether the store, left to pick, already takes the document mongod's
/// plan reads first, so the matches need not be read twice (RM-056).
///
/// That holds for one predicate, an equality or range on a plain scalar,
/// over a field exactly one index leads, when that index is a plain
/// single-field index holding each document once: mongod scans it, and
/// the store's router reads the same index, both by key and then by
/// RecordId. A null, an array, a document, a collation, a hint or a
/// second candidate index each leaves the order to be worked out.
fn store_order_is_the_plans(storage: &dyn Storage, ask: &Ask) -> Result<bool, StorageError> {
    if ask.sort.is_some_and(|s| !s.is_empty()) || ask.hint.is_some() || ask.collation.is_some() {
        return Ok(false);
    }
    let [(field, value)] = ask.filter.iter().collect::<Vec<_>>()[..] else {
        return Ok(false);
    };
    let plain = |v: &Bson| {
        matches!(
            v,
            Bson::Int32(_)
                | Bson::Int64(_)
                | Bson::Double(_)
                | Bson::Decimal128(_)
                | Bson::String(_)
                | Bson::Boolean(_)
                | Bson::DateTime(_)
                | Bson::ObjectId(_)
                | Bson::Timestamp(_)
        ) && !matches!(v, Bson::Double(d) if d.is_nan())
    };
    let simple = field != "_id"
        && !field.starts_with('$')
        && match value {
            Bson::Document(ops) => {
                !ops.is_empty()
                    && ops.iter().all(|(op, v)| {
                        matches!(op.as_str(), "$eq" | "$gt" | "$gte" | "$lt" | "$lte") && plain(v)
                    })
            }
            v => plain(v),
        };
    if !simple {
        return Ok(false);
    }
    let catalog = ask_catalog(storage, ask)?;
    let mut leading = catalog.iter().filter(|ix| ix.position(field) == Some(0));
    let (Some(index), None) = (leading.next(), leading.next()) else {
        return Ok(false);
    };
    Ok(index.key.len() == 1
        && index.plain
        && !index.sparse
        && index.partial.is_none()
        && index.collation.is_none()
        && !index.is_multikey()
        && crate::util::as_i64(index.key.get(field).unwrap_or(&Bson::Null)) == Some(1))
}

/// How many rows a write that changes one document is handed. It takes the
/// first that still matches when it runs.
const WRITE_CANDIDATES: usize = 8;

/// The first rows `ask` matches, in mongod's order, each with the bytes it
/// matched as, for a write that changes one of them. `None`: let the store
/// pick.
pub(crate) fn write_candidates(
    storage: &dyn Storage,
    ask: &Ask,
) -> Result<Option<Rows>, StorageError> {
    // `{_id: value}` names its document: there is no order to find.
    if ask.filter.len() == 1
        && ask
            .filter
            .get("_id")
            .is_some_and(|v| !matches!(v, Bson::Document(_) | Bson::RegularExpression(_)))
    {
        return Ok(None);
    }
    if store_order_is_the_plans(storage, ask)? {
        return Ok(None);
    }
    let Some(rows) = ordered_rows(storage, ask)? else {
        return Ok(None);
    };
    // Nothing matched: the store looks again under its own lock, so an
    // upsert sees what was written since.
    if rows.is_empty() {
        return Ok(None);
    }
    Ok(Some(rows.into_iter().take(WRITE_CANDIDATES).collect()))
}
/// What a read other than a `find`'s plans for ([`counted_plan`]).
#[derive(Clone, Copy)]
pub(crate) enum Planned<'a> {
    /// A `count`, with its `skip` and `limit`.
    Count { skip: i64, limit: i64 },
    /// A `distinct` of `key`.
    Distinct(&'a str),
    /// An update's or a delete's read: of one document or of every match
    /// (`multi`), a `findAndModify`'s (`returns`, under the command's sort).
    Write {
        delete: bool,
        multi: bool,
        upsert: bool,
        returns: bool,
    },
}

/// The plan mongod runs for a `count`, a `distinct` or a write's read of
/// `ask`, when a stream can run it (`stream::Stream`) and so count the keys
/// and documents it examines as it reads (RM-023): the same conditions as a
/// `find`'s ([`stream_plan`]), a sort of whole documents included. `None`:
/// read as before.
pub(crate) fn counted_plan(
    storage: &dyn Storage,
    ask: &Ask,
    planned: Planned,
) -> Result<Option<Node>, StorageError> {
    Ok(counted_tried(storage, ask, planned)?.map(|(plan, _)| plan))
}

/// [`counted_plan`], with what the trial of a contested plan left buffered.
fn counted_tried(
    storage: &dyn Storage,
    ask: &Ask,
    planned: Planned,
) -> Result<Option<(Node, Option<TrialBuffer>)>, StorageError> {
    planned_by_join(storage, ask);
    if !storage.can_stream(ask.db, ask.coll)? {
        return Ok(None);
    }
    if ask.sort.is_some_and(|s| !plain_sort(s)) {
        return Ok(None);
    }
    if crate::near::find_near(ask.filter)?.is_some()
        || geo::hinted_geo(storage, ask.db, ask.coll, ask.hint)?.is_some()
    {
        return Ok(None);
    }
    let mut catalog = ask_catalog(storage, ask)?;
    // A collection that is not there is planned as an EOF, which mongod
    // makes without its planner: no check of its own (RM-357). An upsert is
    // not: it creates the collection first, and plans its write over the
    // `_id` index the new collection has, so an `_id` lookup there is
    // IDHACK (RM-1122; measured 8.2.11, 2026-12-10).
    let missing =
        matches!(planned, Planned::Write { .. }) && !storage.collection_exists(ask.db, ask.coll)?;
    let creating = missing && matches!(planned, Planned::Write { upsert: true, .. });
    if missing && !creating {
        return Ok(None);
    }
    if creating {
        catalog = vec![Arc::new(super::IndexInfo {
            name: "_id_".to_string(),
            key: doc! { "_id": 1 },
            unique: true,
            sparse: false,
            partial: None,
            multikey_paths: vec![vec![]],
            several_points: false,
            version: 2,
            collation: None,
            plain: true,
            geo: None,
            wildcard: None,
            text: None,
            whole_text: None,
            text_multikey: false,
            clustered: None,
        })];
    }
    let canonical = parsed::parsed_query_under(ask.filter, ask.collation);
    let implied = super::plan::answered_once(|partial: &Document| {
        storage.query_implies_partial(ask.filter, partial)
    });
    let Ok(hint) = resolve_hint(ask.hint, &catalog) else {
        return Ok(None);
    };
    let (skip, limit) = match planned {
        Planned::Count { skip, limit } => (skip, limit),
        // A write under a sort is of one document, its query's limit; one
        // under none has no limit, a `findAndModify`'s included.
        Planned::Write { .. } => (0, i64::from(ask.sort.is_some_and(|s| !s.is_empty()))),
        _ => (0, ask.limit),
    };
    // A `findAndModify`'s projection is part of its plan: with one, an
    // `_id` lookup is read by IDHACK under it, not by the express path
    // (RM-357).
    let projection = match planned {
        Planned::Write { returns: true, .. } => ask.asked.projection.filter(|p| !p.is_empty()),
        _ => None,
    };
    let query = Query {
        canonical: &canonical,
        sort: ask.sort,
        projection,
        skip,
        limit,
        spent: false,
        hint,
        collation: ask.collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: ask.asked.no_fields,
        projected: matches!(planned, Planned::Distinct(_)) && projected(ask),
        read_behind: false,
        wanted: None,
        sbe: ask.asked.sbe,
        implies: &implied,
        oplog: plan::OplogRead::of(ask.db, ask.coll, false),
        trial: None,
    };
    // An `_id` point write is made without the planner: no candidate.
    let by_id = match planned {
        Planned::Write {
            upsert, returns, ..
        } => plan::id_point_write(&query, &catalog, upsert, returns),
        _ => false,
    };
    // Only an `_id` point write is planned over a collection to be created.
    if creating && !by_id {
        return Ok(None);
    }
    let contested = !by_id && plan::contested(&query, &catalog);
    if contested && !tries_write(ask, planned) {
        return Ok(None);
    }
    let (plan, buffer) = match planned {
        Planned::Write {
            delete,
            multi,
            upsert,
            returns,
        } if contested => {
            let Some(tried) = tried_write(
                storage,
                ask,
                &query,
                &catalog,
                &canonical,
                (
                    delete,
                    batches(storage, ask, delete, multi)?,
                    upsert,
                    returns,
                ),
            )?
            else {
                return Ok(None);
            };
            tried
        }
        Planned::Count { .. } if contested => {
            let Some(tried) =
                tried_by_cache(storage, ask, &query, &catalog, &canonical, false, |q| {
                    plan::count(q, &catalog)
                })?
            else {
                return Ok(None);
            };
            tried
        }
        Planned::Count { .. } => (plan::count(&query, &catalog), None),
        Planned::Distinct(key) if contested => {
            let asked = !ask.filter.is_empty();
            let Some(tried) =
                tried_by_cache(storage, ask, &query, &catalog, &canonical, false, |q| {
                    plan::distinct(q, &catalog, key, asked)
                })?
            else {
                return Ok(None);
            };
            tried
        }
        Planned::Distinct(key) => (
            plan::distinct(&query, &catalog, key, !ask.filter.is_empty()),
            None,
        ),
        Planned::Write {
            delete,
            multi,
            upsert,
            returns,
        } => (
            plan::write(
                &query,
                &catalog,
                delete,
                batches(storage, ask, delete, multi)?,
                upsert,
                returns,
                plan::id_in(ask.filter, &canonical),
            ),
            None,
        ),
    };
    // What the plan reads, below the stage that counts, updates or deletes.
    let read = match &plan {
        Node::Count(input) | Node::Update(input) | Node::Delete { input, .. } => input.as_ref(),
        other => other,
    };
    if matches!(read, Node::Subplan(_)) && mentions_geo(ask.filter) {
        return Ok(None);
    }
    let elsewhere = !matches!(access(read), Node::CollScan { .. })
        || ask
            .hint
            .is_some_and(|h| !matches!(h, Bson::Document(d) if d.is_empty()));
    if geo::scan(storage, ask.db, ask.coll, ask.filter, None, elsewhere)?.is_some() {
        return Ok(None);
    }
    Ok(Some((plan, buffer)))
}

/// Whether a contested `planned` read is tried here, before anything is
/// read: a write, which mongod tries over what its candidate plans reach
/// and then writes each document the winner returns, so that a write of
/// many out of time part-way has written some (RM-390) and a write of one
/// reads only as far as its trial (RM-610); or a `distinct` or a
/// `count`, whose line
/// counts what the winner examined (RM-363). A write's trial runs the
/// filters itself ([`trial_can_run_filters`]), an index intersection among
/// its candidates included (RM-363): it is not given every match first,
/// which would read them all before the first write. A write under a sort
/// is of one document, and is tried over every match, as a sorted `find` is.
fn tries_write(ask: &Ask, planned: Planned) -> bool {
    match planned {
        Planned::Write { .. } if ask.sort.is_some_and(|s| !s.is_empty()) => {
            ask.hint.is_none() && !mentions_geo(ask.filter)
        }
        Planned::Write { .. } => trial_can_run_filters(ask),
        Planned::Distinct(_) | Planned::Count { .. } => !mentions_geo(ask.filter),
    }
}

/// Whether `filter` can fail on a document it is run on (it holds an
/// `$expr`): its trial then runs the filters itself, over only what its
/// plans reach, whatever its candidates and its sort, since mongod's fails
/// with what it meets there and with nothing past it (RM-937). Not beside a
/// geo predicate, which is read with its own scan.
pub(super) fn can_fail(filter: &Document) -> bool {
    super::stream::runs_expr(filter) && !mentions_geo(filter)
}

/// Whether mongod's trial of a contested read can be run here over only
/// what its candidates' scans reach, the filters run by the trial itself
/// (RM-390, RM-610), rather than over every match read first: no hint, no
/// sort, no geo predicate (read with its own scan), and candidates that each
/// read through one index (no index intersection, no rooted `$or`).
fn trial_runs_filters(ask: &Ask, query: &Query, catalog: &[Arc<super::IndexInfo>]) -> bool {
    trial_can_run_filters(ask) && plan::single_index_candidates(query, catalog)
}

/// Whether a trial can run `ask`'s filters itself, whatever its candidates:
/// no hint, no sort, no geo predicate. An `$expr` reads the command's
/// variables, which the trial's documents carry (`plan::Docs::vars`).
fn trial_can_run_filters(ask: &Ask) -> bool {
    ask.hint.is_none() && ask.sort.is_none_or(|s| s.is_empty()) && !mentions_geo(ask.filter)
}

/// Whether a write is a delete mongod batches.
fn batches(
    storage: &dyn Storage,
    ask: &Ask,
    delete: bool,
    multi: bool,
) -> Result<bool, StorageError> {
    Ok(delete && multi && storage.batches_deletes(ask.db, ask.coll)?)
}

/// The plan mongod runs for a contested write of many ([`tries_write`]):
/// its candidates tried through the plan cache, as the command's own read
/// consults and writes it, over only what each candidate's scan reaches
/// in the works the trial takes (`Lazy::reached`) -- not over every match
/// read first, which read the whole collection before the first write.
fn tried_write(
    storage: &dyn Storage,
    ask: &Ask,
    query: &Query,
    catalog: &[Arc<super::IndexInfo>],
    canonical: &Document,
    (delete, batched, upsert, returns): (bool, bool, bool, bool),
) -> Result<Option<(Node, Option<TrialBuffer>)>, StorageError> {
    tried_by_cache(storage, ask, query, catalog, canonical, true, |q| {
        plan::write(
            q,
            catalog,
            delete,
            batched,
            upsert,
            returns,
            plan::id_in(ask.filter, canonical),
        )
    })
}

/// A contested read's plan chosen by mongod's trial through the plan
/// cache, over only what each candidate's scan reaches: a write's
/// ([`tried_write`]) or a `distinct`'s, whose line then counts what the
/// winner examined (RM-363).
fn tried_by_cache(
    storage: &dyn Storage,
    ask: &Ask,
    query: &Query,
    catalog: &[Arc<super::IndexInfo>],
    canonical: &Document,
    write: bool,
    build: impl FnOnce(&Query) -> Node,
) -> Result<Option<(Node, Option<TrialBuffer>)>, StorageError> {
    let ask = Ask {
        db: ask.db,
        coll: ask.coll,
        filter: ask.filter,
        sort: ask.sort,
        hint: ask.hint,
        collation: ask.collation,
        vars: ask.vars,
        limit: ask.limit,
        asked: crate::near::Asked {
            cached: true,
            ..ask.asked
        },
    };
    // A trial that cannot run the filters itself (an index intersection
    // among the candidates) is given every match, as a
    // `find`'s is ([`tried`]); a write's runs them, an intersection
    // included, but for one under a sort ([`tries_write`]).
    let runs_filters = write && trial_can_run_filters(&ask);
    let fails = can_fail(ask.filter);
    let rows = if runs_filters || fails || trial_runs_filters(&ask, query, catalog) {
        None
    } else {
        match storage.matching_rows(
            ask.db,
            ask.coll,
            &super::stream::expr_last(ask.filter),
            ask.hint,
            ask.collation,
            ask.vars,
        )? {
            Some(matched) => Some(matched.rows),
            None => return Ok(None),
        }
    };
    let hook = ReadCache::new(storage, &ask, canonical.clone(), catalog_of(storage, &ask)?)?;
    let whole = Lazy::new(storage, &ask, rows.as_ref(), catalog, canonical);
    let trial = plan::Trial {
        total: None,
        matched: rows.as_ref().map(|r| r.len()),
        whole: &whole,
        ranked: Default::default(),
        cache: hook.as_ref().map(|h| h as &dyn plan::CacheHook),
        cached_ran: Default::default(),
        failure: plan::Failure::watching(fails),
    };
    let plan = build(&Query {
        trial: Some(&trial),
        ..query.clone()
    });
    trial.failure.check()?;
    note_ran(&ask, &plan);
    // The write ran the plan cache's active plan, or a trial's winner; a
    // rooted `$or`'s branches are planned one by one, and mongod says
    // neither (measured 8.2.11, RM-901).
    if hook.is_some() && !subplanned(write_read(&plan)) {
        let from_plan_cache = trial.cached_ran.get();
        crate::opdebug::note_planned(crate::opdebug::Planned {
            from_multi_planner: !from_plan_cache,
            from_plan_cache,
        });
    }
    // A rooted `$or`'s branches are tried one by one and their results
    // dropped.
    let buffer =
        (!subplanned(write_read(&plan))).then(|| trial_buffer(&trial, plan::trial_need(query)));
    Ok(Some((plan, buffer)))
}

/// What a write's read of its documents found, run as mongod's plan runs
/// it ([`write_selection`]).
pub(crate) struct Selection {
    /// The first match itself, for a `findAndModify` or an update under a
    /// sort.
    pub first: Option<Vec<u8>>,
    /// That match's row, with the bytes it matched as: the write takes it,
    /// and does not test it again unless another writer changed it since
    /// (RM-391).
    pub matched: Vec<(RecordId, Vec<u8>)>,
    pub keys_examined: i64,
    pub docs_examined: i64,
    pub summary: String,
    /// What the read's stages did, for the write's `execStats` (RM-359).
    pub run: Option<super::stream::WriteRun>,
    /// A write of many's read, not yet run: the write runs it, a pull at a
    /// time, as it takes its documents ([`pinned`]). Its counts and `run`
    /// are noted then.
    pub pending: Option<Box<PendingRead>>,
    /// A write of one whose read ran to its end and matched nothing: the
    /// write takes no document, as mongod tests each document's filter once
    /// (RM-855), and an upsert inserts.
    pub missed: bool,
    /// The read of a write of one, stopped after its match: it reads on
    /// should that document no longer match when the write takes it
    /// ([`write_selected`]). `None` for an `_id` point write, whose document the
    /// store looks up.
    rest: Option<Box<super::stream::Stream>>,
    /// A read that ran whole and is not kept to read on (a `$text`'s, a
    /// text index's that a hint names).
    whole: Option<Takes>,
}

/// What a write takes of a read that ran whole: the documents it found and
/// no other.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Takes {
    /// The one it found. Should that no longer match, the statement begins
    /// again.
    One,
    /// Each it found that still matches.
    Many,
}

impl Selection {
    /// What a write's read that ran whole found: `rows`, which are all the
    /// documents a write of many takes, and the one a write of one does.
    pub(super) fn of_whole(rows: Vec<(RecordId, Vec<u8>)>, multi: bool) -> Self {
        Selection {
            first: rows.first().map(|(_, blob)| blob.clone()),
            missed: rows.is_empty(),
            matched: rows,
            keys_examined: 0,
            docs_examined: 0,
            summary: String::new(),
            run: None,
            pending: None,
            rest: None,
            whole: Some(if multi { Takes::Many } else { Takes::One }),
        }
    }

    /// What a write of one's read found, stopped after its first match.
    fn of_one(batch: super::stream::Batch, rest: Box<super::stream::Stream>) -> Self {
        Selection {
            first: batch.docs.first().cloned(),
            missed: batch.rids.is_empty(),
            matched: batch.rids.into_iter().zip(batch.docs).collect(),
            keys_examined: batch.keys_examined,
            docs_examined: batch.docs_examined,
            summary: String::new(),
            run: None,
            pending: None,
            rest: Some(rest),
            whole: None,
        }
    }
}

/// A write of many's read, run as the write takes its documents (RM-323):
/// mongod's update and delete stages pull each document from the plan and
/// write it before reading the next, so a read interrupted or failing
/// part-way leaves what was written before.
pub(crate) struct PendingRead {
    stream: super::stream::Stream,
    plan: Node,
    summary: String,
    started_ms: i64,
    profiled: bool,
    /// What the trial of a contested plan left buffered, read by the first
    /// pull, before the first write; and whether the write upserts.
    buffer: Option<TrialBuffer>,
    upsert: bool,
}

/// The read below a write's UPDATE or DELETE stage.
fn write_read(plan: &Node) -> &Node {
    match plan {
        Node::Update(input) | Node::Delete { input, .. } => input.as_ref(),
        other => other,
    }
}

/// Read what the trial of a write's contested plan, whose read is `read`,
/// left buffered, before the write takes its first document.
fn buffer_write_trial(
    stream: &mut super::stream::Stream,
    storage: &dyn Storage,
    read: &Node,
    buffer: TrialBuffer,
    upsert: bool,
    batched: bool,
) -> Result<(), StorageError> {
    stream.buffer_trial(
        storage,
        buffer.results,
        buffer.ended,
        buffer.cached.then_some(read),
    )?;
    if batched {
        stream.works_to_end();
    } else {
        stream.ends_with_trial(upsert);
    }
    Ok(())
}

/// The documents a write takes ([`pinned`]).
pub(crate) enum Pin {
    /// The store's own candidates, those of them read as these bytes
    /// matched already.
    Store(Vec<(RecordId, Vec<u8>)>),
    /// These rows, in this order, each with the bytes it matched as.
    Rows(Vec<(RecordId, Vec<u8>)>),
    /// What this read returns, as the write reaches it.
    Read(Box<PendingRead>),
}

impl Pin {
    /// The rows `rows` names, or the store's candidates when there are none.
    pub(crate) fn rows(rows: Option<Vec<(RecordId, Vec<u8>)>>) -> Self {
        match rows {
            Some(rows) if !rows.is_empty() => Pin::Rows(rows),
            _ => Pin::Store(Vec::new()),
        }
    }

    /// A selection's documents: its pending read, else the row its read of
    /// `one` document found (or none), else the store's own candidates.
    fn of(selection: Selection, one: bool) -> Self {
        match selection.pending {
            Some(read) => Pin::Read(read),
            None if one => Pin::Rows(selection.matched),
            None => Pin::Store(selection.matched),
        }
    }
}

/// A write of the documents its read selects ([`write_selection`]):
/// `write(upsert)` through `storage`, over what the selection names.
///
/// A write of one takes the document its read stopped at. When another
/// writer changed it since, so that it no longer matches, the read goes on
/// from there, as mongod's update and delete stages skip a document that
/// `ensureStillMatches` refuses; under a sort the statement begins again,
/// as mongod's throws a write conflict (`shouldRestartUpdateIfNoLongerMatches`).
/// Only a read that reached its end upserts, and it does not look again
/// (RM-843). An insert that meets a duplicate of the very key its query
/// asks for lost a race to it: the statement begins again and updates that
/// document, as mongod's does (`shouldRetryUpsertException`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_selected<T>(
    storage: &dyn Storage,
    mut selection: Selection,
    query: &Document,
    upsert: bool,
    sorted: bool,
    select: impl Fn() -> Result<Option<Selection>, StorageError>,
    matched: impl Fn(&T) -> usize,
    mut write: impl FnMut(bool) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let mut retried = false;
    loop {
        let one = selection.rest.take();
        let whole = selection.whole;
        let missed = selection.missed;
        // The store inserts when it finds nothing, unless the document it
        // was to update is one the read found.
        let inserts = upsert && (missed || (one.is_none() && whole.is_none()));
        let again = match pinned(
            storage,
            Pin::of(selection, one.is_some() || whole.is_some()),
            || write(inserts),
        ) {
            Err(StorageError::DuplicateKey(at)) if inserts && !retried && names_key(query, &at) => {
                // A write of many reads as it writes, so whether it finds the
                // document now is not known yet: it is tried once more.
                retried = one.is_none();
                match select()? {
                    Some(found) if found.pending.is_some() || found.first.is_some() => found,
                    _ => return Err(StorageError::DuplicateKey(at)),
                }
            }
            Ok(done) => match one {
                Some(mut stream) if !missed && matched(&done) == 0 => {
                    if sorted {
                        let Some(found) = select()? else {
                            return Ok(done);
                        };
                        found
                    } else {
                        let batch = stream.next_batch(storage, 1, usize::MAX)?;
                        Selection::of_one(batch, stream)
                    }
                }
                None if whole == Some(Takes::One) && !missed && matched(&done) == 0 => {
                    let Some(found) = select()? else {
                        return Ok(done);
                    };
                    found
                }
                _ => return Ok(done),
            },
            Err(e) => return Err(e),
        };
        selection = again;
        crate::profiler::note_examined_more(selection.keys_examined, selection.docs_examined);
    }
}

/// Whether `query` asks for the very key an insert found taken: an equality
/// on each of the index's fields and on nothing else.
pub(crate) fn names_key(query: &Document, at: &crate::storage::DuplicateKey) -> bool {
    let (Some(pattern), Some(key)) = (&at.key_pattern, &at.key_value) else {
        return false;
    };
    query.len() == pattern.len()
        && query.iter().all(|(field, asked)| {
            let asked = match asked {
                Bson::Document(d) if d.keys().next().is_some_and(|k| k.starts_with('$')) => {
                    match (d.len(), d.get("$eq")) {
                        (1, Some(v)) => v,
                        _ => return false,
                    }
                }
                Bson::RegularExpression(_) => return false,
                v => v,
            };
            pattern.contains_key(field)
                && key.get(field).is_some_and(|k| {
                    secantus_core::order::cmp(k, asked) == std::cmp::Ordering::Equal
                })
        })
}

/// The read of a write's documents, run as mongod's plan for it runs
/// (RM-023): its keys and documents examined as the plan examines them --
/// up to the first match for a write of one (to the end of its trial, when
/// its plan was contested), every match for a write of many. `None`: the plan is not one a stream runs, and the write reads as
/// before.
pub(crate) fn write_selection(
    storage: &dyn Storage,
    ask: &Ask,
    planned: Planned,
) -> Result<Option<Selection>, StorageError> {
    let Planned::Write {
        multi,
        delete,
        upsert,
        ..
    } = planned
    else {
        return Ok(None);
    };
    if crate::text::holds(ask.filter) {
        return super::text::selection(storage, ask, delete, multi).map(Some);
    }
    if let Some((spec, key)) = geo::hinted_text(storage, ask.db, ask.coll, ask.hint)? {
        // Only the documents the index has entries for are read.
        let of_one = Ask {
            limit: i64::from(!multi),
            ..*ask
        };
        let rows = ordered_rows(storage, &of_one)?.unwrap_or_default();
        let mut keys_examined = 0;
        for (_, blob) in &rows {
            let doc = secantus_core::bsondoc::from_bytes(blob)
                .map_err(|e| StorageError::Internal(e.to_string()))?;
            keys_examined += spec.keys(&doc).map_or(0, |keys| keys.len() as i64);
        }
        return Ok(Some(Selection {
            docs_examined: rows.len() as i64,
            keys_examined,
            summary: format!(
                "IXSCAN {}",
                crate::argtypes::render_stage_value(&Bson::Document(key))
            ),
            ..Selection::of_whole(rows, multi)
        }));
    }
    let started_ms = super::stream::clock_ms();
    let Some((plan, buffer)) = counted_tried(storage, ask, planned)? else {
        return Ok(None);
    };
    let mut leaves_of = Vec::new();
    super::summary::leaves_of(&plan, &mut leaves_of);
    // The read below the UPDATE or DELETE stage.
    let unprojected = match &plan {
        Node::Projection { input, .. } => input.as_ref(),
        other => other,
    };
    let read = match unprojected {
        Node::Update(input) | Node::Delete { input, .. } => input.as_ref(),
        other => other,
    };
    // An `_id` point write (`EXPRESS_IXSCAN`, `IDHACK`): one key and one
    // document when it is there, none when it is not.
    let point = match read {
        Node::IdHack(value) => Some(value.clone()),
        Node::ExpressWrite { value, .. } => Some(value.clone()),
        _ => match &plan {
            Node::ExpressWrite { value, .. } => Some(value.clone()),
            _ => None,
        },
    };
    if let Some(value) = point {
        // The classic `UPDATE` / `DELETE` over `IDHACK` has a yield policy,
        // where the express write has none: one `work()` of its executor is
        // one ping of its tracker, which yields at one iteration or none
        // (an `_id` upsert over a document or an insert, measured 8.2.11,
        // 2026-12-16, RM-355).
        if matches!(read, Node::IdHack(_)) {
            secantus_core::deadline::work_units(1).map_err(|_| super::stream::out_of_time())?;
        }
        let found = if storage.collection_exists(ask.db, ask.coll)? {
            storage.find(ask.db, ask.coll, &doc! { "_id": value }, None, None)?
        } else {
            Vec::new()
        };
        let n = i64::from(!found.is_empty());
        let summary = match &plan {
            Node::ExpressWrite { .. } => format!(
                "EXPRESS_IXSCAN {{ _id: 1 }},{}",
                if delete {
                    "EXPRESS_DELETE"
                } else {
                    "EXPRESS_UPDATE"
                }
            ),
            _ => "IDHACK".to_string(),
        };
        return Ok(Some(Selection {
            first: found.into_iter().next(),
            matched: Vec::new(),
            keys_examined: n,
            docs_examined: n,
            summary,
            run: crate::profiler::profiled().then(|| super::stream::WriteRun {
                delete_batch_docs: storage.batched_delete_targets().batch_docs,
                plan: plan.clone(),
                read: None,
                examined: n,
                started_ms,
                tried: None,
            }),
            pending: None,
            missed: false,
            rest: None,
            whole: None,
        }));
    }
    let opts = super::stream::Options {
        collation: ask.collation,
        sort_budget: Some((secantus_core::memlimit::budgets(), true)),
        ..Default::default()
    };
    let Some(mut stream) =
        super::stream::Stream::of_plan_with(read, ask.db, ask.coll, ask.filter, ask.vars, &opts)?
    else {
        return Ok(None);
    };
    let mut indexes = Vec::new();
    used_indexes(read, &mut indexes);
    stream.for_write(indexes, matches!(plan, Node::Delete { batched: true, .. }));
    let summary = leaves_of.join(", ");
    // Only a profile entry reports the stages (`execStats`).
    let profiled = crate::profiler::profiled();
    let run = |stream: &super::stream::Stream| {
        profiled.then(|| super::stream::WriteRun {
            delete_batch_docs: storage.batched_delete_targets().batch_docs,
            plan: plan.clone(),
            read: stream.report_with(read, Default::default()),
            examined: 0,
            started_ms,
            tried: None,
        })
    };
    if multi {
        return Ok(Some(Selection {
            first: None,
            matched: Vec::new(),
            keys_examined: 0,
            docs_examined: 0,
            summary: summary.clone(),
            run: None,
            pending: Some(Box::new(PendingRead {
                stream,
                plan,
                summary,
                started_ms,
                profiled,
                buffer,
                upsert,
            })),
            missed: false,
            rest: None,
            whole: None,
        }));
    }
    // A write of one stops at the first match, and counts to there; past a
    // trial, whose results the winner returned before the write took its
    // first, it counts what the winner examined in it (RM-363).
    if let Some(buffer) = buffer {
        let _active = secantus_core::collation::activate(ask.collation);
        buffer_write_trial(&mut stream, storage, read, buffer, upsert, false)?;
    }
    let tried_at = (profiled && buffer.is_some()).then(|| stream.works(read));
    let batch = stream.next_batch(storage, 1, usize::MAX)?;
    let mut counted = run(&stream);
    if let (Some(run), Some(at), Some(buffer)) = (&mut counted, tried_at, buffer) {
        let handed = batch.docs.len().min(buffer.results) as i64;
        run.tried = Some(stream.tried_run(read, at, handed));
    }
    Ok(Some(Selection {
        summary,
        run: counted,
        ..Selection::of_one(batch, Box::new(stream))
    }))
}

/// A read made whole as mongod's plan makes it ([`find_counted`]).
pub(crate) struct Counted {
    pub docs: Vec<Vec<u8>>,
    pub keys_examined: i64,
    pub docs_examined: i64,
    /// The plan's summary, where a trial chose the plan or its branches',
    /// which the catalog alone cannot name (RM-939).
    pub summary: Option<String>,
    /// What the plan's blocking sort of documents took in, in the order it
    /// took it, when `keep_sort_input` asked and the plan has one.
    pub sort_input: Option<Vec<Vec<u8>>>,
    /// The read outgrew [`super::stream::LARGE`]: `docs` is what it returned
    /// until then, and this goes on from there.
    pub rest: Option<Box<super::stream::Stream>>,
    /// The plan's blocking sort was not run: `docs` and `rest` are what it
    /// takes in.
    pub unsorted: bool,
    /// The projection the plan runs below its blocking sort, which sizes the
    /// documents by what it leaves of them ([`super::stream::Projected`]).
    pub project: Option<super::stream::Projected>,
    /// Whether the plan that ran sorts in memory, which only a trial may
    /// know ([`sorts_in_memory`] plans without one).
    pub sorts: bool,
}

/// A read mongod answers with a COUNT_SCAN (RM-494): a pipeline's query
/// whose group reads no field ([`super::pipeline_reads_no_field`]), over a
/// plan of one index scan its documents need not be fetched for. The scan
/// counts the index's keys and reads no document; each key is an empty
/// document for the group to count. `large` as [`find_counted`] has it.
/// `None`: mongod keeps the plan.
fn keys_counted(
    storage: &dyn Storage,
    ask: &Ask,
    plan: &Node,
    large: bool,
) -> Result<Option<Counted>, StorageError> {
    // A skip or a limit in front keeps the IXSCAN, one interval or not.
    let paged = ask.limit != 0 || ask.asked.skip != 0 || ask.asked.limit != 0;
    let plan = match plan {
        Node::Limit(_, input) => input,
        plan => plan,
    };
    // One interval is a COUNT_SCAN; several, the bare IXSCAN
    // mongod names, read from the keys alike (RM-1019).
    let (scan, named) = match super::count_scan_of(plan) {
        Some(Node::CountScan(ix)) if paged => (Node::CountScan(ix.clone()), Node::IxScan(ix)),
        Some(scan) => (scan.clone(), scan),
        None => match super::points_scan_of(plan) {
            Some(ix) => (Node::CountScan(ix.clone()), Node::IxScan(ix)),
            None => return Ok(None),
        },
    };
    let opts = super::stream::Options {
        collation: ask.collation,
        ..Default::default()
    };
    let Some(mut stream) =
        super::stream::Stream::of_count(&scan, ask.db, ask.coll, ask.filter, ask.vars, &opts)?
    else {
        return Ok(None);
    };
    let seeks = super::points_seek(plan).is_none_or(|seek| seek.generic.is_none());
    stream.count_as_sbe(seeks);
    if ask.limit > 0 {
        stream.stop_after(ask.limit);
    }
    if ask.asked.sbe {
        stream.pings_as_sbe();
    }
    let (all, ended) = if large {
        stream.read_held(storage)?
    } else {
        (stream.read_all(storage)?, true)
    };
    let mut summary = Vec::new();
    super::summary::leaves_of(&named, &mut summary);
    Ok(Some(Counted {
        docs: vec![super::stream::EMPTY.to_vec(); all.docs.len()],
        keys_examined: all.keys_examined,
        docs_examined: all.docs_examined,
        summary: Some(summary.join(", ")),
        sort_input: None,
        rest: (!ended).then(|| Box::new(stream)),
        unsorted: false,
        project: None,
        sorts: false,
    }))
}

/// [`find`], run as mongod's plan for the read runs when a stream can run
/// it (RM-023): every document, in the plan's order (a sort of whole
/// documents included), with the keys and documents it examined. `limit`
/// is the plan's (0: none); `projection` decides whether the plan covers
/// the read. `keep_sort_input`: also hand back what a blocking sort of
/// documents took in, in the plan's order, for the pipeline's `$sort` to
/// count as mongod's sorter does (RM-399). `large`: a read past
/// [`super::stream::LARGE`] stops there, to be read on ([`Counted::rest`]).
/// `None`: read as before.
pub(crate) fn find_counted(
    storage: &dyn Storage,
    ask: &Ask,
    projection: Option<&Document>,
    keep_sort_input: bool,
    large: bool,
) -> Result<Option<Counted>, StorageError> {
    let flags = StreamFlags {
        sorts_documents: true,
        ..Default::default()
    };
    // A plan two or more indexes contest is chosen by mongod's trial, run
    // through the plan cache, when the caller asks for the cache (RM-363):
    // the winner's trial results are read first, and the read goes on from
    // where it stopped, counting what the winner examined.
    let planned = if ask.asked.cached {
        stream_tried(storage, ask, 0, ask.limit, projection, false, flags)?
    } else {
        stream_plan(storage, ask, 0, ask.limit, projection, false, flags)?.map(|plan| (plan, None))
    };
    let Some((plan, trial)) = planned else {
        return Ok(None);
    };
    if ask.asked.no_fields {
        if let Some(counted) = keys_counted(storage, ask, &plan, large)? {
            return Ok(Some(counted));
        }
    }
    let summary = (trial.is_some() || subplanned(&plan))
        .then(|| super::summary::summary_of_plan(&plan, storage, ask.db, ask.coll))
        .flatten();
    // No budget here: the pipeline's leading `$sort` holds the sort to its
    // budget and counts its spills, once (a second count doubled them).
    let opts = super::stream::Options {
        collation: ask.collation,
        keep_sort_input,
        ..Default::default()
    };
    let Some(mut stream) =
        super::stream::Stream::of_plan_with(&plan, ask.db, ask.coll, ask.filter, ask.vars, &opts)?
    else {
        return Ok(None);
    };
    if ask.asked.sbe {
        stream.pings_as_sbe();
        if super::seeks_intervals(&plan) {
            stream.seeks_as_sbe();
        }
    }
    if let Some(trial) = trial {
        let _active = secantus_core::collation::activate(ask.collation);
        stream.buffer_trial(
            storage,
            trial.results,
            trial.ended,
            trial.cached.then_some(&plan),
        )?;
    }
    let project = stream.projected_below_sort();
    let unsorted = large && stream.outgrows_sort(storage)?;
    let (all, ended) = if large {
        stream.read_held(storage)?
    } else {
        (stream.read_all(storage)?, true)
    };
    Ok(Some(Counted {
        docs: all.docs,
        keys_examined: all.keys_examined,
        docs_examined: all.docs_examined,
        summary,
        sort_input: stream.take_sort_input(),
        rest: (!ended).then(|| Box::new(stream)),
        unsorted,
        project,
        sorts: has_sort(&plan),
    }))
}

/// The projection the plan of `ask` runs below its blocking sort, which then
/// holds what it leaves of each document.
pub(crate) fn projected_below_sort(
    storage: &dyn Storage,
    ask: &Ask,
    projection: Option<&Document>,
) -> Option<super::stream::Projected> {
    let flags = StreamFlags {
        sorts_documents: true,
        ..Default::default()
    };
    let plan = stream_plan(storage, ask, 0, ask.limit, projection, false, flags).ok()??;
    let opts = super::stream::Options {
        collation: ask.collation,
        ..Default::default()
    };
    super::stream::Stream::of_plan_with(&plan, ask.db, ask.coll, ask.filter, ask.vars, &opts)
        .ok()??
        .projected_below_sort()
}

/// Whether a `$near` hinted to a geo index is planned by mongod as a scan of
/// the whole index: no predicate bounds a field ahead of the geo one, the
/// case it refuses unhinted (`plan::near_refusal`; RM-783, RM-785).
fn hinted_near_scans_whole_index(
    storage: &dyn Storage,
    ask: &Ask<'_>,
    near: &crate::near::Found,
) -> Result<bool, StorageError> {
    let catalog = crate::explain::catalog_of_collection(storage, ask.db, ask.coll)?;
    let canonical = crate::explain::parsed_query(ask.filter);
    let implies = super::plan::answered_once(|partial: &Document| {
        storage.query_implies_partial(ask.filter, partial)
    });
    Ok(crate::explain::near_refusal(
        &canonical,
        &near.field,
        &near.near,
        &catalog,
        &implies,
        ask.collation,
    )
    .is_some())
}
