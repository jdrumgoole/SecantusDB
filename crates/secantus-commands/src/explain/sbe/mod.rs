//! The slot-based plan mongod 8.2.11 runs for a pipeline whose `$group` it
//! pushes into the query (RM-071): `explainVersion` "2", a `winningPlan` of
//! `{queryPlan, slotBasedPlan}`, and `executionStats` made of SBE stages.
//!
//! The plan is built as mongod's stage builders build it (`gen_group.cpp`,
//! `gen_accumulator.cpp`, `gen_coll_scan.cpp`), printed as its debug printer
//! prints it, and RUN over the collection's documents, so every count in
//! `executionStats` comes from executing the slot program.
//!
//! What is built here: a `$group` (or the `$group` a `$count` is) over a
//! collection scan with no sort, hint or collation, whose filter is
//! comparisons and their `$and`s (`filter.rs`), with a skip and a limit
//! when the group reads no field; whose `_id` and accumulator arguments
//! are field paths, `$$ROOT` or constants, and whose accumulators are
//! `$sum`, `$count`, `$avg`, `$first`, `$last`, `$min`, `$max`, `$push` and
//! `$addToSet`. And a `find` a `queryFramework: "sbe"` query setting puts
//! in SBE (RM-418, `find.rs`): the same collection scan, filter, skip and
//! limit, with a simple projection over them, which is also what it runs
//! for a `distinct` and an `aggregate`'s query, with the `$addFields` an
//! `aggregate` puts over it (RM-542). And the hash join of a `$lookup` on
//! `localField` / `foreignField` over a collection scan (`lookup.rs`,
//! RM-683): `hash_lookup` over the query's plan and a scan of the foreign
//! collection, each foreign record's keys made by a correlated program of
//! `nlj`, `branch`, `union`, `unwind`, `limit` and `coscan` (`corr.rs`),
//! run over both collections' documents, and its indexed loop join when an
//! index leads with the foreign field (`index_join.rs`, RM-683): `nlj` over
//! the local rows with, for each, `ixseek` of the intervals of the index,
//! `unique_roaring` over a multikey one and a `seek` of each document.
//! Everything else SBE runs is still
//! explained in the classic shape (`tasks/backlog-rust-mongodb.md`, RM-071,
//! RM-543).

pub(crate) mod bounds_checker;
mod corr;
mod expr;
mod filter;
mod find;
mod gen_expression;
mod group;
mod index_join;
mod lookup;
mod print;
mod stage;
mod tally;

use bson::{doc, Bson, Document};
use expr::Slot;
pub(crate) use filter::Filter;
pub(crate) use find::Merge;
pub(crate) use group::{Front, Seek};
pub(crate) use index_join::{seekable_keys, ForeignIndex};
pub(crate) use lookup::Join;
pub(crate) use stage::{refusing_sort, IndexKeys};
use stage::{Counted, Stage};

/// A built slot-based plan.
pub(crate) struct Plan {
    root: Stage,
    result: Slot,
    /// The constants the plan reads from slots (its `$in` lists, skip and
    /// limit), as its environment prints them.
    env: Vec<(Slot, String)>,
    /// The `queryPlan`: the query solution the stages were built from.
    query_plan: Document,
    /// The collection does not exist: `limit 0` over `coscan`.
    eof: bool,
    /// The query's collation, under which the stages compare values.
    collation: Option<secantus_core::collation::Collation>,
}

/// The plan for `group` (a `$group` spec) over `front`, a collection scan
/// of the collection whose UUID is `uuid`; `last`: nothing classic follows,
/// so the result is a BSON object (`newBsonObj`) rather than an SBE one
/// (`newObj`). `None` when the group is outside what is built here.
pub(crate) fn group_plan(
    group: &Document,
    uuid: &str,
    last: bool,
    front: &Front,
    sort: Option<&[(String, bool)]>,
) -> Option<Plan> {
    group::build(group, uuid, last, front, sort)
}

/// The plan for a `find` whose query is `front` and whose projection is
/// `projection`, a collection scan of the collection whose UUID is `uuid`.
/// `None` when its filter or projection is outside what is built here.
pub(crate) fn find_plan(uuid: &str, front: &Front, projection: Option<&Document>) -> Option<Plan> {
    find::build(uuid, front, projection)
}

/// The plan for a `find` whose query is `front`, an index scan that covers
/// its `projection`, under `queryFramework: "sbe"` (RM-543). `None` when it
/// is outside what is built here.
pub(crate) fn covered_plan(uuid: &str, front: &Front, projection: &Document) -> Option<Plan> {
    find::build_covered(uuid, front, projection)
}

/// The plan for a `find` whose query is `front`, sorted on `keys`
/// (fields or paths, `true`: descending) and projected by `projection`,
/// under `queryFramework: "sbe"` (RM-543). `None` when it is outside what is built here.
pub(crate) fn sorted_plan(
    uuid: &str,
    front: &Front,
    keys: &[(String, bool)],
    projection: Option<&Document>,
) -> Option<Plan> {
    find::build_sorted(uuid, front, keys, projection)
}

/// The plan for a `find` whose query is `front`, an index scan that covers
/// its `projection`, sorted on `keys` (RM-543), under `queryFramework:
/// "sbe"`. `None` when it is outside what is built here.
pub(crate) fn sorted_covered_plan(
    uuid: &str,
    front: &Front,
    keys: &[(String, bool)],
    projection: &Document,
) -> Option<Plan> {
    find::build_sorted_covered(uuid, front, keys, projection)
}

/// The plan for a `find` whose blocking sort of index keys sits below its
/// `FETCH` (RM-10074). `None` when it is outside what is built here.
pub(crate) fn sorted_below_plan(
    uuid: &str,
    front: &Front,
    keys: &[(String, bool)],
    projection: Option<&Document>,
) -> Option<Plan> {
    find::build_sorted_below(uuid, front, keys, projection)
}

/// The plan for a `find` whose blocking sort the index gives over the
/// points of an `$in` (RM-543): an `smerge` of an `ixseek` per point.
/// `None` when it is outside what is built here.
pub(crate) fn merged_plan(uuid: &str, merge: &find::Merge, projection: &Document) -> Option<Plan> {
    find::build_merged(uuid, merge, projection)
}

/// Whether `group` reads each document whole (`$$ROOT`).
pub(crate) fn group_reads_document(group: &Document) -> bool {
    group::reads_document(group)
}

/// The plan for a query `front` with `adds` (`$addFields` specs, in
/// order) over it, as `aggregate` runs it under `queryFramework: "sbe"`
/// (RM-542). `None` when a spec is outside what is built here.
pub(crate) fn added_plan(uuid: &str, front: &Front, adds: &[Document]) -> Option<Plan> {
    find::build_added(uuid, front, adds)
}

/// The plan for `joins` (`$lookup` stages on `localField` / `foreignField`,
/// in order) over `front`, a collection scan of the collection whose UUID
/// is `uuid` (RM-683), under the `$project` in front `projection`
/// (RM-827); `last`: nothing classic follows; `reads`: the fields a
/// `$group` after the joins reads, which the scan reads under a projection
/// of several fields (RM-827); `nothing`: that group reads the `as` field,
/// which the projection under the join is asked for and does not keep;
/// `group`: a `$group` in front of the joins, whose groups they read.
/// `None` when it is outside what is built here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lookup_plan(
    uuid: &str,
    front: &Front,
    joins: &[Join],
    last: bool,
    collation: Option<&secantus_core::collation::Collation>,
    sort: Option<&[(String, bool)]>,
    projection: Option<&Document>,
    reads: Option<&std::collections::BTreeSet<String>>,
    nothing: bool,
    group: Option<&Document>,
) -> Option<Plan> {
    lookup::build(
        uuid, front, joins, last, collation, sort, projection, reads, nothing, group,
    )
}

/// `group` (a `$group` spec) over `plan`, the `$lookup`s it follows
/// (RM-827); `last`: nothing classic follows. `None` when it is outside
/// what is built here.
pub(crate) fn group_after(plan: Plan, group: &Document, last: bool) -> Option<Plan> {
    group::after(plan, group, last)
}

/// The top-level fields a `$group` spec reads, sorted; `None` when it
/// reads anything but fields and constants (RM-827).
pub(crate) fn group_reads(group: &Document) -> Option<std::collections::BTreeSet<String>> {
    group::reads(group)
}

/// The plan mongod builds over a collection that does not exist.
pub(crate) fn eof_plan() -> Plan {
    Plan {
        root: Stage::Scan {
            forward: true,
            range: None,
            node: 1,
            record: 1,
            record_id: 0,
            fields: vec![],
            uuid: String::new(),
        },
        result: 1,
        env: vec![],
        query_plan: doc! { "stage": "EOF", "planNodeId": 1, "type": "nonExistentNamespace" },
        eof: true,
        collation: None,
    }
}

/// A count as `BSONObjBuilder::appendNumber` stores it: an int32 when it
/// fits.
pub(super) fn number(n: i64) -> Bson {
    match i32::try_from(n) {
        Ok(small) => Bson::Int32(small),
        Err(_) => Bson::Int64(n),
    }
}

/// `internalDocumentSourceCursorInitialBatchSize`: the first batch a
/// `$cursor` stage loads; each later one is twice the one before.
const INITIAL_BATCH: i64 = 32;

/// How a classic stage after the plan pulls from it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Pull {
    /// Nothing classic follows: the plan runs once to the end.
    Whole,
    /// A `find`'s plan: run to the end, each stage reported as it ran (a
    /// limit stops what is under it short of EOF).
    Find,
    /// A `$cursor` loads batches until the stages after it stop pulling:
    /// at a `$limit` right after it, or once it has handed over `handed`
    /// when that is less than the plan returns; else at the plan's end.
    Batches { limit: Option<i64>, handed: i64 },
}

/// What the `$cursor` stage's batches took from a plan that returns `n`:
/// the documents produced, the number of batches loaded, and whether the
/// plan was asked past its last document (a batch came back short). A batch
/// that comes back full is followed by another unless the stages after the
/// cursor have their `demand`, so a plan that returns exactly a batch's
/// worth is asked once more and answers nothing.
pub(crate) fn batches(n: i64, demand: Option<i64>) -> (i64, i64, bool) {
    let (mut got, mut loads, mut size) = (0_i64, 0_i64, INITIAL_BATCH);
    loop {
        let this = size.min(n - got);
        got += this;
        loads += 1;
        if this < size {
            return (got, loads, true);
        }
        if demand.is_some_and(|d| got >= d) {
            return (got, loads, false);
        }
        size *= 2;
    }
}

impl Plan {
    /// The plan of a `$natural: -1` find: every collection scan backward.
    pub fn read_backward(&mut self) {
        self.root.read_backward();
        fn flip(d: &mut Document) {
            if d.get_str("stage") == Ok("COLLSCAN") {
                d.insert("direction", "backward");
            }
            for (_, v) in d.iter_mut() {
                if let Bson::Document(inner) = v {
                    flip(inner);
                }
            }
        }
        flip(&mut self.query_plan);
    }

    /// `winningPlan`'s `queryPlan` and `slotBasedPlan`.
    pub fn winning_plan(&self, is_cached: bool) -> Document {
        let (slots, stages) = if self.eof {
            (
                "$$RESULT=s1 env: { s1 = Nothing (nothing) }".to_string(),
                "[1] limit 0ll \n[1] coscan ".to_string(),
            )
        } else {
            let env: Vec<String> = self
                .env
                .iter()
                .map(|(s, v)| format!("s{s} = {v}"))
                .collect();
            (
                format!("$$RESULT=s{} env: {{ {} }}", self.result, env.join(", ")),
                print::stages(&self.root),
            )
        };
        doc! {
            "isCached": is_cached,
            "queryPlan": self.query_plan.clone(),
            "slotBasedPlan": { "slots": slots, "stages": stages },
        }
    }

    /// The `getNext` calls each stage that checks for interrupt on its own
    /// took when the plan was pulled for `demand` rows (all of them for
    /// `None`), one entry per stage in the tree's order: a `coscan` (the
    /// scan and `limit` stages of a stage builder's "one row" subtrees) and
    /// an `unwind` (`CoScanStage::getNext` and `UnwindStage::getNext` take
    /// `checkForInterruptAndYield` / `checkForInterruptNoYield` with no
    /// yield policy of their own: a check on every 128th call of the
    /// stage, `CanInterrupt`, RM-1101). The plan's other stages hold the
    /// query's yield policy, which checks by time only. A `coscan` returns
    /// on every call; an `unwind` is asked once more for each run, at its end.
    pub(crate) fn interrupt_calls(&self, docs: &[Document], demand: Option<usize>) -> Vec<i64> {
        if self.eof {
            return Vec::new();
        }
        let _collated = self
            .collation
            .as_ref()
            .map(|c| secantus_core::collation::activate(Some(c)));
        let (_, counted) = self.root.run(docs, demand);
        let mut out = Vec::new();
        interrupt_calls_under(&self.root, &counted, &mut out);
        out
    }

    /// The pings the plan's hash joins make of the query's yield policy
    /// building their foreign sides (RM-355): each `HashLookupStage::open`
    /// reads its whole inner side before the first outer row, and the
    /// stages of it that hold the policy (`ScanStage`, `HashAggStage`: the
    /// foreign scan, and the one group of each record's key set) check it at
    /// the top of each `getNext`, once for each row they return and once for
    /// the end they are asked for. An indexed or nested loop join pings for
    /// each local row it is asked for (`demand` of them, all when `None`),
    /// the calls its inner side made on those stages
    /// ([`Counted::join_pings`]); a plan with a stage whose calls are not
    /// counted at all is `None`.
    pub(crate) fn hash_join_pings(&self, docs: &[Document], demand: Option<usize>) -> Option<i64> {
        if self.eof {
            return Some(0);
        }
        let _collated = self
            .collation
            .as_ref()
            .map(|c| secantus_core::collation::activate(Some(c)));
        let (_, counted) = self.root.run(docs, demand);
        let mut total = 0;
        hash_join_pings_under(&self.root, &counted, &mut total).then_some(total)
    }

    /// Many documents, as the plan is run over them for its counts alone: of
    /// the fields those go by. None at all where the process has no memory
    /// for the run, which is then refused. `None`: as they are.
    fn lean(&self, docs: &[Document]) -> Option<Vec<Document>> {
        /// More than this is worth a second look.
        const MANY: usize = 16 << 20;
        let bytes: usize = docs.iter().map(secantus_core::memlimit::bson_len).sum();
        if bytes < MANY || self.eof {
            return None;
        }
        let Some(names) = self.root.counts_by() else {
            return (!super::held_again(docs)).then(Vec::new);
        };
        let of = |doc: &Document| {
            let kept = |name: &String| Some((name.clone(), doc.get(name)?.clone()));
            names.iter().filter_map(kept).collect()
        };
        Some(docs.iter().map(of).collect())
    }

    /// Run the plan over `docs` and report it as `executionStats`; returns
    /// the stats and what the plan produced.
    pub fn execution_stats(
        &self,
        docs: &[Document],
        pull: Pull,
        all_plans: bool,
    ) -> (Document, i64) {
        // The stages compare values under the query's collation.
        let _collated = self
            .collation
            .as_ref()
            .map(|c| secantus_core::collation::activate(Some(c)));
        let mut failure = None;
        let (stages, produced, examined, keys) = if self.eof {
            // Under a `$cursor`, saved and restored around its one batch.
            let (saved, restored) = match pull {
                Pull::Whole | Pull::Find => (0, 0),
                Pull::Batches { .. } => {
                    let (_, loads, _) = batches(0, None);
                    (loads + 1, loads)
                }
            };
            let stages = doc! {
                "stage": "limit",
                "planNodeId": 1,
                "nReturned": 0_i32,
                "executionTimeMillisEstimate": 0_i32,
                "opens": 1_i32,
                "closes": 1_i32,
                "saveState": number(saved),
                "restoreState": number(restored),
                "isEOF": 1_i32,
                "limit": 0_i32,
                "inputStage": {
                    "stage": "coscan",
                    "planNodeId": 1,
                    "nReturned": 0_i32,
                    "executionTimeMillisEstimate": 0_i32,
                    "opens": 1_i32,
                    "closes": 1_i32,
                    "saveState": number(saved),
                    "restoreState": number(restored),
                    "isEOF": 0_i32,
                },
            };
            (stages, 0, 0, 0)
        } else {
            let tallied = tally::tally(&self.root, docs);
            debug_assert!(
                docs.len() > 1_000
                    || tallied.as_ref().is_none_or(|t| {
                        format!("{t:?}") == format!("{:?}", self.root.run(docs, None).1)
                    }),
                "a stage counts otherwise a row at a time"
            );
            let lean = match &tallied {
                Some(_) => None,
                None => self.lean(docs),
            };
            let docs = lean.as_deref().unwrap_or(docs);
            let mut counted = tallied.unwrap_or_else(|| self.root.run(docs, None).1);
            failure = failed_in(&counted).cloned();
            if failure.is_some() {
                // The run stopped at the row a projection failed on: no
                // stage was closed (RM-898).
                fn unclosed(c: &mut Counted) {
                    c.closes = Some(0);
                    c.inner_closes = 0;
                    if let Some(i) = c.input.as_deref_mut() {
                        unclosed(i);
                    }
                    c.kids.iter_mut().for_each(unclosed);
                }
                unclosed(&mut counted);
            }
            let n = counted.returned;
            let (produced, saves, eof) = match pull {
                Pull::Whole | Pull::Find => (n, None, true),
                Pull::Batches { limit, handed } => {
                    let demand = limit.or((handed < n).then_some(handed));
                    let (got, loads, eof) = batches(n, demand);
                    // Saved once when the cursor is prepared and after each
                    // batch, restored before each batch.
                    (got, Some((loads + 1, loads)), eof)
                }
            };
            // With no group, nothing runs to the end before the top returns:
            // each stage ran as far as the documents pulled from the top
            // asked (RM-542).
            let grouped = {
                let mut at = Some(&self.root);
                let mut found = false;
                while let Some(st) = at {
                    found |= matches!(st, Stage::Group { .. } | Stage::Sort { .. });
                    at = st.input();
                }
                found
            };
            let counted = if failure.is_none() && !grouped && produced < n {
                self.root.run(docs, Some(produced as usize)).1
            } else {
                counted
            };
            // What the scans and index seeks under the plan read; an index
            // seek examines keys and no document.
            fn examined_by(c: &Counted) -> (i64, i64) {
                let (mut docs, mut keys) = if c.seeks > 0 {
                    (0, c.keys)
                } else {
                    (c.reads, 0)
                };
                for below in c.children() {
                    let (d, k) = examined_by(below);
                    docs += d;
                    keys += k;
                }
                (docs, keys)
            }
            let (examined, keys) = examined_by(&counted);
            let pulled = Pulled { produced, eof };
            let pulled = (grouped && !matches!(pull, Pull::Find)).then_some(&pulled);
            let stages = stats_doc(&self.root, &counted, pulled, saves);
            (stages, produced, examined, keys)
        };
        let mut out = doc! { "executionSuccess": failure.is_none() };
        if let Some((code, message)) = &failure {
            out.insert("errorMessage", message.as_str());
            out.insert("errorCode", *code);
        }
        out.insert("nReturned", number(produced));
        out.insert("executionTimeMillis", 0_i32);
        out.insert("totalKeysExamined", number(keys));
        out.insert("totalDocsExamined", number(examined));
        out.insert("executionStages", stages);
        if all_plans {
            out.insert("allPlansExecution", Bson::Array(vec![]));
        }
        (out, produced)
    }
}

/// [`Plan::hash_join_pings`] for the stages along the outer side of `stage`;
/// `false` for one whose pings are not counted. An indexed or nested loop
/// join pings as it pulls each local row (its ixseek, seeks and group; its
/// foreign scan and group), which [`Counted::join_pings`] sums for the rows
/// it ran for (29 on mongod 8.2.11 for 4 local rows, 6 foreign, 3 matches
/// each, where the plan's `opens` and `eof` counts give 33: they count the
/// ends of runs a `limit 1` cut short).
fn hash_join_pings_under(stage: &Stage, counted: &Counted, total: &mut i64) -> bool {
    match stage {
        Stage::HashLookup { outer, inner, .. } => {
            let [below_outer, below_inner] = counted.children()[..] else {
                return false;
            };
            *total += policy_pings(inner, below_inner, false);
            hash_join_pings_under(outer, below_outer, total)
        }
        Stage::IndexJoin { outer, .. } => {
            let [below_outer, _] = counted.children()[..] else {
                return false;
            };
            let Some(pings) = counted.join_pings else {
                return false;
            };
            *total += pings;
            hash_join_pings_under(outer, below_outer, total)
        }
        Stage::Scan { .. } | Stage::Project { .. } | Stage::Filter { .. } => stage
            .inputs()
            .into_iter()
            .zip(counted.children())
            .all(|(input, below)| hash_join_pings_under(input, below, total)),
        _ => false,
    }
}

/// The `getNext` calls the stages under `stage` that hold the yield policy
/// took: one for each row they returned and one for each run that asked for
/// its end (a stage run again for each row of the stage it is correlated
/// with is pulled to its end every time, except under a `limit` that is
/// reached first: `capped`).
fn policy_pings(stage: &Stage, counted: &Counted, capped: bool) -> i64 {
    let own = match stage {
        Stage::Scan { .. }
        | Stage::Seek { .. }
        | Stage::IxSeek { .. }
        | Stage::IxScanGeneric { .. }
        | Stage::IxSeekBounds { .. }
        | Stage::Sort { .. }
        | Stage::Group { .. } => {
            let runs = counted.opens.unwrap_or(1);
            let ends = if capped {
                (runs - counted.returned).max(0)
            } else {
                counted
                    .opens
                    .filter(|opens| *opens > 1)
                    .unwrap_or(i64::from(counted.eof))
            };
            counted.returned + ends
        }
        _ => 0,
    };
    let capped = matches!(stage, Stage::LimitLit { .. });
    own + stage
        .inputs()
        .into_iter()
        .zip(counted.children())
        .map(|(input, below)| policy_pings(input, below, capped))
        .sum::<i64>()
}

/// [`Plan::interrupt_calls`] for `stage` and the stages under it.
fn interrupt_calls_under(stage: &Stage, counted: &Counted, out: &mut Vec<i64>) {
    match stage {
        Stage::Coscan { .. } => out.push(counted.returned),
        Stage::Unwind { .. } => out.push(counted.returned + counted.opens.unwrap_or(1)),
        _ => {}
    }
    for (input, below) in stage.inputs().into_iter().zip(counted.children()) {
        interrupt_calls_under(input, below, out);
    }
}

/// The error a stage's run stopped with, from the stage or one under it.
fn failed_in(c: &Counted) -> Option<&(i32, String)> {
    c.failed
        .as_ref()
        .or_else(|| c.children().into_iter().find_map(failed_in))
}

/// How far the plan's top was pulled.
struct Pulled {
    produced: i64,
    /// The plan was asked past its last document.
    eof: bool,
}

/// One stage's `executionStages` entry. The group and the stages above it
/// return what the `$cursor` pulled; what is under the group ran to the end
/// before it returned anything (`pulled` is `None`).
fn stats_doc(
    stage: &Stage,
    counted: &Counted,
    pulled: Option<&Pulled>,
    saves: Option<(i64, i64)>,
) -> Document {
    let returned = pulled.map_or(counted.returned, |p| counted.returned.min(p.produced));
    let eof = pulled.map_or(counted.eof, |p| p.eof);
    let (saved, restored) = saves.unwrap_or((0, 0));
    let mut out = doc! {
        "stage": stage.name(),
        "planNodeId": stage.node() as i32,
        "nReturned": number(returned),
        "executionTimeMillisEstimate": 0_i32,
        "opens": number(counted.opens.unwrap_or(1)),
        "closes": number(counted.closes.unwrap_or(1)),
        "saveState": number(saved),
        "restoreState": number(restored),
        "isEOF": i32::from(eof),
    };
    print::specific_stats(stage, counted, &mut out);
    let under = if matches!(stage, Stage::Group { .. }) {
        None
    } else {
        pulled
    };
    let inputs: Vec<Document> = stage
        .inputs()
        .into_iter()
        .zip(counted.children())
        .map(|(input, below)| stats_doc(input, below, under, saves))
        .collect();
    match (stage, inputs.len()) {
        (Stage::Branch { .. }, 2) => {
            out.insert("thenStage", inputs[0].clone());
            out.insert("elseStage", inputs[1].clone());
        }
        (Stage::Nlj { .. } | Stage::IndexJoin { .. }, 2) => {
            out.insert("outerStage", inputs[0].clone());
            out.insert("innerStage", inputs[1].clone());
        }
        (Stage::Union { .. } | Stage::HashLookup { .. } | Stage::SMerge { .. }, _) => {
            out.insert(
                "inputStages",
                Bson::Array(inputs.into_iter().map(Bson::Document).collect()),
            );
        }
        (_, 1) => {
            out.insert("inputStage", inputs.into_iter().next().unwrap_or_default());
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::batches;

    /// The `$cursor` batches mongod 8.2.11 loads from a pushed-down
    /// `$group` (`saveState` - 1 of its stages), measured 2026-11-08.
    #[test]
    fn cursor_batches_double() {
        for (n, demand, loads, got) in [
            (0, None, 1, 0),
            (10, None, 1, 10),
            (31, None, 1, 31),
            (32, None, 2, 32),
            (33, None, 2, 33),
            (96, None, 3, 96),
            (97, None, 3, 97),
            (300, None, 4, 300),
            (5000, None, 8, 5000),
            (32, Some(40), 2, 32),
            (96, Some(40), 2, 96),
            (300, Some(40), 2, 96),
            (5000, Some(3), 1, 32),
            (10, Some(3), 1, 10),
        ] {
            let (g, l, _) = batches(n, demand);
            assert_eq!((g, l), (got, loads), "n={n} demand={demand:?}");
        }
        // Two full batches satisfy a `$limit: 40` over 96: never asked again.
        assert!(!batches(96, Some(40)).2);
        assert!(batches(97, None).2);
    }
}
