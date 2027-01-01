//! SBE stages (`exec/sbe/stages/`): `scan`, `filter`, `limit` /
//! `limitskip`, `project` and `group` (`HashAggStage`), run over a collection's documents with the statistics
//! each one keeps (`PlanStageStats` / `SpecificStats`), and printed as
//! mongod's `debugPrint` prints them.

use super::bounds_checker::GenericBounds;
use super::corr;
use super::expr::{compare, Env, Expr, Slot, Value};
use crate::index_bytes::Edge;
use bson::{Bson, Document};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// An accumulator of a `group` stage: the function `HashAggStage` steps
/// with each row, and what it prints.
#[derive(Clone, Debug)]
pub(crate) enum AggFn {
    /// `count()`.
    Count,
    /// `sum(e)`.
    Sum,
    /// `aggDoubleDoubleSum(e)`.
    DoubleDoubleSum,
    /// `first(e)` / `last(e)`.
    First,
    Last,
    /// `min(e)` / `max(e)`.
    Min,
    Max,
    /// `addToArrayCapped(e, cap)` / `addToSetCapped(e, cap)`.
    AddToArray(i32),
    AddToSet(i32),
    /// `addToSet(e)`: a `$lookup`'s foreign key set (`aggSetUnion` merges
    /// its spills).
    AddToSetUncapped,
    /// `collAddToSet(collator, e)`: the same under the collator in the
    /// slot (`aggCollSetUnion` merges its spills); the active collation
    /// is the collator's.
    CollAddToSet(Slot),
}

impl AggFn {
    pub fn name(&self) -> &'static str {
        match self {
            AggFn::Count => "count",
            AggFn::Sum => "sum",
            AggFn::DoubleDoubleSum => "aggDoubleDoubleSum",
            AggFn::First => "first",
            AggFn::Last => "last",
            AggFn::Min => "min",
            AggFn::Max => "max",
            AggFn::AddToArray(_) => "addToArrayCapped",
            AggFn::AddToSet(_) => "addToSetCapped",
            AggFn::AddToSetUncapped => "addToSet",
            AggFn::CollAddToSet(_) => "collAddToSet",
        }
    }

    /// The accumulator's state after one more row whose argument is `v`.
    pub(super) fn step(&self, state: Value, v: Value) -> Value {
        match self {
            AggFn::Count => Some(Bson::Int64(match state {
                Some(Bson::Int64(n)) => n + 1,
                _ => 1,
            })),
            AggFn::Sum | AggFn::DoubleDoubleSum => {
                let total = match state {
                    Some(Bson::Array(s)) => s.into_iter().next(),
                    other => other,
                };
                let next = match (total, v) {
                    (t, None) => t,
                    (None, Some(x)) if super::expr::as_f64(&x).is_some() => Some(x),
                    (None, Some(_)) => None,
                    (Some(t), Some(x)) => super::expr::add(&t, &x).or(Some(t)),
                };
                let next = next.or(Some(Bson::Int32(0)));
                if matches!(self, AggFn::DoubleDoubleSum) {
                    next.map(|t| Bson::Array(vec![t]))
                } else {
                    next
                }
            }
            AggFn::First => match state {
                Some(s) => Some(s),
                None => v,
            },
            AggFn::Last => v.or(state),
            AggFn::Min | AggFn::Max => match (state, v) {
                (s, None) => s,
                (None, v) => v,
                (s, v) => {
                    let o = compare(&v, &s);
                    let better = if matches!(self, AggFn::Min) {
                        o == Ordering::Less
                    } else {
                        o == Ordering::Greater
                    };
                    if better {
                        v
                    } else {
                        s
                    }
                }
            },
            AggFn::AddToSetUncapped | AggFn::CollAddToSet(_) => {
                let mut items = match state {
                    Some(Bson::Array(a)) => a,
                    _ => vec![],
                };
                if let Some(x) = v {
                    if !items
                        .iter()
                        .any(|y| secantus_core::order::cmp(y, &x) == Ordering::Equal)
                    {
                        items.push(x);
                    }
                }
                Some(Bson::Array(items))
            }
            AggFn::AddToArray(_) | AggFn::AddToSet(_) => {
                let mut items = match state {
                    Some(Bson::Array(mut s)) => match s.first_mut() {
                        Some(Bson::Array(a)) => std::mem::take(a),
                        _ => vec![],
                    },
                    _ => vec![],
                };
                if let Some(x) = v {
                    let set = matches!(self, AggFn::AddToSet(_));
                    if !set
                        || !items
                            .iter()
                            .any(|y| secantus_core::order::cmp(y, &x) == Ordering::Equal)
                    {
                        items.push(x);
                    }
                }
                let size = items.len() as i64;
                Some(Bson::Array(vec![Bson::Array(items), Bson::Int64(size)]))
            }
        }
    }
}

/// One accumulator: `slot = fn(arg)`.
#[derive(Clone, Debug)]
pub(crate) struct Agg {
    pub slot: Slot,
    pub func: AggFn,
    pub arg: Option<Expr>,
    /// The spill slot and merging expression `HashAggStage` prints for it.
    pub spill: Slot,
    pub merging: Expr,
}

/// An SBE stage tree.
#[derive(Clone, Debug)]
pub(crate) enum Stage {
    /// `ScanStage` over a collection: the record and record id slots, and
    /// the top-level fields it reads into slots.
    Scan {
        node: u32,
        record: Slot,
        record_id: Slot,
        fields: Vec<(String, Slot)>,
        uuid: String,
        /// A clustered collection's scan between two `_id`s (RM-820): the
        /// slots of its min and max RecordIds, and the range they bound.
        range: Option<(Slot, Slot, crate::explain::node::RidRange)>,
        /// Read in record order; a `$natural: -1` hint or sort reads the
        /// collection backward (printed as the scan's first flag).
        forward: bool,
    },
    /// `FilterStage`: the rows its predicate holds of.
    Filter {
        node: u32,
        predicate: Expr,
        input: Box<Stage>,
    },
    /// `LimitSkipStage`: each amount and the slot its constant is in.
    /// Printed `limit` when it only limits, else `limitskip`.
    LimitSkip {
        node: u32,
        limit: Option<(Slot, i64)>,
        skip: Option<(Slot, i64)>,
        input: Box<Stage>,
    },
    /// `ProjectStage`.
    Project {
        node: u32,
        binds: Vec<(Slot, Expr)>,
        input: Box<Stage>,
    },
    /// `SimpleIndexScanStage` (`ixseek`) over one interval of an index, as
    /// a `COUNT_SCAN` builds it: it reads no key into a slot, only each
    /// entry's record id. `low` / `high` are the seek KeyStrings with their
    /// discriminators, in the order the scan (`keys.backward`) meets them.
    IxSeek {
        node: u32,
        record_id: Slot,
        low: Vec<u8>,
        high: Vec<u8>,
        keys: IndexKeys,
        index: String,
        uuid: String,
        /// Under a fetch (RM-695): the key, snapshot id and index ident
        /// slots it also reads each entry into.
        fetch: Option<(Slot, Slot, Slot)>,
        /// Under a covered projection (RM-543): the key fields it reads,
        /// each one's place in the key and its slot.
        columns: Vec<(usize, Slot)>,
    },
    /// `GenericIndexScanStage` (`ixscan_generic`, RM-861): one scan over
    /// index bounds that are not all points, checking each key against
    /// them and seeking past each gap. `intervals` are the seek keys of
    /// each, in the order the scan meets them; `bounds` as it prints them.
    IxScanGeneric {
        node: u32,
        record_id: Slot,
        bounds: String,
        keys: IndexKeys,
        checker: std::sync::Arc<super::bounds_checker::GenericBounds>,
        index: String,
        uuid: String,
        fetch: Option<(Slot, Slot, Slot)>,
        columns: Vec<(usize, Slot)>,
    },
    /// `ScanStage` as a `seek` of the record whose id is in
    /// `seek_record_id`, checked against the index entry (snapshot, ident,
    /// key and key pattern slots), reading top-level `fields`: the inner
    /// side of the `nlj` a `FETCH` over an index scan builds (RM-695).
    Seek {
        node: u32,
        seek_record_id: Slot,
        record: Slot,
        record_id: Slot,
        snapshot: Slot,
        ident: Slot,
        key: Slot,
        key_pattern: Slot,
        fields: Vec<(String, Slot)>,
        uuid: String,
    },
    /// `SimpleIndexScanStage` (`ixseek`) over the intervals a `$lookup`'s
    /// indexed loop join seeks, each one's low and high KeyString in the
    /// slots `low` and `high` of the row it is correlated with (RM-683).
    IxSeekBounds {
        node: u32,
        low: Slot,
        high: Slot,
        record_id: Slot,
        /// As `IxSeek`'s.
        fetch: Option<(Slot, Slot, Slot)>,
        columns: Vec<(usize, Slot)>,
        index: String,
        uuid: String,
        /// The intervals of an index scan of the collection itself
        /// (RM-831), which the seek runs over in turn; `None` under a
        /// `$lookup`, whose join runs it.
        local: Option<std::sync::Arc<LocalSeeks>>,
    },
    /// `UniqueRoaringStage`: each record id once (a multikey index returns a
    /// document once for each of its keys the seeks reach).
    UniqueRoaring {
        node: u32,
        slot: Slot,
        input: Box<Stage>,
    },
    /// `LoopJoinStage` of a `$lookup`'s indexed loop join: the local rows,
    /// and for each the foreign side `inner`, which seeks the foreign
    /// index (`index_join.rs`).
    IndexJoin {
        node: u32,
        projects: Vec<Slot>,
        correlated: Vec<Slot>,
        outer: Box<Stage>,
        inner: Box<Stage>,
        foreign: std::sync::Arc<super::index_join::Foreign>,
    },
    /// `SortStage`: the key slots and each one's direction (`true`:
    /// descending), the slots it outputs, and a top-k limit's slot and
    /// amount. `limit_expr`, when set, is the expression the plan prints
    /// for the limit instead of its slot (a skip and a limit both: a `let`
    /// of their sum).
    Sort {
        node: u32,
        keys: Vec<(Slot, bool)>,
        outputs: Vec<Slot>,
        limit: Option<(Slot, i64)>,
        limit_expr: Option<Expr>,
        input: Box<Stage>,
    },
    /// `HashAggStage`.
    Group {
        node: u32,
        keys: Vec<Slot>,
        aggs: Vec<Agg>,
        input: Box<Stage>,
    },
    /// `CoScanStage`: one empty row per pull, never at EOF.
    Coscan { node: u32 },
    /// `LimitSkipStage` with a literal limit (`limit 1ll`).
    LimitLit {
        node: u32,
        limit: i64,
        input: Box<Stage>,
    },
    /// `UnwindStage`: each element of the array in `input_slot` into
    /// `out`, its position into `index`; a value that is no array, or an
    /// empty one, passes once when `preserve`.
    Unwind {
        node: u32,
        input_slot: Slot,
        out: Slot,
        index: Slot,
        preserve: bool,
        input: Box<Stage>,
    },
    /// `BranchStage`: `then_` where the predicate holds of the correlated
    /// row, else `else_`; each branch's output slots become `outputs`.
    Branch {
        node: u32,
        predicate: Expr,
        then_slots: Vec<Slot>,
        else_slots: Vec<Slot>,
        outputs: Vec<Slot>,
        then_: Box<Stage>,
        else_: Box<Stage>,
    },
    /// `UnionStage`: each input's rows in turn, an input's slots read into
    /// `outputs`.
    Union {
        node: u32,
        inputs: Vec<(Vec<Slot>, Stage)>,
        outputs: Vec<Slot>,
    },
    /// `LoopJoinStage` (`nlj inner`): the inner side runs once per outer
    /// row, reading `correlated` from it.
    Nlj {
        node: u32,
        projects: Vec<Slot>,
        correlated: Vec<Slot>,
        outer: Box<Stage>,
        inner: Box<Stage>,
    },
    /// `SortedMergeStage` (`smerge`): its inputs' rows, each input sorted
    /// on its `keys`, merged in `desc` order; each input's `vals` are read
    /// into `outputs` (RM-543). Under it a `SORT_MERGE`'s scans, one per
    /// point of an `$in`.
    SMerge {
        node: u32,
        desc: Vec<bool>,
        outputs: Vec<Slot>,
        inputs: Vec<MergeInput>,
    },
    /// `HashLookupStage`: `inner` yields each foreign record (`inner_value`)
    /// with its set of join keys (`inner_key`); each `outer` row, with its
    /// own keys in `outer_key`, gets the array of the records it matches in
    /// `out` (`addToArray`).
    HashLookup {
        node: u32,
        outer_key: Slot,
        inner_key: Slot,
        inner_value: Slot,
        out: Slot,
        outer: Box<Stage>,
        inner: Box<Stage>,
        /// The foreign collection's documents in record order.
        foreign: Vec<Document>,
        /// The slot of the collator the keys are compared under.
        collator: Option<Slot>,
    },
}

/// An input of a [`Stage::SMerge`]: the slots its rows are sorted on, the
/// slots it hands over, and the stage that makes them.
#[derive(Clone, Debug)]
pub(crate) struct MergeInput {
    pub keys: Vec<Slot>,
    pub vals: Vec<Slot>,
    pub input: Stage,
}

/// What running a stage counted (`CommonStats` and the stage's own).
#[derive(Clone, Debug, Default)]
pub(crate) struct Counted {
    pub returned: i64,
    pub reads: i64,
    /// A filter's `numTested`.
    pub tested: i64,
    /// An index scan's `keysExamined` and `seeks`.
    pub keys: i64,
    pub seeks: i64,
    /// The stage was asked for a row after its last one.
    pub eof: bool,
    pub input: Option<Box<Counted>>,
    /// The counts of a stage with several inputs, or of one run again for
    /// each row of the stage it is correlated with (`corr.rs`), in order.
    pub kids: Vec<Counted>,
    /// How often the stage was opened and closed, where it is not once.
    pub opens: Option<i64>,
    pub closes: Option<i64>,
    /// A `nlj`'s inner side opens and closes; a `branch`'s opens of each
    /// side.
    pub inner_opens: i64,
    pub inner_closes: i64,
    pub then_opens: i64,
    pub else_opens: i64,
    /// A `branch`'s side that is open now, which stays open while it is
    /// re-opened on the same side.
    pub side: Option<usize>,
    /// The error a `project` raised on a row, `(code, message)`: the run
    /// stopped there, as mongod's does (RM-898).
    pub failed: Option<(i32, String)>,
    /// A `unique_roaring`'s `dupsTested` and `dupsDropped`.
    pub dups_tested: i64,
    pub dups_dropped: i64,
    /// An `ixscan_generic`'s `keyCheckSkipped` (RM-861).
    pub key_check_skipped: i64,
    /// The `getNext` calls the stages of a `$lookup`'s indexed or nested
    /// loop join's inner side made on the stages that hold the yield
    /// policy, over every local row it ran for (RM-355); `None` for a join
    /// whose calls are not counted.
    pub join_pings: Option<i64>,
}

pub(super) type Row = HashMap<Slot, Value>;

/// A group key: the key slots' values under BSON comparison.
#[derive(Clone, Debug)]
pub(super) struct Key(pub Vec<Value>);

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Key {}
impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        for (a, b) in self.0.iter().zip(&other.0) {
            match compare(a, b) {
                Ordering::Equal => continue,
                o => return o,
            }
        }
        self.0.len().cmp(&other.0.len())
    }
}

/// [`eval`], with the error a `fail` in it raised.
pub(super) fn eval_failing(e: &Expr, row: &Row) -> Result<Value, (i32, String)> {
    let slots = |s: Slot| row.get(&s).cloned().flatten();
    let mut env = Env {
        slots: &slots,
        locals: Vec::new(),
        failed: None,
    };
    let v = e.eval(&mut env);
    env.failed.map_or(Ok(v), Err)
}

pub(super) fn eval(e: &Expr, row: &Row) -> Value {
    let slots = |s: Slot| row.get(&s).cloned().flatten();
    let mut env = Env {
        slots: &slots,
        locals: Vec::new(),
        failed: None,
    };
    e.eval(&mut env)
}

/// Whether a document's `_id` is within a clustered scan's range.
pub(super) fn in_range(d: &Document, r: &crate::explain::node::RidRange) -> bool {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let id = d.get("_id").cloned().unwrap_or(Bson::Null);
    let lo = crate::explain::bounds::cmp(&id, &r.min);
    let hi = crate::explain::bounds::cmp(&id, &r.max);
    (lo == Greater || (lo == Equal && r.min_incl)) && (hi == Less || (hi == Equal && r.max_incl))
}

thread_local! {
    /// The place of the row the plan's sort may not hold.
    static REFUSED_SORT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Whether the plan's sort is refused at a row.
pub(super) fn refuses_sort() -> bool {
    REFUSED_SORT.with(|r| r.get().is_some())
}

/// Runs `f` with the plan's sort refused at the row at `at`.
pub(crate) fn refusing_sort<T>(at: Option<usize>, f: impl FnOnce() -> T) -> T {
    let outer = REFUSED_SORT.with(|r| r.replace(at));
    let out = f();
    REFUSED_SORT.with(|r| r.set(outer));
    out
}

impl Stage {
    /// Read every collection scan under this stage backward: the plan of a
    /// `$natural: -1` find, whose stages are a single chain.
    pub fn read_backward(&mut self) {
        match self {
            Stage::Scan { forward, .. } => *forward = false,
            Stage::Filter { input, .. }
            | Stage::LimitSkip { input, .. }
            | Stage::Project { input, .. }
            | Stage::Sort { input, .. }
            | Stage::Group { input, .. } => input.read_backward(),
            _ => {}
        }
    }

    pub fn node(&self) -> u32 {
        match self {
            Stage::Scan { node, .. }
            | Stage::Filter { node, .. }
            | Stage::LimitSkip { node, .. }
            | Stage::Project { node, .. }
            | Stage::IxSeek { node, .. }
            | Stage::IxScanGeneric { node, .. }
            | Stage::Sort { node, .. }
            | Stage::Coscan { node }
            | Stage::LimitLit { node, .. }
            | Stage::Unwind { node, .. }
            | Stage::Branch { node, .. }
            | Stage::Union { node, .. }
            | Stage::Nlj { node, .. }
            | Stage::Seek { node, .. }
            | Stage::IxSeekBounds { node, .. }
            | Stage::UniqueRoaring { node, .. }
            | Stage::IndexJoin { node, .. }
            | Stage::HashLookup { node, .. }
            | Stage::SMerge { node, .. }
            | Stage::Group { node, .. } => *node,
        }
    }

    /// Run the stage over `docs` (the collection in record order), as a
    /// consumer that stops after `demand` rows pulls it: the rows it returns
    /// and what each stage under it counted. A stage stopped by its demand
    /// was never asked past its last row, so it is not at EOF.
    pub fn run(&self, docs: &[Document], demand: Option<usize>) -> (Vec<Row>, Counted) {
        match self {
            Stage::Scan {
                record,
                record_id,
                fields,
                range,
                forward,
                ..
            } => {
                // A ranged scan reads only the documents between its ends.
                let mut held: Vec<&Document> = docs
                    .iter()
                    .filter(|d| range.as_ref().is_none_or(|(_, _, r)| in_range(d, r)))
                    .collect();
                if !forward {
                    held.reverse();
                }
                let docs = &held[..];
                let take = demand.map_or(docs.len(), |d| d.min(docs.len()));
                let eof = demand.is_none_or(|d| docs.len() < d);
                let rows: Vec<Row> = docs[..take]
                    .iter()
                    .enumerate()
                    // With no memory left the command is refused, whatever
                    // this comes to.
                    .take_while(|_| !secantus_core::process_memory::exhausted_often())
                    .map(|(i, d)| {
                        let mut row = Row::new();
                        row.insert(*record, Some(Bson::Document((*d).clone())));
                        row.insert(*record_id, Some(Bson::Int64(i as i64 + 1)));
                        for (name, slot) in fields {
                            row.insert(*slot, d.get(name).cloned());
                        }
                        row
                    })
                    .collect();
                let n = rows.len() as i64;
                (
                    rows,
                    Counted {
                        returned: n,
                        reads: n,
                        eof,
                        input: None,
                        ..Counted::default()
                    },
                )
            }
            Stage::IxSeek {
                record_id,
                low,
                high,
                keys,
                columns,
                ..
            } => {
                // The seek lands on the first entry past `low` and reads on
                // until one is past `high` or the index ends: one read more
                // than it returns.
                let entries = keys.entries(docs);
                let found: Vec<i64> = entries
                    .iter()
                    .filter(|(k, _)| keys.between(k, low, high))
                    .map(|(_, id)| *id)
                    .collect();
                let take = demand.map_or(found.len(), |d| d.min(found.len()));
                let eof = demand.is_none_or(|d| found.len() < d);
                let rows: Vec<Row> = found[..take]
                    .iter()
                    .map(|id| {
                        let mut row = Row::new();
                        row.insert(*record_id, Some(Bson::Int64(*id)));
                        keys.read(columns, *id, docs, &mut row);
                        row
                    })
                    .collect();
                let n = rows.len() as i64;
                (
                    rows,
                    Counted {
                        returned: n,
                        reads: n + i64::from(eof),
                        keys: n,
                        seeks: 1,
                        eof,
                        ..Counted::default()
                    },
                )
            }
            Stage::IxScanGeneric {
                record_id,
                keys,
                checker,
                columns,
                ..
            } => generic_scan(*record_id, keys, checker, columns, docs, demand),
            Stage::Filter {
                predicate, input, ..
            } => {
                // The filter pulls a row at a time: run what is under it
                // in full, then count only as far as it read.
                let (rows, mut below) = input.run(docs, None);
                let mut out = Vec::new();
                let mut tested = 0;
                for row in rows {
                    if demand.is_some_and(|d| out.len() >= d) {
                        break;
                    }
                    tested += 1;
                    if eval(predicate, &row) == Some(Bson::Boolean(true)) {
                        out.push(row);
                    }
                }
                let exhausted = tested == below.returned;
                let eof = exhausted && demand.is_none_or(|d| out.len() < d);
                if eof {
                    // It read all there was under it: an index seek's read
                    // past its last entry stands (measured 8.2.11, a
                    // filter over a covered `ixseek`: 5 keys, 6 reads).
                    below.eof = true;
                } else {
                    // Stopped by its consumer, be it at the last row under
                    // it: what is under it counts only the rows it was
                    // asked for, down to its own inputs (an index seek
                    // under a fetch, RM-543).
                    below = input.run(docs, Some(tested as usize)).1;
                }
                let n = out.len() as i64;
                (
                    out,
                    Counted {
                        returned: n,
                        tested,
                        eof,
                        input: Some(Box::new(below)),
                        ..Counted::default()
                    },
                )
            }
            Stage::LimitSkip {
                limit, skip, input, ..
            } => {
                let skip = skip.map_or(0, |(_, n)| n.max(0) as usize);
                let limit = limit.map(|(_, n)| n.max(0) as usize);
                let mine = match (limit, demand) {
                    (Some(l), Some(d)) => Some(l.min(d)),
                    (l, d) => l.or(d),
                };
                let (rows, below) = input.run(docs, mine.map(|m| m.saturating_add(skip)));
                let out: Vec<Row> = rows
                    .into_iter()
                    .skip(skip)
                    .take(mine.unwrap_or(usize::MAX))
                    .collect();
                // At its limit it answers EOF without asking what is under it.
                let eof = below.eof || limit.is_some_and(|l| out.len() >= l);
                let n = out.len() as i64;
                (
                    out,
                    Counted {
                        returned: n,
                        eof: eof && demand.is_none_or(|d| (n as usize) < d),
                        input: Some(Box::new(below)),
                        ..Counted::default()
                    },
                )
            }
            Stage::Project { binds, input, .. } => {
                let (mut rows, below) = input.run(docs, demand);
                let mut failed = None;
                'rows: for (at, row) in rows.iter_mut().enumerate() {
                    for (slot, e) in binds {
                        match eval_failing(e, row) {
                            Ok(v) => {
                                row.insert(*slot, v);
                            }
                            Err(error) => {
                                failed = Some((at, error));
                                break 'rows;
                            }
                        }
                    }
                }
                // A row the projection failed on ends the run: what is under
                // it read as far as that row, and the error goes up.
                if let Some((at, error)) = failed {
                    let below = input.run(docs, Some(at + 1)).1;
                    rows.truncate(at);
                    return (
                        rows,
                        Counted {
                            returned: at as i64,
                            eof: false,
                            input: Some(Box::new(below)),
                            failed: Some(error),
                            ..Counted::default()
                        },
                    );
                }
                let n = rows.len() as i64;
                // What failed under it fails it too: a stage over a
                // projection that failed reads no row.
                let failed = below.failed.clone();
                (
                    rows,
                    Counted {
                        returned: n,
                        eof: below.eof,
                        input: Some(Box::new(below)),
                        failed,
                        ..Counted::default()
                    },
                )
            }
            Stage::Sort {
                keys, limit, input, ..
            } => {
                // A blocking stage: it reads everything under it, then
                // returns its rows in key order (ties in input order).
                if let Some(at) = REFUSED_SORT.with(std::cell::Cell::get) {
                    // It read no further than the row it could not hold.
                    let (_, below) = input.run(docs, Some(at + 1));
                    let counted = Counted {
                        eof: false,
                        input: Some(Box::new(below)),
                        failed: secantus_core::sorter::refused(
                            secantus_core::memlimit::budgets().sort,
                            limit.is_some(),
                        )
                        .as_mongo()
                        .map(|(code, message)| (code, message.to_string())),
                        ..Counted::default()
                    };
                    return (Vec::new(), counted);
                }
                let (mut rows, below) = input.run(docs, None);
                // A sort whose input failed was never drained: it is not at
                // EOF (measured 8.2.11, a parallel-arrays refusal, RM-10075).
                let drained = below.failed.is_none();
                rows.sort_by(|a, b| {
                    for (slot, desc) in keys {
                        let x = a.get(slot).cloned().flatten();
                        let y = b.get(slot).cloned().flatten();
                        let o = compare(&x, &y);
                        let o = if *desc { o.reverse() } else { o };
                        if o != Ordering::Equal {
                            return o;
                        }
                    }
                    Ordering::Equal
                });
                let cap = limit.map_or(usize::MAX, |(_, n)| n.max(0) as usize);
                rows.truncate(cap.min(demand.unwrap_or(usize::MAX)));
                let n = rows.len() as i64;
                (
                    rows,
                    Counted {
                        returned: n,
                        eof: drained,
                        input: Some(Box::new(below)),
                        ..Counted::default()
                    },
                )
            }
            Stage::Group {
                keys, aggs, input, ..
            } => {
                let (rows, below) = input.run(docs, None);
                // `HashAggStage` keeps its groups in a hash table: one per
                // distinct key, none over no rows.
                let mut table: BTreeMap<Key, (usize, Vec<Value>)> = BTreeMap::new();
                for row in &rows {
                    let key = Key(keys.iter().map(|k| row.get(k).cloned().flatten()).collect());
                    let next = table.len();
                    let entry = table
                        .entry(key)
                        .or_insert_with(|| (next, vec![None; aggs.len()]));
                    for (state, agg) in entry.1.iter_mut().zip(aggs) {
                        let v = agg.arg.as_ref().and_then(|a| eval(a, row));
                        *state = agg.func.step(state.take(), v);
                    }
                }
                let mut groups: Vec<(Key, (usize, Vec<Value>))> = table.into_iter().collect();
                groups.sort_by_key(|(_, (seen, _))| *seen);
                let out: Vec<Row> = groups
                    .into_iter()
                    .map(|(key, (_, states))| {
                        let mut row = Row::new();
                        for (slot, v) in keys.iter().zip(key.0) {
                            row.insert(*slot, v);
                        }
                        for (agg, v) in aggs.iter().zip(states) {
                            row.insert(agg.slot, v);
                        }
                        row
                    })
                    .collect();
                let n = out.len() as i64;
                (
                    out,
                    Counted {
                        returned: n,
                        eof: true,
                        input: Some(Box::new(below)),
                        ..Counted::default()
                    },
                )
            }
            Stage::SMerge {
                desc,
                outputs,
                inputs,
                ..
            } => {
                // Each input in full, then the merge: the least key first,
                // an input before the ones after it on a tie.
                let ran: Vec<(Vec<Row>, Counted)> =
                    inputs.iter().map(|i| i.input.run(docs, None)).collect();
                let mut at = vec![0_usize; inputs.len()];
                let mut out: Vec<Row> = Vec::new();
                let mut from: Vec<usize> = Vec::new();
                loop {
                    let mut best: Option<usize> = None;
                    for (i, (rows, _)) in ran.iter().enumerate() {
                        let Some(row) = rows.get(at[i]) else {
                            continue;
                        };
                        best = match best {
                            None => Some(i),
                            Some(b) => {
                                let other = &ran[b].0[at[b]];
                                let mut order = Ordering::Equal;
                                for (k, d) in desc.iter().enumerate() {
                                    let x = row.get(&inputs[i].keys[k]).cloned().flatten();
                                    let y = other.get(&inputs[b].keys[k]).cloned().flatten();
                                    let o = compare(&x, &y);
                                    order = if *d { o.reverse() } else { o };
                                    if order != Ordering::Equal {
                                        break;
                                    }
                                }
                                if order == Ordering::Less {
                                    Some(i)
                                } else {
                                    Some(b)
                                }
                            }
                        };
                    }
                    let Some(i) = best else { break };
                    let row = &ran[i].0[at[i]];
                    at[i] += 1;
                    let mut made = Row::new();
                    for (slot, val) in outputs.iter().zip(&inputs[i].vals) {
                        made.insert(*slot, row.get(val).cloned().flatten());
                    }
                    out.push(made);
                    from.push(i);
                }
                let total = out.len();
                let drained = demand.is_none_or(|d| d > total);
                let m = demand.map_or(total, |d| d.min(total));
                out.truncate(m);
                // Opening pulls each input once; each row returned but
                // the last pulls its input again (all of them to the end
                // when the consumer asks past the last row).
                let kids: Vec<Counted> = inputs
                    .iter()
                    .enumerate()
                    .map(|(i, input)| {
                        let popped = from[..m].iter().filter(|f| **f == i).count();
                        let last = usize::from(m > 0 && from[m - 1] == i);
                        let pulled = if drained {
                            popped + 1
                        } else {
                            (1 + popped).saturating_sub(last)
                        };
                        input.input.run(docs, Some(pulled)).1
                    })
                    .collect();
                (
                    out,
                    Counted {
                        returned: m as i64,
                        eof: drained,
                        kids,
                        ..Counted::default()
                    },
                )
            }
            Stage::HashLookup { .. } => corr::hash_lookup(self, docs, demand),
            Stage::Nlj { inner, .. } if local_seeks(inner).is_some() => {
                interval_seeks(self, docs, demand)
            }
            Stage::Nlj { outer, inner, .. } if fetch_of(inner).is_some() => {
                fetch_join(outer, inner, docs, demand)
            }
            Stage::IndexJoin { .. } => super::index_join::run(self, docs, demand),
            Stage::UniqueRoaring { slot, input, .. } => unique(*slot, input, docs, demand),
            Stage::Seek { .. } | Stage::IxSeekBounds { .. } => {
                unreachable!("a seek runs under its join")
            }
            Stage::Coscan { .. }
            | Stage::LimitLit { .. }
            | Stage::Unwind { .. }
            | Stage::Branch { .. }
            | Stage::Union { .. }
            | Stage::Nlj { .. } => {
                // Only run inside a `hash_lookup`, once per outer row.
                let mut counted = Counted::default();
                let rows = corr::exec(self, &Row::new(), &[], &mut counted);
                (rows, counted)
            }
        }
    }
}

/// A collection's own index as an `ixseek` reads it: its (top-level) key
/// fields, each `true` when descending, whether it is read backward, and
/// whether it is multikey.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexKeys {
    pub fields: Vec<(String, bool)>,
    pub backward: bool,
    pub multikey: bool,
}

impl IndexKeys {
    /// The index's entries (a key's KeyString and its record id) in the
    /// order the scan meets them: by key and then record id, all of it
    /// reversed for a backward scan. A document has an entry for each
    /// distinct key its arrays give it, null for a missing field.
    fn entries(&self, docs: &[Document]) -> Vec<(Vec<u8>, i64)> {
        self.entries_with_values(docs)
            .into_iter()
            .map(|(k, id, _)| (k, id))
            .collect()
    }

    /// [`Self::entries`] with each key's values, as the bounds checker
    /// reads them back from the KeyString.
    fn entries_with_values(&self, docs: &[Document]) -> Vec<(Vec<u8>, i64, Vec<Bson>)> {
        let mut out: Vec<(Vec<u8>, i64, Vec<Bson>)> = Vec::new();
        for (i, d) in docs.iter().enumerate() {
            let mut keys: Vec<Vec<Bson>> = vec![vec![]];
            for (field, _) in &self.fields {
                let mut values = crate::explain::exec::values_at(d, field).0;
                if values.is_empty() {
                    values.push(Bson::Null);
                }
                keys = keys
                    .iter()
                    .flat_map(|k| {
                        values.iter().map(move |v| {
                            let mut next = k.clone();
                            next.push(v.clone());
                            next
                        })
                    })
                    .collect();
            }
            let mut encoded: Vec<(Vec<u8>, Vec<Bson>)> = keys
                .into_iter()
                .filter_map(|key| {
                    let parts: Vec<(&Bson, bool)> = key
                        .iter()
                        .zip(&self.fields)
                        .map(|(v, (_, descending))| (v, *descending))
                        .collect();
                    let bytes = crate::index_bytes::key(&parts, Edge::Exact, None).ok()?;
                    Some((bytes, key))
                })
                .collect();
            encoded.sort_by(|a, b| a.0.cmp(&b.0));
            encoded.dedup_by(|a, b| a.0 == b.0);
            out.extend(encoded.into_iter().map(|(k, v)| (k, i as i64 + 1, v)));
        }
        out.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        if self.backward {
            out.reverse();
        }
        out
    }

    /// Puts the key fields `columns` of the entry of document `id` into
    /// their slots, null for a missing field. Only a covered projection
    /// reads any, over an index on top-level fields that is not multikey,
    /// so each is the document's own value.
    fn read(&self, columns: &[(usize, Slot)], id: i64, docs: &[Document], row: &mut Row) {
        for (at, slot) in columns {
            let value = docs[id as usize - 1].get(&self.fields[*at].0);
            row.insert(*slot, Some(value.cloned().unwrap_or(Bson::Null)));
        }
    }

    /// Whether a scan from the seek key `low` to `high` returns an entry:
    /// a backward scan starts at the greater of the two.
    fn between(&self, key: &[u8], low: &[u8], high: &[u8]) -> bool {
        if self.backward {
            key < low && key > high
        } else {
            key > low && key < high
        }
    }
}

/// `UniqueRoaringStage` over an index scan of the collection itself
/// (RM-827): it asks for rows until it has as many record ids not yet
/// seen as its consumer asked for.
fn unique(
    slot: Slot,
    input: &Stage,
    docs: &[Document],
    demand: Option<usize>,
) -> (Vec<Row>, Counted) {
    let (rows, mut below) = input.run(docs, None);
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    let mut tested = 0_usize;
    for row in rows {
        if demand.is_some_and(|d| out.len() >= d) {
            break;
        }
        tested += 1;
        // An `ixseek` puts each entry's record id in the slot.
        let Some(Some(Bson::Int64(id))) = row.get(&slot) else {
            unreachable!("an index scan's record id")
        };
        if seen.insert(*id) {
            out.push(row);
        }
    }
    let stopped = demand.is_some_and(|d| out.len() >= d);
    if stopped {
        // It was never asked past its last row, nor what is under it.
        below = input.run(docs, Some(tested)).1;
    }
    let n = out.len() as i64;
    (
        out,
        Counted {
            returned: n,
            dups_tested: tested as i64,
            dups_dropped: tested as i64 - n,
            eof: !stopped,
            input: Some(Box::new(below)),
            ..Counted::default()
        },
    )
}

/// An `ixscan_generic` over `bounds`, as `GenericIndexScanStage` runs it
/// (RM-861, RM-543): it starts at the checker's start seek point, then reads
/// key after key. A key no later than the end key the last valid one left
/// passes unchecked (`keyCheckSkipped`); any other is checked by the
/// `IndexBoundsChecker` (`bounds_checker.rs`), which says the key is valid
/// (and what end key follows), that the scan must seek on to a seek point,
/// or that it is done. A seek is `numReads` and `seeks` too, and the end
/// of the index is one read more.
fn generic_scan(
    record_id: Slot,
    keys: &IndexKeys,
    bounds: &GenericBounds,
    columns: &[(usize, Slot)],
    docs: &[Document],
    demand: Option<usize>,
) -> (Vec<Row>, Counted) {
    use super::bounds_checker::{end_key, seek_key, Checker, KeyState, SeekPoint};
    let entries = keys.entries_with_values(docs);
    let forward = !keys.backward;
    let past = |k: &[u8], seek: &[u8]| if forward { k > seek } else { k < seek };
    let mut checker = Checker::new(bounds);
    let mut rows = Vec::new();
    let (mut examined, mut reads, mut seeks, mut skipped) = (0_i64, 0_i64, 0_i64, 0_i64);
    let mut eof = true;
    let mut end: Option<Vec<u8>> = None;
    let mut seek_point: Option<SeekPoint> = checker.start_seek_point();
    // `Some(i)`: the next entry to read is `i`; `None`: a seek is due.
    let mut next: Option<usize> = None;
    let mut finished = seek_point.is_none();
    while !finished {
        if demand.is_some_and(|d| rows.len() >= d) {
            eof = false;
            break;
        }
        let at = match next {
            None => {
                seeks += 1;
                reads += 1;
                let Some(key) = seek_point.as_ref().and_then(|p| seek_key(p, bounds)) else {
                    break;
                };
                entries.iter().position(|(k, ..)| past(k, &key))
            }
            Some(i) => {
                reads += 1;
                Some(i)
            }
        };
        let Some(i) = at.filter(|i| *i < entries.len()) else {
            break;
        };
        let (k, id, values) = &entries[i];
        examined += 1;
        next = Some(i + 1);
        if let Some(e) = &end {
            if (forward && k.as_slice() <= e.as_slice())
                || (!forward && k.as_slice() >= e.as_slice())
            {
                skipped += 1;
                rows.push(entry_row(record_id, keys, columns, *id, docs));
                continue;
            }
        }
        let state = checker.check_key(values);
        end = None;
        match state {
            KeyState::Valid => {
                if let Some((vals, inclusive)) = checker.end_position() {
                    end = end_key(&vals, inclusive, bounds);
                }
                rows.push(entry_row(record_id, keys, columns, *id, docs));
            }
            KeyState::Done => finished = true,
            KeyState::MustAdvance(point) => {
                seek_point = Some(point);
                next = None;
            }
        }
    }
    let n = rows.len() as i64;
    (
        rows,
        Counted {
            returned: n,
            reads,
            keys: examined,
            seeks,
            key_check_skipped: skipped,
            eof,
            ..Counted::default()
        },
    )
}

fn entry_row(
    record_id: Slot,
    keys: &IndexKeys,
    columns: &[(usize, Slot)],
    id: i64,
    docs: &[Document],
) -> Row {
    let mut row = Row::new();
    row.insert(record_id, Some(Bson::Int64(id)));
    keys.read(columns, id, docs, &mut row);
    row
}

/// The seeks of an index scan of several intervals of the collection
/// (RM-831).
#[derive(Debug, PartialEq)]
pub struct LocalSeeks {
    /// The index's keys and the direction it is read in.
    pub keys: IndexKeys,
    /// Each interval's low and high seek key, in the index's order.
    pub intervals: Vec<(Vec<u8>, Vec<u8>)>,
}

fn local_seeks(inner: &Stage) -> Option<(&Stage, &LocalSeeks)> {
    match inner {
        Stage::IxSeekBounds { local: Some(l), .. } => Some((inner, l)),
        _ => None,
    }
}

/// An `nlj` of the intervals an `unwind` of the environment's array yields
/// (a `project` of each one's ends over the `unwind` of a `limit 1`
/// `coscan`) and the `ixseek` between each pair (RM-831). The seek lands
/// on the first entry after the low key and reads on until one is past
/// the high key: one read more than it returns, for each interval.
fn interval_seeks(nlj: &Stage, docs: &[Document], demand: Option<usize>) -> (Vec<Row>, Counted) {
    let Stage::Nlj { inner, .. } = nlj else {
        unreachable!("checked by the caller")
    };
    let Some((
        Stage::IxSeekBounds {
            low: low_slot,
            high: high_slot,
            record_id,
            columns,
            ..
        },
        local,
    )) = local_seeks(inner)
    else {
        unreachable!("checked by the caller")
    };
    let entries = local.keys.entries(docs);
    let mut out = Vec::new();
    let (mut opened, mut reads) = (0_i64, 0_i64);
    let mut stopped = false;
    // A reopened seek keeps the EOF an earlier interval reached.
    let mut any_ended = false;
    for (low, high) in &local.intervals {
        if demand.is_some_and(|d| out.len() >= d) {
            stopped = true;
            break;
        }
        opened += 1;
        let mut ended = true;
        for (_, id) in entries
            .iter()
            .filter(|(k, _)| local.keys.between(k, low, high))
        {
            if demand.is_some_and(|d| out.len() >= d) {
                ended = false;
                break;
            }
            let mut row = Row::new();
            row.insert(
                *low_slot,
                Some(Bson::Binary(bson::Binary {
                    subtype: bson::spec::BinarySubtype::Generic,
                    bytes: low.clone(),
                })),
            );
            row.insert(
                *high_slot,
                Some(Bson::Binary(bson::Binary {
                    subtype: bson::spec::BinarySubtype::Generic,
                    bytes: high.clone(),
                })),
            );
            row.insert(*record_id, Some(Bson::Int64(*id)));
            local.keys.read(columns, *id, docs, &mut row);
            out.push(row);
            reads += 1;
            // A consumer that has its rows asks the seek no further: it
            // never reads past the last one (RM-543, a limit).
            if demand.is_some_and(|d| out.len() >= d) {
                ended = false;
                break;
            }
        }
        if ended {
            reads += 1;
            any_ended = true;
        } else {
            stopped = true;
            break;
        }
    }
    let n = out.len() as i64;
    let bounds_eof = !stopped;
    let coscan = Counted {
        returned: 1,
        eof: false,
        ..Counted::default()
    };
    // The `limit 1` is asked again only when the `unwind` runs out of
    // intervals: a consumer that stopped part-way leaves it short of EOF.
    let limit = Counted {
        returned: 1,
        eof: bounds_eof,
        input: Some(Box::new(coscan)),
        ..Counted::default()
    };
    let unwind = Counted {
        returned: opened,
        eof: bounds_eof,
        input: Some(Box::new(limit)),
        ..Counted::default()
    };
    let project = Counted {
        returned: opened,
        eof: bounds_eof,
        input: Some(Box::new(unwind)),
        ..Counted::default()
    };
    let seek = Counted {
        returned: n,
        reads,
        keys: n,
        seeks: opened,
        opens: Some(opened),
        closes: Some(opened.min(1)),
        eof: bounds_eof || any_ended,
        ..Counted::default()
    };
    (
        out,
        Counted {
            returned: n,
            eof: bounds_eof,
            kids: vec![project, seek],
            inner_opens: opened,
            inner_closes: opened.min(1),
            ..Counted::default()
        },
    )
}

/// The `seek` under the `limit 1` an `nlj`'s inner side is when it
/// fetches the documents of an index seek (RM-695).
fn fetch_of(inner: &Stage) -> Option<&Stage> {
    let Stage::LimitLit { input, .. } = inner else {
        return None;
    };
    matches!(**input, Stage::Seek { .. }).then_some(&**input)
}

/// An `nlj` of an index seek and a `limit 1` `seek` of each entry's
/// document: each outer entry opens the inner side once, whose limit
/// returns the one document the seek reads and stops it before it is
/// asked past it; both are closed once, if opened at all.
fn fetch_join(
    outer: &Stage,
    inner: &Stage,
    docs: &[Document],
    demand: Option<usize>,
) -> (Vec<Row>, Counted) {
    // Each key fetches its one document, so the index scan is pulled only
    // as far as the consumer asks (RM-543: a limit over the fetch).
    let (keys, below) = outer.run(docs, demand);
    let Some(Stage::Seek {
        seek_record_id,
        record,
        record_id,
        fields,
        ..
    }) = fetch_of(inner)
    else {
        unreachable!("checked by the caller")
    };
    let mut out = Vec::new();
    for mut row in keys {
        if demand.is_some_and(|d| out.len() >= d) {
            break;
        }
        let Some(Some(Bson::Int64(id))) = row.get(seek_record_id).cloned() else {
            continue;
        };
        let Some(d) = usize::try_from(id - 1).ok().and_then(|i| docs.get(i)) else {
            continue;
        };
        row.insert(*record, Some(Bson::Document(d.clone())));
        row.insert(*record_id, Some(Bson::Int64(id)));
        for (name, slot) in fields {
            row.insert(*slot, d.get(name).cloned());
        }
        out.push(row);
    }
    let n = out.len() as i64;
    let closes = n.min(1);
    let seek = Counted {
        returned: n,
        reads: n,
        opens: Some(n),
        closes: Some(closes),
        ..Counted::default()
    };
    // The `limit 1` reaches EOF when the `nlj` asks it past its document,
    // and keeps it when reopened; a consumer that stopped at the last
    // document never asked the last opening past it (RM-543).
    let stopped = demand.is_some_and(|d| out.len() >= d);
    let limit = Counted {
        returned: n,
        opens: Some(n),
        closes: Some(closes),
        eof: if stopped { n > 1 } else { n > 0 },
        input: Some(Box::new(seek)),
        ..Counted::default()
    };
    let eof = below.eof && demand.is_none_or(|d| out.len() < d);
    (
        out,
        Counted {
            returned: n,
            eof,
            kids: vec![below, limit],
            inner_opens: n,
            inner_closes: closes,
            ..Counted::default()
        },
    )
}

impl Counted {
    /// What a stage that was never opened counted: nothing, down to its
    /// inputs.
    pub fn blank(stage: &Stage) -> Counted {
        Counted {
            opens: Some(0),
            closes: Some(0),
            kids: stage.inputs().into_iter().map(Counted::blank).collect(),
            ..Counted::default()
        }
    }

    /// What the stages under this one counted, in the order its stage
    /// lists its inputs.
    pub fn children(&self) -> Vec<&Counted> {
        if self.kids.is_empty() {
            self.input.as_deref().into_iter().collect()
        } else {
            self.kids.iter().collect()
        }
    }
}

impl Stage {
    /// The name `executionStages` gives the stage.
    pub fn name(&self) -> &'static str {
        match self {
            Stage::Scan { .. } => "scan",
            Stage::IxSeek { .. } => "ixseek",
            Stage::IxScanGeneric { .. } => "ixscan_generic",
            Stage::Filter { .. } => "filter",
            Stage::LimitSkip { skip: None, .. } => "limit",
            Stage::LimitSkip { .. } => "limitskip",
            Stage::Project { .. } => "project",
            Stage::Sort { .. } => "sort",
            Stage::Group { .. } => "group",
            Stage::Coscan { .. } => "coscan",
            Stage::LimitLit { .. } => "limit",
            Stage::Unwind { .. } => "unwind",
            Stage::Branch { .. } => "branch",
            Stage::Union { .. } => "union",
            Stage::Nlj { .. } => "nlj",
            Stage::Seek { .. } => "seek",
            Stage::IxSeekBounds { .. } => "ixseek",
            Stage::UniqueRoaring { .. } => "unique_roaring",
            Stage::IndexJoin { .. } => "nlj",
            Stage::HashLookup { .. } => "hash_lookup",
            Stage::SMerge { .. } => "smerge",
        }
    }

    /// The top-level fields of the documents that decide how many rows each
    /// stage returns: what is only carried along, or gathered by an
    /// accumulator, does not. `None`: the whole documents, or a stage this is
    /// not worked out for.
    pub fn counts_by(&self) -> Option<BTreeSet<String>> {
        let mut live: BTreeSet<Slot> = BTreeSet::new();
        let mut at = self;
        loop {
            let read = |live: &mut BTreeSet<Slot>, e: &Expr| {
                super::gen_expression::walk(e, &mut |e| {
                    if let Expr::Slot(s) = e {
                        live.insert(*s);
                    }
                });
            };
            match at {
                Stage::Scan { record, fields, .. } => {
                    let named = fields.iter().filter(|(_, slot)| live.contains(slot));
                    // A clustered scan's range is of `_id`s.
                    let mut names: BTreeSet<String> = named.map(|(name, _)| name.clone()).collect();
                    names.insert("_id".to_string());
                    return (!live.contains(record)).then_some(names);
                }
                Stage::Filter { predicate, .. } => read(&mut live, predicate),
                Stage::LimitSkip { .. } => {}
                Stage::Project { binds, .. } => {
                    for (slot, e) in binds.iter().rev() {
                        let mut fails = false;
                        super::gen_expression::walk(e, &mut |e| {
                            fails |= matches!(e, Expr::Func("fail", _));
                        });
                        if fails || live.contains(slot) {
                            read(&mut live, e);
                        }
                    }
                }
                Stage::Sort { keys, .. } => live.extend(keys.iter().map(|(slot, _)| *slot)),
                Stage::Group { keys, aggs, .. } => {
                    let above = std::mem::take(&mut live);
                    for agg in aggs.iter().filter(|a| above.contains(&a.slot)) {
                        if let Some(arg) = &agg.arg {
                            read(&mut live, arg);
                        }
                    }
                    live.extend(keys);
                }
                _ => return None,
            }
            at = at.input()?;
        }
    }

    /// The stage's inputs, in the order its statistics list them.
    pub fn inputs(&self) -> Vec<&Stage> {
        match self {
            Stage::Branch { then_, else_, .. } => vec![then_, else_],
            Stage::Union { inputs, .. } => inputs.iter().map(|(_, s)| s).collect(),
            Stage::SMerge { inputs, .. } => inputs.iter().map(|i| &i.input).collect(),
            Stage::Nlj { outer, inner, .. }
            | Stage::IndexJoin { outer, inner, .. }
            | Stage::HashLookup { outer, inner, .. } => {
                vec![outer, inner]
            }
            other => other.input().into_iter().collect(),
        }
    }

    pub fn input(&self) -> Option<&Stage> {
        match self {
            Stage::Scan { .. }
            | Stage::IxSeek { .. }
            | Stage::IxScanGeneric { .. }
            | Stage::Coscan { .. }
            | Stage::Branch { .. }
            | Stage::Union { .. }
            | Stage::SMerge { .. }
            | Stage::Nlj { .. }
            | Stage::Seek { .. }
            | Stage::IxSeekBounds { .. }
            | Stage::IndexJoin { .. }
            | Stage::HashLookup { .. } => None,
            Stage::LimitLit { input, .. }
            | Stage::Unwind { input, .. }
            | Stage::UniqueRoaring { input, .. } => Some(input),
            Stage::Filter { input, .. }
            | Stage::LimitSkip { input, .. }
            | Stage::Project { input, .. }
            | Stage::Sort { input, .. }
            | Stage::Group { input, .. } => Some(input),
        }
    }
}

impl Agg {
    /// The accumulator as `group` prints it: `fn(arg)`.
    pub fn call(&self) -> Expr {
        let mut args: Vec<Expr> = match self.func {
            AggFn::CollAddToSet(c) => vec![Expr::Slot(c)],
            _ => vec![],
        };
        args.extend(self.arg.iter().cloned());
        if let AggFn::AddToArray(cap) | AggFn::AddToSet(cap) = self.func {
            args.push(Expr::Const(Some(Bson::Int32(cap))));
        }
        Expr::Func(self.func.name(), args)
    }
}

#[cfg(test)]
mod tests {
    use super::super::expr::{BinOp, Expr};
    use super::Stage;
    use bson::{doc, Bson};

    /// `[{$match: {a: {$gt: 1}}}, {$limit: 2}, ...]` over `a` 0..5: the
    /// filter stops after the second match, so it tested four rows and the
    /// scan read four, neither at EOF; the limit is (mongod 8.2.11,
    /// measured 2026-11-08).
    #[test]
    fn a_limit_stops_what_is_under_it() {
        let docs: Vec<_> = (0..5).map(|i| doc! { "a": i }).collect();
        let scan = Stage::Scan {
            range: None,
            node: 1,
            record: 1,
            record_id: 2,
            fields: vec![("a".into(), 3)],
            uuid: String::new(),
            forward: true,
        };
        let predicate = Expr::fill_empty(
            Expr::bin(BinOp::Gt, Expr::Slot(3), Expr::Const(Some(Bson::Int32(1)))),
            Expr::Const(Some(Bson::Boolean(false))),
        );
        let filter = Stage::Filter {
            node: 1,
            predicate,
            input: Box::new(scan),
        };
        let limit = Stage::LimitSkip {
            node: 2,
            limit: Some((4, 2)),
            skip: None,
            input: Box::new(filter),
        };
        let (rows, top) = limit.run(&docs, None);
        assert_eq!(rows.len(), 2);
        assert!(top.eof);
        let f = top.input.as_deref().unwrap();
        assert_eq!((f.returned, f.tested, f.eof), (2, 4, false));
        let s = f.input.as_deref().unwrap();
        assert_eq!((s.returned, s.reads, s.eof), (4, 4, false));
    }
}
