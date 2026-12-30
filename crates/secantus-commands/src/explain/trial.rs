//! mongod's trial of candidate plans, counted.
//!
//! When more than one plan can answer a query, mongod runs them side by
//! side over the collection, one unit of work each in turn, until one has
//! handed over the documents the trial asks for or has run out. Each plan
//! is then scored (`plan_ranker.cpp`, measured on 8.2.11 with
//! `allPlansExecution`):
//!
//! ```text
//! 1 + advanced / works + (1 if it ran out) + ε for each of: no FETCH,
//! no SORT, no index intersection; ε = min(1 / (10 · works), 1e-4)
//! ```
//!
//! A DISTINCT_SCAN plan of a `$group` an aggregate answers from one
//! (`$groupByDistinctScan`) also gains `min(1 - p, 4p)` for its
//! productivity `p` (`groupByDistinctBonus`).
//!
//! and the best kept. Here each candidate is stepped with the stage rules
//! of `PlanStage::work`, over the documents the caller holds, and what each
//! stage counted during the trial is kept for `allPlansExecution`.

use super::bounds::Interval;
use super::exec::{
    between_ends, entries, fixed_extra, holds_documents, merge_head, Entry, Env, Head, Scan, Step,
    Work, HELD,
};
use super::node::{num, IxScan, Node, Stats, WorkCounts};
use bson::Document;
use secantus_core::heap::Heap;
use std::collections::HashMap;
use std::collections::{BTreeSet, VecDeque};

/// Each index's entries, by name and direction.
/// By index name and direction, and whether its keys hold the slot of a
/// compound wildcard entry that names no path; for a text index, the term.
type Entries = HashMap<(String, bool, bool, Option<String>), Vec<Entry>>;

/// A stage being stepped one work at a time.
struct Stage<'a> {
    node: &'a Node,
    inputs: Vec<Stage<'a>>,
    scan: Option<Scan>,
    pos: usize,
    /// An `OR`'s or a SORT_MERGE's rows that came with their document.
    held: BTreeSet<usize>,
    seen: BTreeSet<usize>,
    /// A DISTINCT_SCAN: the values it has handed over.
    prefixes: BTreeSet<Vec<Vec<u8>>>,
    /// A sort: what its input returned, and once that ended, the output.
    pending: Vec<usize>,
    buffer: Option<Vec<usize>>,
    /// A SORT_MERGE's children without a head; an AND_SORTED's children
    /// still to reach its target.
    queue: Option<VecDeque<usize>>,
    heads: Heap<Head>,
    /// An AND_SORTED's target: the child that named it, and the RecordId.
    target: Option<(usize, usize)>,
    count: i64,
    /// A TEXT_OR has done the work that begins it.
    begun: bool,
    /// The stage has reported that it is done.
    ended: bool,
    returned: i64,
    docs: i64,
    extra: Document,
    /// Calls to `work()`, and those that answered NEED_TIME.
    works: i64,
    need_time: i64,
    /// A scan of a clustered collection between two `_id`s: the rows it
    /// reads and how many of them are within its range.
    clustered: Option<(Vec<usize>, usize)>,
    /// A projection that computes its fields on each document it returns,
    /// as an explain's run does, which a trial need not (RM-898).
    evaluates: bool,
    /// The error a computed projection raised on a document, `(code,
    /// message)`: the run stops there, as mongod's executor does.
    error: Option<(i32, String)>,
    /// A sort that may not spill: the row it could not hold, and, run again,
    /// the row to fail at.
    refused: Option<usize>,
    refuses_at: Option<usize>,
}

impl<'a> Stage<'a> {
    /// `None`: a stage the trial does not step.
    fn new(node: &'a Node, env: &Env, cache: &mut Entries) -> Option<Stage<'a>> {
        let inputs: Vec<&Node> = match node {
            Node::IxScan(_)
            | Node::CountScan(_)
            | Node::CollScan { .. }
            | Node::DistinctScan(..)
            | Node::IdHack(_)
            | Node::Eof(_) => vec![],
            Node::Fetch { input, .. }
            | Node::Sort { input, .. }
            | Node::TextMatch { input, .. }
            | Node::Projection { input, .. }
            | Node::Skip(_, input)
            | Node::Limit(_, input)
            | Node::ReturnKey(input)
            | Node::SortKeyGenerator(input)
            | Node::Subplan(input) => vec![input],
            Node::Or(inputs)
            | Node::TextOr(inputs)
            | Node::AndSorted(inputs)
            | Node::SortMerge { inputs, .. } => inputs.iter().collect(),
            _ => return None,
        };
        let scan = match node {
            Node::IxScan(ix) | Node::CountScan(ix) | Node::DistinctScan(ix, _, _) => {
                let all = cache
                    .entry((
                        ix.index.name.clone(),
                        ix.backward,
                        ix.index
                            .wildcard
                            .as_ref()
                            .is_some_and(|w| w.value_at.is_some()),
                        ix.index.text.as_ref().map(|t| t.term.clone()),
                    ))
                    .or_insert_with(|| entries(&ix.index, ix.backward, env));
                Some(Scan::over(ix, &between_ends(ix, all, env)))
            }
            _ => None,
        };
        let mut extra = Document::new();
        if let Node::AndSorted(inputs) = node {
            for i in 0..inputs.len() {
                extra.insert(format!("failedAnd_{i}"), 0_i32);
            }
        }
        let mut inputs: Vec<Stage> = inputs
            .into_iter()
            .map(|n| Stage::new(n, env, cache))
            .collect::<Option<_>>()?;
        if let Node::Sort { on_keys: true, .. } = node {
            inputs[0].keep_found();
        }
        Some(Stage {
            node,
            inputs,
            scan,
            pos: 0,
            seen: BTreeSet::new(),
            held: BTreeSet::new(),
            prefixes: BTreeSet::new(),
            pending: Vec::new(),
            buffer: None,
            queue: None,
            heads: Heap::new(),
            target: None,
            count: 0,
            begun: false,
            ended: false,
            returned: 0,
            docs: 0,
            extra,
            works: 0,
            need_time: 0,
            clustered: match node {
                Node::CollScan {
                    backward,
                    range: Some(range),
                    ..
                } => Some(super::exec::clustered_reads(range, *backward, env)),
                _ => None,
            },
            evaluates: false,
            error: None,
            refused: None,
            refuses_at: None,
        })
    }

    /// Every computed projection in the tree evaluates its documents, and
    /// an error of a filter's on one is the stage's.
    fn evaluate(&mut self) {
        self.evaluates = true;
        self.inputs.iter_mut().for_each(Stage::evaluate);
    }

    /// The row at which the tree's sort had more than it may hold.
    fn refused(&self) -> Option<usize> {
        self.refused
            .or_else(|| self.inputs.iter().find_map(Stage::refused))
    }

    /// Have the tree's sort fail as it takes the row at `at`.
    fn refuse_at(&mut self, at: usize) {
        if matches!(self.node, Node::Sort { .. }) {
            self.refuses_at = Some(at);
        }
        self.inputs.iter_mut().for_each(|i| i.refuse_at(at));
    }

    /// The error a projection or a filter in the tree failed with.
    fn failure(&self) -> Option<&(i32, String)> {
        self.error
            .as_ref()
            .or_else(|| self.inputs.iter().find_map(Stage::failure))
    }

    /// Below a SORT of index keys: each scan keeps the key it found each
    /// document at.
    fn keep_found(&mut self) {
        match self.node {
            Node::IxScan(_) => {
                if let Some(scan) = self.scan.as_mut() {
                    scan.keep_found();
                }
            }
            Node::Projection { .. } | Node::Or(_) => {
                self.inputs.iter_mut().for_each(Stage::keep_found);
            }
            _ => {}
        }
    }

    /// The scan that returned `row` and the key it found it at: an `$or`'s
    /// first child to return it, the one whose copy it kept.
    fn found(&self, row: usize) -> Option<(&IxScan, &[Vec<u8>])> {
        match self.node {
            Node::IxScan(ix) => Some((ix, self.scan.as_ref()?.found_at(row)?)),
            Node::Projection { .. } | Node::Or(_) => self.inputs.iter().find_map(|i| i.found(row)),
            _ => None,
        }
    }

    /// Whether `row` came up from here as a document, not as the key an
    /// index scan found (an `OR` keeps the first copy of a repeat).
    fn holds(&self, row: usize) -> bool {
        match self.node {
            Node::Or(_) | Node::SortMerge { .. } => self.held.contains(&row),
            Node::IxScan(_) => false,
            _ => {
                self.inputs.is_empty()
                    || holds_documents(self.node)
                    || self.inputs.iter().any(|i| i.holds(row))
            }
        }
    }

    fn work(&mut self, env: &Env) -> Work {
        // `FetchStage::doWork` answers IS_EOF without working its input
        // once that input is at its end -- a SORT_MERGE that handed over its
        // last head knows it is (RM-437). `SubplanStage::doWork` does the
        // same, so a filled LIMIT below it is not worked again (RM-1064), and
        // `TextMatchStage`'s.
        let passes = matches!(
            self.node,
            Node::Fetch { .. } | Node::Subplan(_) | Node::TextMatch { .. }
        );
        let out = if passes && self.is_eof() {
            Work::Eof
        } else {
            self.step(env)
        };
        if self.evaluates && self.failure().is_none() {
            // The stage whose filter it was is the first to come back here.
            let failed = env.failed.and_then(|f| f.borrow().clone());
            self.error = failed
                .as_ref()
                .and_then(secantus_core::fallback::Fallback::as_mongo)
                .map(|(code, message)| (code, message.to_string()));
        }
        self.works += 1;
        match out {
            Work::Advanced(_) => self.returned += 1,
            Work::Eof => self.ended = true,
            // A stage that failed, and each stage over it, answers no
            // NEED_TIME: its error ends the run.
            Work::NeedTime if !self.evaluates || self.failure().is_none() => self.need_time += 1,
            Work::NeedTime => {}
        }
        out
    }

    /// `PlanStage::isEOF()`, which the score reads: a stage that passes
    /// documents along is done when its input is, a limit when it has
    /// handed over its documents, a merge when no child has any left.
    fn is_eof(&self) -> bool {
        match self.node {
            Node::Fetch { .. }
            | Node::TextMatch { .. }
            | Node::Projection { .. }
            | Node::Skip(..)
            | Node::ReturnKey(_)
            | Node::SortKeyGenerator(_)
            | Node::Subplan(_) => self.ended || self.inputs[0].is_eof(),
            Node::Limit(n, _) => self.ended || self.count >= *n || self.inputs[0].is_eof(),
            Node::IdHack(_) => self.ended || self.pos > 0,
            Node::Eof(_) => true,
            Node::Or(_) => self.ended || self.pos >= self.inputs.len(),
            Node::SortMerge { .. } => {
                self.ended
                    || (self.queue.as_ref().is_some_and(VecDeque::is_empty)
                        && self.heads.is_empty())
            }
            _ => self.ended,
        }
    }

    fn step(&mut self, env: &Env) -> Work {
        match self.node {
            Node::IxScan(_) | Node::CountScan(_) => match self.scan.as_mut() {
                Some(scan) => scan.work(env),
                None => Work::Eof,
            },
            Node::IdHack(value) => {
                if self.pos > 0 {
                    return Work::Eof;
                }
                self.pos = 1;
                let found = super::exec::id_row(value, env);
                self.docs = i64::from(found.is_some());
                found.map_or(Work::Eof, Work::Advanced)
            }
            Node::DistinctScan(_, width, _) => {
                let (Some(scan), prefixes) = (self.scan.as_mut(), &mut self.prefixes) else {
                    return Work::Eof;
                };
                match scan.work_distinct(*width, prefixes) {
                    Step::Entry(row) => Work::Advanced(row),
                    Step::Seek => Work::NeedTime,
                    Step::End => {
                        self.count = 1;
                        Work::Eof
                    }
                }
            }
            Node::CollScan {
                filter,
                range: Some(_),
                ..
            } => {
                let Some((reads, inside)) = self.clustered.as_ref() else {
                    return Work::Eof;
                };
                if self.pos >= reads.len() {
                    return Work::Eof;
                }
                let row = reads[self.pos];
                let past = self.pos >= *inside;
                self.pos += 1;
                self.docs += 1;
                if past {
                    return Work::Eof;
                }
                if env.matches(row, filter) {
                    Work::Advanced(row)
                } else {
                    Work::NeedTime
                }
            }
            Node::CollScan {
                filter, backward, ..
            } => {
                if self.pos >= env.docs.len() {
                    return Work::Eof;
                }
                let row = if *backward {
                    env.docs.len() - 1 - self.pos
                } else {
                    self.pos
                };
                self.pos += 1;
                self.docs += 1;
                if env.matches(row, filter) {
                    Work::Advanced(row)
                } else {
                    Work::NeedTime
                }
            }
            Node::Fetch { filter, .. } => match self.inputs[0].work(env) {
                Work::Advanced(row) => {
                    self.docs += 1;
                    if self.inputs[0].holds(row) {
                        bump(&mut self.extra, HELD);
                    }
                    if env.matches(row, filter) {
                        Work::Advanced(row)
                    } else {
                        Work::NeedTime
                    }
                }
                other => other,
            },
            Node::Projection { name, spec, input }
                if self.evaluates && *name == "PROJECTION_DEFAULT" && env.known.is_none() =>
            {
                match self.inputs[0].work(env) {
                    Work::Advanced(row) => {
                        let none = secantus_core::vars::Vars::new();
                        let vars = env.vars.unwrap_or(&none);
                        let scores = spec
                            .values()
                            .any(crate::text::reads_score)
                            .then(|| super::node::scored_by(input))
                            .flatten();
                        let projected = match scores {
                            Some(clause) => {
                                let mut doc = env.docs[row].clone();
                                if let Some(score) = clause.score(&doc) {
                                    doc.insert(crate::text::SCORE, score);
                                }
                                secantus_core::projection::apply_projection_with(
                                    &doc,
                                    &crate::text::projection_reading_score(spec),
                                    env.query,
                                    vars,
                                )
                            }
                            None => secantus_core::projection::apply_projection_with(
                                &env.docs[row],
                                spec,
                                env.query,
                                vars,
                            ),
                        };
                        match projected.as_ref().map_err(|e| e.as_mongo()) {
                            Err(Some((code, msg))) => {
                                self.error = Some((code, msg.to_string()));
                                Work::NeedTime
                            }
                            _ => Work::Advanced(row),
                        }
                    }
                    other => other,
                }
            }
            Node::Projection { .. }
            | Node::ReturnKey(_)
            | Node::SortKeyGenerator(_)
            | Node::Subplan(_) => self.inputs[0].work(env),
            Node::Skip(n, _) => match self.inputs[0].work(env) {
                Work::Advanced(_) if self.count < *n => {
                    self.count += 1;
                    Work::NeedTime
                }
                other => other,
            },
            Node::Limit(n, _) => {
                if self.count >= *n {
                    return Work::Eof;
                }
                let out = self.inputs[0].work(env);
                if matches!(out, Work::Advanced(_)) {
                    self.count += 1;
                }
                out
            }
            // A blocking sort takes one work per work of its input, the one
            // that ends it included, then one per document it hands over,
            // then one to report that it is done. Which order it hands them
            // over in does not change the counts.
            Node::Sort {
                limit,
                pattern,
                input,
                keeps_metadata,
                ..
            } => {
                if self.buffer.is_none() {
                    match self.inputs[0].work(env) {
                        Work::Advanced(row) => {
                            if self.refuses_at == Some(self.pending.len()) {
                                let budget = secantus_core::memlimit::budgets().sort;
                                self.error =
                                    secantus_core::sorter::refused(budget, limit.is_some())
                                        .as_mongo()
                                        .map(|(code, message)| (code, message.to_string()));
                            }
                            self.pending.push(row);
                        }
                        Work::NeedTime => {}
                        Work::Eof => {
                            let mut all = std::mem::take(&mut self.pending);
                            // What the sort held, counted when it sorts: a
                            // sort the trial does not finish reports none.
                            let keys = super::exec::key_members(pattern, &all, env, |r| {
                                self.inputs[0].found(r)
                            });
                            let failed = super::exec::sort_stats(
                                &mut self.extra,
                                pattern,
                                *limit,
                                input,
                                &all,
                                keys,
                                *keeps_metadata,
                                env,
                            );
                            self.refused = failed.filter(|_| self.evaluates);
                            if let Some(n) = limit {
                                all.truncate((*n).max(0) as usize);
                            }
                            self.buffer = Some(all);
                        }
                    }
                    return Work::NeedTime;
                }
                let next = self.buffer.as_ref().and_then(|b| b.get(self.pos).copied());
                self.pos += 1;
                next.map_or(Work::Eof, Work::Advanced)
            }
            Node::TextMatch { search, .. } => match self.inputs[0].work(env) {
                Work::Advanced(row) if !env.text_matches(row, &search.argument) => {
                    bump(&mut self.extra, "docsRejected");
                    Work::NeedTime
                }
                other => other,
            },
            // `TextOrStage`: a work to begin, one for each work of each scan
            // in turn, then one per document (measured 8.2.11, 2026-12-29).
            Node::TextOr(_) => {
                if let Some(ready) = &self.buffer {
                    let next = ready.get(self.count as usize).copied();
                    self.count += 1;
                    return next.map_or(Work::Eof, Work::Advanced);
                }
                if !std::mem::replace(&mut self.begun, true) {
                    return Work::NeedTime;
                }
                match self.inputs.get_mut(self.pos).map(|i| i.work(env)) {
                    Some(Work::Advanced(row)) => {
                        if self.seen.insert(row) {
                            self.docs += 1;
                            self.pending.push(row);
                        }
                    }
                    Some(Work::NeedTime) => {}
                    Some(Work::Eof) | None => {
                        self.pos += 1;
                        if self.pos >= self.inputs.len() {
                            let met = std::mem::take(&mut self.pending);
                            self.buffer = Some(env.text_or_order(met));
                        }
                    }
                }
                Work::NeedTime
            }
            Node::Or(_) => {
                if self.pos >= self.inputs.len() {
                    return Work::Eof;
                }
                match self.inputs[self.pos].work(env) {
                    // mongod's OR tests every result for a duplicate.
                    Work::Advanced(row) => {
                        bump(&mut self.extra, "dupsTested");
                        if self.seen.insert(row) {
                            if self.inputs[self.pos].holds(row) {
                                self.held.insert(row);
                            }
                            Work::Advanced(row)
                        } else {
                            bump(&mut self.extra, "dupsDropped");
                            Work::NeedTime
                        }
                    }
                    Work::Eof => {
                        self.pos += 1;
                        if self.pos < self.inputs.len() {
                            Work::NeedTime
                        } else {
                            Work::Eof
                        }
                    }
                    other => other,
                }
            }
            // `AndSortedStage::doWork`: the first child names a target; each
            // other child is worked until it reaches it. One that passes it
            // names a new target, and the old target's child failed.
            Node::AndSorted(_) => {
                let Some((node, target)) = self.target else {
                    return match self.inputs[0].work(env) {
                        Work::Advanced(row) => {
                            self.target = Some((0, row));
                            self.queue = Some((1..self.inputs.len()).collect());
                            Work::NeedTime
                        }
                        other => other,
                    };
                };
                let mut queue = self.queue.take().unwrap_or_default();
                let Some(&child) = queue.front() else {
                    self.target = None;
                    return Work::Advanced(target);
                };
                let out = match self.inputs[child].work(env) {
                    Work::Advanced(row) if row == target => {
                        queue.pop_front();
                        if queue.is_empty() {
                            self.target = None;
                            Work::Advanced(target)
                        } else {
                            Work::NeedTime
                        }
                    }
                    Work::Advanced(row) if row > target => {
                        let key = format!("failedAnd_{node}");
                        let n = self
                            .extra
                            .get(&key)
                            .and_then(crate::util::as_i64)
                            .unwrap_or(0);
                        self.extra.insert(key, num(n + 1));
                        self.target = Some((child, row));
                        queue = (0..self.inputs.len()).filter(|&c| c != child).collect();
                        Work::NeedTime
                    }
                    Work::Advanced(_) | Work::NeedTime => Work::NeedTime,
                    Work::Eof => Work::Eof,
                };
                self.queue = Some(queue);
                out
            }
            // `MergeSortStage::doWork`: a child with no head is worked; else
            // the least head is handed over and its child goes to the back
            // of the line.
            Node::SortMerge { pattern, dedup, .. } => {
                let mut queue = self
                    .queue
                    .take()
                    .unwrap_or_else(|| (0..self.inputs.len()).collect());
                let out = if queue.is_empty() && self.heads.is_empty() {
                    Work::Eof
                } else if let Some(&child) = queue.front() {
                    match self.inputs[child].work(env) {
                        Work::Advanced(row) => {
                            if *dedup {
                                bump(&mut self.extra, "dupsTested");
                            }
                            if self.seen.insert(row) {
                                if self.inputs[child].holds(row) {
                                    self.held.insert(row);
                                }
                                queue.pop_front();
                                self.heads.push(merge_head(pattern, env, row, child));
                            } else if *dedup {
                                bump(&mut self.extra, "dupsDropped");
                            }
                        }
                        Work::Eof => {
                            queue.pop_front();
                        }
                        Work::NeedTime => {}
                    }
                    Work::NeedTime
                } else {
                    match self.heads.pop() {
                        Some(top) => {
                            queue.push_back(top.child);
                            Work::Advanced(top.row)
                        }
                        None => Work::Eof,
                    }
                };
                self.queue = Some(queue);
                out
            }
            _ => Work::Eof,
        }
    }

    /// The keys the stage has examined. A COUNT_SCAN counts the work that
    /// finds its end as one (RM-356), an IDHACK the key of its document.
    fn keys(&self) -> i64 {
        match (self.node, &self.scan) {
            (Node::CountScan(_), Some(scan)) => scan.keys() + i64::from(self.ended),
            (_, Some(scan)) => scan.keys(),
            (Node::IdHack(_), None) => self.docs,
            _ => 0,
        }
    }

    /// The keys and documents the stage and its inputs have read.
    fn reads(&self) -> i64 {
        let keys = self.keys();
        let docs = match self.node {
            Node::DistinctScan(_, _, true) => self.returned,
            _ => self.docs,
        };
        keys + docs + self.inputs.iter().map(Stage::reads).sum::<i64>()
    }

    /// What the stage and those under it counted, shaped as the plan.
    fn stats(&self) -> Stats {
        let mut extra = self.extra.clone();
        if matches!(self.node, Node::Sort { .. }) && !extra.contains_key("totalDataSizeSorted") {
            extra.insert("totalDataSizeSorted", 0_i32);
        }
        fixed_extra(self.node, &mut extra);
        // mongod marks the stage that failed and every stage over it.
        if self.failure().is_some() {
            extra.insert("failed", true);
        }
        let keys = self.keys();
        let docs = super::exec::fetched(self.node, self.returned, &mut extra).unwrap_or(self.docs);
        let (seeks, dups_tested, dups_dropped) =
            self.scan.as_ref().map_or((0, 0, 0), Scan::seek_counts);
        Stats {
            n_returned: self.returned,
            keys,
            docs,
            extra,
            children: self.inputs.iter().map(Stage::stats).collect(),
            work: Some(WorkCounts {
                works: self.works,
                advanced: self.returned,
                need_time: self.need_time,
                need_yield: 0,
                eof: self.is_eof(),
                seeks,
                dups_tested,
                dups_dropped,
                // mongod yields during a trial only when 10 ms have passed
                // (measured 8.2.11: none in 6,000 calls into three plans),
                // which a count cannot say: none here.
                saved: 0,
                restored: 0,
                millis: 0,
            }),
        }
    }
}

/// Whether the plan holds a stage of the kind `pick` names.
fn holds(node: &Node, pick: &dyn Fn(&Node) -> bool) -> bool {
    if pick(node) {
        return true;
    }
    match node {
        Node::Fetch { input, .. }
        | Node::Sort { input, .. }
        | Node::TextMatch { input, .. }
        | Node::Projection { input, .. }
        | Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::ReturnKey(input)
        | Node::SortKeyGenerator(input)
        | Node::Subplan(input) => holds(input, pick),
        Node::Or(inputs)
        | Node::TextOr(inputs)
        | Node::AndSorted(inputs)
        | Node::SortMerge { inputs, .. } => inputs.iter().any(|n| holds(n, pick)),
        _ => false,
    }
}

/// What mongod's trial of several plans found.
pub(crate) struct Outcome {
    /// Each plan's score, in the order the plans were given, the
    /// tie-breaking bonuses included (`$planCacheStats`'
    /// `candidatePlanScores`).
    pub scores: Vec<f64>,
    /// The same before the bonuses (`explain`'s `score`).
    pub base_scores: Vec<f64>,
    /// What each plan's stages counted during the trial.
    pub stats: Vec<Stats>,
    /// The plans best first (`PlanRankingDecision::candidateOrder`).
    pub order: Vec<usize>,
    /// The rounds of work the trial ran: each plan's `works`.
    pub works: i64,
    /// Why the trial ended, for `metrics.query.multiPlanner`.
    pub stopped: super::multi_planner::Stopped,
}

/// `kBonusEpsilon`.
const BONUS: f64 = 1e-4;

/// The most rounds a trial runs over a collection of `total` documents
/// (`trial_period::getTrialPeriodMaxWorks`): `internalQueryPlanEvaluationWorks`
/// (10,000), or `internalQueryPlanEvaluationCollFraction` (0.3) of the
/// collection when that is more.
pub(crate) fn max_works(total: usize) -> i64 {
    10_000i64.max((total as f64 * 0.3) as i64)
}

/// Each plan's score after mongod's trial over `env` (`pickBestPlan` in
/// `plan_ranker_util.h`), with what its stages counted during the trial.
/// `need`: the documents a plan hands over to end the trial; `total`: the
/// documents the collection holds, which set the trial's length. `None`: a
/// plan holds a stage this does not step. `group`: the plans read for a
/// `$group` an aggregate answers from a DISTINCT_SCAN, whose DISTINCT_SCAN
/// plans gain mongod's `groupByDistinctBonus`.
pub(crate) fn run(
    plans: &[Node],
    env: &Env,
    need: i64,
    total: usize,
    group: bool,
) -> Option<Outcome> {
    // An index's entries, built once for every scan of it.
    let mut cache = Entries::new();
    let mut stages: Vec<Stage> = plans
        .iter()
        .map(|p| Stage::new(p, env, &mut cache))
        .collect::<Option<_>>()?;
    let max_works = max_works(total);
    let mut works = 0i64;
    // Every plan works once a round, the round a plan ends the trial
    // included; each plan that ends it is counted
    // (`MultiPlanStage::workAllPlans`).
    let mut stopped = super::multi_planner::Stopped {
        works_limit: true,
        ..Default::default()
    };
    while works < max_works {
        works += 1;
        let mut round = super::multi_planner::Stopped::default();
        for stage in stages.iter_mut() {
            let work = stage.work(env);
            // A plan that fails ends the trial (`plan::Failure`).
            if env.has_failed() {
                break;
            }
            match work {
                Work::Advanced(_) if stage.returned >= need => round.results_limit += 1,
                Work::Eof => round.eof += 1,
                Work::Advanced(_) | Work::NeedTime => {}
            }
        }
        if env.has_failed() || round.results_limit + round.eof > 0 {
            stopped = round;
            break;
        }
    }
    let mut scores: Vec<f64> = plans
        .iter()
        .zip(&stages)
        .map(|(plan, stage)| {
            // The tie-breakers' epsilon is set by the plan's advances
            // (`PlanScorer::calculateScore`): 1e-4 for any trial that ends
            // at 101 documents or fewer.
            let advances = stage.returned.max(1) as f64;
            let epsilon = (1.0 / (10.0 * advances)).min(BONUS);
            let bonus = |absent: bool| if absent { epsilon } else { 0.0 };
            // A stage that fetches (`SpecificStats::doesFetch`): a FETCH, or a
            // DISTINCT_SCAN that reads each key's document.
            let no_fetch = bonus(!holds(plan, &|n| {
                matches!(n, Node::Fetch { .. } | Node::DistinctScan(_, _, true))
            }));
            let no_sort = bonus(!holds(plan, &|n| matches!(n, Node::Sort { .. })));
            let no_ixisect = bonus(!holds(plan, &|n| matches!(n, Node::AndSorted(_))));
            // Summed in mongod's order, which its doubles' last digit shows.
            let tie_breakers = no_fetch + no_sort + no_ixisect;
            let productivity = stage.returned as f64 / stage.works.max(1) as f64;
            let mut score = 1.0 + productivity + tie_breakers;
            // A DISTINCT_SCAN read for a `$group` counts each advance as
            // five an index scan's, up to the works it took
            // (`groupByDistinctBonus`, `plan_ranker.h`, 8.2).
            if group && holds(plan, &|n| matches!(n, Node::DistinctScan(..))) {
                score += (1.0 - productivity).min(productivity * 4.0);
            }
            if stage.is_eof() {
                score += 1.0;
            }
            score
        })
        .collect();
    let stats: Vec<Stats> = stages.iter().map(Stage::stats).collect();
    let base_scores = scores.clone();
    let mut order: Vec<usize> = (0..plans.len()).collect();
    order.sort_by(|a, b| scores[*b].total_cmp(&scores[*a]));
    tie_breaking_bonuses(plans, &stats, &mut scores, &order);
    order.sort_by(|a, b| scores[*b].total_cmp(&scores[*a]));
    Some(Outcome {
        scores,
        base_scores,
        stats,
        order,
        works,
        stopped,
    })
}

/// `addTieBreakingHeuristicsBonuses`: when the best scores tie exactly,
/// the tied plans that examined the fewest documents gain `1e-4`, those
/// whose index bounds win the index prefix heuristic `2e-4`, and a
/// DISTINCT_SCAN `1e-4`.
fn tie_breaking_bonuses(plans: &[Node], stats: &[Stats], scores: &mut [f64], order: &[usize]) {
    let top = scores[order[0]];
    let tied: Vec<usize> = order
        .iter()
        .copied()
        .take_while(|&i| scores[i] == top)
        .collect();
    if tied.len() < 2 {
        return;
    }
    // Per plan: the docs-examined, index-prefix and distinct-scan bonuses,
    // summed in that order (`TieBreakingScores::getTotalBonus`).
    let mut bonus = vec![(0.0, 0.0, 0.0); plans.len()];
    let docs: Vec<i64> = tied.iter().map(|&i| stats[i].totals().1).collect();
    let fewest = docs.iter().copied().min().unwrap_or(0);
    for (&i, &d) in tied.iter().zip(&docs) {
        if d == fewest {
            bonus[i].0 = BONUS;
        }
    }
    let solutions: Vec<&Node> = tied.iter().map(|&i| &plans[i]).collect();
    for winner in index_prefix_winners(&solutions) {
        bonus[tied[winner]].1 += 2.0 * BONUS;
    }
    for &i in &tied {
        if holds(&plans[i], &|n| matches!(n, Node::DistinctScan(..))) {
            bonus[i].2 += BONUS;
        }
    }
    for &i in &tied {
        let (docs, prefix, distinct) = bonus[i];
        scores[i] += docs + prefix + distinct;
    }
}

/// A plan stage's type and children, as `areNodesCompatible` compares them.
fn kind_and_children(node: &Node) -> (String, Vec<&Node>) {
    let kind = match node {
        Node::Sort {
            on_keys,
            keeps_metadata,
            ..
        } => {
            if *on_keys || *keeps_metadata {
                "SORT_DEFAULT".to_string()
            } else {
                "SORT_SIMPLE".to_string()
            }
        }
        Node::Projection { name, .. } => name.to_string(),
        other => other
            .to_doc(None)
            .get_str("stage")
            .unwrap_or("")
            .to_string(),
    };
    let children: Vec<&Node> = match node {
        Node::Fetch { input, .. }
        | Node::Sort { input, .. }
        | Node::TextMatch { input, .. }
        | Node::Projection { input, .. }
        | Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::ReturnKey(input)
        | Node::SortKeyGenerator(input)
        | Node::Subplan(input)
        | Node::Count(input)
        | Node::Update(input)
        | Node::Delete { input, .. } => vec![input],
        Node::Or(inputs)
        | Node::TextOr(inputs)
        | Node::AndSorted(inputs)
        | Node::SortMerge { inputs, .. } => inputs.iter().collect(),
        _ => vec![],
    };
    (kind, children)
}

/// `isLowerBound`: a value that opens its type's range.
fn lower_bound(v: &bson::Bson, incl: bool) -> bool {
    use bson::Bson;
    match v {
        Bson::Double(d) => (d.is_infinite() || d.is_nan()) && incl,
        Bson::Int32(_) | Bson::Int64(_) => false,
        Bson::Decimal128(d) => {
            let s = d.to_string();
            (s.contains("Infinity") || s.contains("NaN")) && incl
        }
        Bson::String(s) => s.is_empty() && incl,
        Bson::DateTime(d) => d.timestamp_millis() == i64::MIN && incl,
        Bson::Timestamp(t) => t.time == 0 && t.increment == 0 && incl,
        Bson::ObjectId(o) => o.bytes() == [0u8; 12] && incl,
        Bson::Document(d) => d.is_empty() && incl,
        Bson::Array(a) => a.is_empty() && incl,
        _ => true,
    }
}

/// `isUpperBound`: a value that closes its type's range.
fn upper_bound(v: &bson::Bson, incl: bool) -> bool {
    use bson::Bson;
    match v {
        Bson::Double(d) => d.is_infinite() && incl,
        Bson::Int32(_) | Bson::Int64(_) => false,
        Bson::Decimal128(d) => d.to_string().contains("Infinity") && incl,
        Bson::String(_) => false,
        Bson::DateTime(d) => d.timestamp_millis() == i64::MAX && incl,
        Bson::Timestamp(t) => t.time == u32::MAX && t.increment == u32::MAX && incl,
        Bson::ObjectId(o) => o.bytes() == [0xffu8; 12] && incl,
        Bson::Document(d) => d.is_empty() && !incl,
        Bson::Array(a) => a.is_empty() && !incl,
        Bson::Binary(b) => b.bytes.is_empty() && !incl,
        _ => true,
    }
}

/// `isClosedInterval`, the interval held low to high: both ends of one
/// BSON type, neither the edge of that type's range. A point is closed.
fn closed(i: &Interval) -> bool {
    if std::mem::discriminant(&i.lo) != std::mem::discriminant(&i.hi) {
        return false;
    }
    if i.is_point() {
        return true;
    }
    !lower_bound(&i.lo, i.lo_incl) && !upper_bound(&i.hi, i.hi_incl)
}

/// `getIndexBoundsScore`: the longest prefix of single points, of points,
/// of closed intervals, of any bounds, then the shorter key, packed.
///
/// A wildcard entry's `$_path` is skipped, as not part of the actual key,
/// but still counts in the key's length (`getIndexBoundsScore`).
fn bounds_score(bounds: &[Vec<Interval>], wildcard: bool) -> u64 {
    let (mut single, mut points, mut closed_prefix, mut length) = (0u64, 0u64, 0u64, 0u64);
    for field in bounds.iter().skip(usize::from(wildcard)) {
        if matches!(field.as_slice(), [one] if one.is_all()) {
            break;
        }
        if length == single && matches!(field.as_slice(), [one] if one.is_point()) {
            single += 1;
        }
        if length == points && field.iter().all(Interval::is_point) {
            points += 1;
        }
        if length == closed_prefix && field.iter().all(closed) {
            closed_prefix += 1;
        }
        length += 1;
    }
    (single << 52)
        | (points << 40)
        | (closed_prefix << 28)
        | (length << 16)
        | (u64::from(u16::MAX) - bounds.len() as u64)
}

/// `applyIndexPrefixHeuristic`: walking the tied plans side by side (they
/// must have one shape, or none wins), each set of index scans in the same
/// place gives a point to the best bounds; the plans with the most points
/// win.
fn index_prefix_winners(solutions: &[&Node]) -> Vec<usize> {
    let mut points = vec![0usize; solutions.len()];
    let mut stack: Vec<Vec<&Node>> = vec![solutions.to_vec()];
    while let Some(top) = stack.pop() {
        let shapes: Vec<(String, Vec<&Node>)> = top.iter().map(|n| kind_and_children(n)).collect();
        if shapes
            .windows(2)
            .any(|w| w[0].0 != w[1].0 || w[0].1.len() != w[1].1.len())
        {
            return Vec::new();
        }
        for child in 0..shapes[0].1.len() {
            stack.push(shapes.iter().map(|(_, c)| c[child]).collect());
        }
        let bounds: Vec<(&[Vec<Interval>], bool)> = top
            .iter()
            .filter_map(|n| match n {
                Node::IxScan(ix) | Node::DistinctScan(ix, _, _) => {
                    Some((ix.bounds.as_slice(), ix.index.wildcard.is_some()))
                }
                _ => None,
            })
            .collect();
        if bounds.len() == top.len() {
            let scores: Vec<u64> = bounds.iter().map(|(b, w)| bounds_score(b, *w)).collect();
            let best = scores.iter().copied().max().unwrap_or(0);
            for (i, s) in scores.iter().enumerate() {
                if *s == best {
                    points[i] += 1;
                }
            }
        }
    }
    let best = points.iter().copied().max().unwrap_or(0);
    (0..solutions.len())
        .filter(|&i| points[i] == best)
        .collect()
}

/// mongod's `CachedPlanStage::pickBestPlan`: the cached plan is worked
/// until it hands over `need` documents or runs out, within `budget`
/// works. Whether it did, and the works it took; `None`: a stage this does
/// not step.
pub(crate) fn within(plan: &Node, env: &Env, need: i64, budget: i64) -> Option<(bool, i64)> {
    let mut cache = Entries::new();
    let mut stage = Stage::new(plan, env, &mut cache)?;
    for _ in 0..budget {
        let work = stage.work(env);
        if env.has_failed() {
            return Some((false, stage.works));
        }
        match work {
            Work::Advanced(_) if stage.returned >= need => return Some((true, stage.works)),
            Work::Eof => return Some((true, stage.works)),
            _ => {}
        }
    }
    Some((false, stage.works))
}

/// The cached plan as SBE runs it (`classic_runtime_planner_for_sbe`'s
/// `CachedPlanner`): worked until it hands over `need` documents or runs
/// out, and given up when the keys and documents it has read reach
/// `budget` first (measured 8.2.11, 2026-11-08: a plan cached at 200 reads
/// that runs out after 1,960 is kept, one that runs out after 2,000 is
/// replanned). Whether it finished, and the works it took; `None`: a stage
/// this does not step.
pub(crate) fn within_reads(plan: &Node, env: &Env, need: i64, budget: i64) -> Option<(bool, i64)> {
    let mut cache = Entries::new();
    let mut stage = Stage::new(plan, env, &mut cache)?;
    loop {
        let work = stage.work(env);
        if env.has_failed() || stage.reads() >= budget {
            return Some((false, stage.works));
        }
        match work {
            Work::Advanced(_) if stage.returned >= need => return Some((true, stage.works)),
            Work::Eof => return Some((true, stage.works)),
            _ => {}
        }
    }
}

/// The plan worked to its end, as mongod's executor works the winning plan
/// (the trial's works and the run's after it are one stage tree's): what
/// each stage counted. `None`: a stage this does not step.
///
/// `tried`: the works its trial took, 0 where it had none. The executor
/// does not see an end the plan came to in its trial: once it has drained
/// what the trial buffered, `MultiPlanStage::doWork` works the plan again,
/// and that work's EOF is the one that ends the run (RM-824).
pub(crate) fn worked_through(plan: &Node, env: &Env, tried: i64) -> Option<Stats> {
    let mut cache = Entries::new();
    let mut stage = Stage::new(plan, env, &mut cache)?;
    while !matches!(stage.work(env), Work::Eof) || stage.works <= tried {}
    Some(stage.stats())
}

/// [`worked_through`] with each computed projection evaluated on the
/// documents it returns, and an error of a filter's kept: where one fails on
/// a document, the stages' counts up to that document and the error, `(code,
/// message)`, as mongod's executor stops there (RM-898). `None`: nothing
/// failed, or a plan the trial does not step.
pub(crate) fn failed_through(plan: &Node, env: &Env, tried: i64) -> Option<(Stats, (i32, String))> {
    let failed = std::cell::RefCell::new(None);
    let env = &Env {
        failed: Some(&failed),
        ..*env
    };
    let run = |refuse: Option<usize>| {
        let mut cache = Entries::new();
        let mut stage = Stage::new(plan, env, &mut cache)?;
        stage.evaluate();
        if let Some(at) = refuse {
            stage.refuse_at(at);
        }
        while stage.failure().is_none()
            && (!matches!(stage.work(env), Work::Eof) || stage.works <= tried)
        {}
        Some(stage)
    };
    let mut stage = run(None)?;
    // A sort finds what it may not hold only once it has all its input here:
    // run again, it stops where that was met.
    if let (None, Some(at)) = (stage.failure(), stage.refused()) {
        stage = run(Some(at))?;
    }
    let failure = stage.failure()?.clone();
    Some((stage.stats(), failure))
}

/// [`worked_through`], stopped once the plan has returned `need`
/// documents: a `$cursor` whose batches end there asks it for no more.
/// Its trial's `tried` works came first, whatever it is asked for.
pub(crate) fn worked_until(plan: &Node, env: &Env, need: i64, tried: i64) -> Option<Stats> {
    let mut cache = Entries::new();
    let mut stage = Stage::new(plan, env, &mut cache)?;
    while stage.works < tried {
        stage.work(env);
    }
    while stage.returned < need && !matches!(stage.work(env), Work::Eof) {}
    Some(stage.stats())
}

/// The plan a command's stage reads. Where mongod tried several, its
/// `MultiPlanStage` stands between the two: it first hands over what the
/// winner returned in its trial, a document a work, and only then works the
/// winner again.
struct Source<'a> {
    stage: Stage<'a>,
    buffered: VecDeque<usize>,
}

impl Source<'_> {
    fn work(&mut self, env: &Env) -> Work {
        match self.buffered.pop_front() {
            Some(row) => Work::Advanced(row),
            None => self.stage.work(env),
        }
    }

    fn is_eof(&self) -> bool {
        self.buffered.is_empty() && self.stage.is_eof()
    }
}

/// A command's own stage, over the plan it reads.
struct Command<'a> {
    node: &'a Node,
    source: Source<'a>,
    /// The documents it counted, skipped, and updated or deleted.
    counted: i64,
    skipped: i64,
    wrote: i64,
    inserted: bool,
}

impl Command<'_> {
    /// `isEOF()` of the stage, which each asks before it works its input.
    /// A BATCHED_DELETE does not ask its input: it works it until that
    /// answers EOF.
    fn is_eof(&self, env: &Env) -> bool {
        match self.node {
            Node::Count(_) => (env.limit > 0 && self.counted >= env.limit) || self.source.is_eof(),
            Node::Delete { batched: true, .. } => false,
            _ => {
                let done = self.inserted || (!env.multi && self.wrote > 0) || self.source.is_eof();
                done && !self.inserts(env)
            }
        }
    }

    /// `UpsertStage`: the update has matched nothing and still inserts.
    fn inserts(&self, env: &Env) -> bool {
        matches!(self.node, Node::Update(_)) && env.upsert && self.wrote == 0 && !self.inserted
    }

    /// `doWork` of `CountStage`, `UpdateStage` and `UpsertStage`,
    /// `DeleteStage` and `BatchedDeleteStage`, as an explain runs them.
    fn work(&mut self, env: &Env) -> Work {
        if self.is_eof(env) {
            return Work::Eof;
        }
        let row = match self.source.work(env) {
            Work::Advanced(row) => row,
            Work::NeedTime => return Work::NeedTime,
            Work::Eof => {
                if self.inserts(env) {
                    self.inserted = true;
                    if env.upsert_returns {
                        // The inserted document, which is no row.
                        return Work::Advanced(env.docs.len());
                    }
                }
                return Work::Eof;
            }
        };
        match self.node {
            Node::Count(_) => {
                if self.skipped < env.skip {
                    self.skipped += 1;
                } else {
                    self.counted += 1;
                }
                Work::NeedTime
            }
            Node::Delete { batched: true, .. } => {
                self.wrote += 1;
                Work::NeedTime
            }
            _ => {
                self.wrote += 1;
                if env.returns {
                    Work::Advanced(row)
                } else if self.is_eof(env) {
                    Work::Eof
                } else {
                    Work::NeedTime
                }
            }
        }
    }

    fn extra(&self) -> Document {
        match self.node {
            Node::Count(_) => bson::doc! {
                "nCounted": num(self.counted),
                "nSkipped": num(self.skipped),
            },
            // An explain applies no update: each document it matched counts
            // as one it would modify.
            Node::Update(_) => bson::doc! {
                "nMatched": num(self.wrote),
                "nWouldModify": num(self.wrote),
                "nWouldUpsert": i32::from(self.inserted),
            },
            _ => bson::doc! { "nWouldDelete": num(self.wrote) },
        }
    }
}

/// A `count`'s, an update's or a delete's plan run to its end, its own stage
/// and any projection over it included: what each stage counted (measured
/// 8.2.11, 2026-12-01, RM-917). `tried`: the works its read's trial took, 0
/// where it had none. `None`: another plan, or a stage this does not step.
pub(crate) fn commanded(plan: &Node, env: &Env, tried: i64) -> Option<Stats> {
    let input = match plan {
        Node::Projection { input, .. } => {
            let inner = commanded(input, env, tried)?;
            return Some(Stats {
                n_returned: inner.n_returned,
                work: inner.work,
                children: vec![inner],
                ..Stats::default()
            });
        }
        Node::Count(input) | Node::Update(input) | Node::Delete { input, .. } => input,
        _ => return None,
    };
    let mut cache = Entries::new();
    let mut stage = Stage::new(input, env, &mut cache)?;
    let mut buffered = VecDeque::new();
    while stage.works < tried {
        if let Work::Advanced(row) = stage.work(env) {
            buffered.push_back(row);
        }
    }
    let mut command = Command {
        node: plan,
        source: Source { stage, buffered },
        counted: 0,
        skipped: 0,
        wrote: 0,
        inserted: false,
    };
    let mut work = WorkCounts {
        eof: true,
        ..WorkCounts::default()
    };
    loop {
        work.works += 1;
        match command.work(env) {
            Work::Advanced(_) => work.advanced += 1,
            Work::NeedTime => work.need_time += 1,
            Work::Eof => break,
        }
    }
    let mut read = command.source.stage.stats();
    // A write saves its input before each document it writes and restores
    // it after; a BATCHED_DELETE's explain commits no batch, and an UPDATE
    // over an IDHACK does not restore it.
    if !matches!(plan, Node::Count(_) | Node::Delete { batched: true, .. }) {
        let point = matches!((plan, input.as_ref()), (Node::Update(_), Node::IdHack(_)));
        super::stream::yielded(
            &mut read,
            super::stream::Yields {
                saved: command.wrote,
                restored: if point { 0 } else { command.wrote },
            },
        );
    }
    Some(Stats {
        n_returned: work.advanced,
        extra: command.extra(),
        children: vec![read],
        work: Some(work),
        ..Stats::default()
    })
}

/// A `count`'s stage over a read that ran as `read`, `n` documents long.
pub(crate) fn count_over(read: Stats, n: i64, skip: i64, limit: i64) -> Stats {
    let below = read.work.unwrap_or_default();
    // A count that has its limit is worked once more to end.
    let full = limit > 0 && n >= skip + limit;
    let works = below.works + i64::from(full);
    let mut counted = (n - skip).max(0);
    if limit > 0 {
        counted = counted.min(limit);
    }
    let mut extra = Document::new();
    extra.insert("nCounted", num(counted));
    extra.insert("nSkipped", num(skip.min(n)));
    Stats {
        extra,
        children: vec![read],
        work: Some(WorkCounts {
            works,
            need_time: works - 1,
            eof: true,
            ..WorkCounts::default()
        }),
        ..Stats::default()
    }
}

/// Adds one to the count `key` in `extra`.
pub(crate) fn bump(extra: &mut Document, key: &str) {
    let n = extra.get(key).and_then(crate::util::as_i64).unwrap_or(0);
    extra.insert(key, num(n + 1));
}
