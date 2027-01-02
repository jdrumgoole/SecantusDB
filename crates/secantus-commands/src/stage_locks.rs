//! The locks the reads of other collections take (`$lookup`,
//! `$graphLookup`, `$unionWith`), charged to the results they are made for.
//!
//! mongod pulls a document at a time through the stages behind its cursor
//! stage, so a batch takes the locks of the reads its own results needed and
//! a `getMore` those of its own (measured 8.2.11, 2027-01-02: 20 documents
//! through a classic `$lookup` in batches of 5 take 12, 10, 10 and 10). This
//! server runs such a pipeline whole: what each of its results took is kept
//! here, and taken as the cursor returns them.

use crate::agg_stream::{absorbs_unwind, stage_name};
use crate::explain::shape::WINDOW_SORT;
use bson::{doc, Bson, Document};
use std::cell::{Cell, RefCell};

/// The locks taken for each result, as it is asked for, and for the end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Each {
    at: Vec<usize>,
    end: usize,
    /// What the joins just run took, each lock by the joined document it was
    /// taken for, while an `$unwind` behind them may pull those one by one.
    rows: Option<Vec<Vec<usize>>>,
    pulled: usize,
}

impl Each {
    pub(crate) fn new(docs: usize) -> Self {
        Each {
            at: vec![0; docs],
            ..Each::default()
        }
    }

    /// Each lock, by the result it is taken for.
    pub(crate) fn places(&self) -> impl Iterator<Item = usize> + '_ {
        let counts = self.at.iter().chain(std::iter::once(&self.end));
        (1..)
            .zip(counts)
            .flat_map(|(at, n)| std::iter::repeat_n(at, *n))
    }

    /// The results are asked for `n` more times: the locks that takes.
    pub(crate) fn pull(&mut self, n: usize) -> usize {
        let from = self.pulled.min(self.at.len());
        let to = (self.pulled + n).min(self.at.len());
        let mut locks = self.at[from..to].iter().sum();
        self.pulled += n;
        if self.pulled > self.at.len() {
            locks += std::mem::take(&mut self.end);
        }
        locks
    }

    /// Whether a later pull takes a lock.
    pub(crate) fn is_over(&self) -> bool {
        self.end == 0
            && self.at[self.pulled.min(self.at.len())..]
                .iter()
                .all(|n| *n == 0)
    }

    /// A join took `docs` for each of its documents.
    pub(crate) fn joined(&mut self, docs: Vec<Vec<usize>>) {
        for (at, took) in self.at.iter_mut().zip(&docs) {
            *at += took.len();
        }
        self.rows = Some(docs);
    }

    /// A union took `locks` once it had passed on all it was given, each by
    /// the document of its own it was taken for, and left `out` documents.
    pub(crate) fn united(&mut self, locks: &[usize], out: usize) {
        self.rows = None;
        let given = self.at.len();
        if out > given {
            // The end of what it was given is found by its first.
            self.at.push(std::mem::take(&mut self.end));
        }
        self.at.resize(out.max(given), 0);
        for at in locks {
            *self.at.get_mut(given + at - 1).unwrap_or(&mut self.end) += 1;
        }
    }

    /// A stage that waits for its whole input left `out` documents.
    pub(crate) fn waited(&mut self, out: usize) {
        self.rows = None;
        let all = self.at.iter().sum::<usize>() + std::mem::take(&mut self.end);
        self.at = vec![0; out];
        match self.at.first_mut() {
            Some(first) => *first = all,
            None => self.end = all,
        }
    }

    /// `stages`, from `base` of the command's pipeline, left `out`
    /// documents. `unwound`: how many the `$unwind` they begin with made of
    /// each of its documents.
    pub(crate) fn through(
        &mut self,
        stages: &[Bson],
        (base, order): (usize, &Order),
        unwound: Option<Vec<usize>>,
        out: usize,
    ) {
        if self.at.iter().all(|n| *n == 0) && self.end == 0 {
            *self = Each::new(out);
            return;
        }
        let rows = self.rows.take();
        for (i, stage) in stages.iter().enumerate() {
            let name = stage_name(stage);
            let count = || {
                let n = stage.as_document()?.values().next()?;
                usize::try_from(crate::util::as_i64(n)?).ok()
            };
            match (name, count()) {
                ("$unwind", _) if i == 0 && unwound.is_some() => {
                    self.unwind(rows.as_deref(), unwound.as_deref().unwrap_or_default());
                }
                ("$limit", Some(n)) => {
                    if self.at.len() >= n {
                        self.at.truncate(n);
                        self.end = 0;
                    }
                }
                ("$skip", Some(n)) => {
                    let skipped = self.at.drain(..n.min(self.at.len())).sum::<usize>();
                    *self.at.first_mut().unwrap_or(&mut self.end) += skipped;
                }
                _ if passes_each_on(name) => {}
                _ if order.taken_in.contains(&(base + i)) => {}
                _ if order.sorting.contains(&(base + i)) => {
                    self.waited(self.at.len().max(1));
                }
                _ => match secantus_core::memlimit::stage_reads(base + i) {
                    Some(reads) => self.read_ahead(&reads),
                    None => self.waited(self.at.len().max(1)),
                },
            }
        }
        self.fit(out);
    }

    /// A stage that had read `reads[i]` documents when it gave its `i`th.
    fn read_ahead(&mut self, reads: &[usize]) {
        let mut before = std::mem::take(self);
        let mut asked = 0;
        for &read in reads {
            self.at.push(before.pull(read.saturating_sub(asked)));
            asked = asked.max(read);
        }
        self.end = before.pull(before.at.len() + 1);
    }

    fn unwind(&mut self, rows: Option<&[Vec<usize>]>, made: &[usize]) {
        let before = std::mem::take(self);
        let mut waiting = 0;
        for (i, (locks, n)) in before.at.iter().zip(made).enumerate() {
            let took = rows.and_then(|r| r.get(i)).map_or(&[][..], Vec::as_slice);
            waiting += locks - took.len();
            for row in 1..=*n {
                waiting += took.iter().filter(|at| **at == row).count();
                self.at.push(std::mem::take(&mut waiting));
            }
            waiting += took.iter().filter(|at| **at > *n).count();
        }
        self.end = before.end + waiting;
    }

    fn fit(&mut self, out: usize) {
        if self.at.len() > out {
            self.end += self.at.drain(out..).sum::<usize>();
        } else if self.at.len() < out {
            self.at.push(std::mem::take(&mut self.end));
            self.at.resize(out, 0);
        }
    }
}

/// Which stages of a pipeline sort what they are given, by their places: a
/// window, or a `$densify`, sorts unless the query or a stage ahead left its
/// documents in its order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Order {
    /// The windows with a `$sort` of their own.
    sorting: Vec<usize>,
    /// The `$sort`s mongod took into one ahead.
    taken_in: Vec<usize>,
}

impl Order {
    /// Whether a stage of `pipeline` has an order to look for.
    pub(crate) fn matters(pipeline: &[Bson]) -> bool {
        pipeline.iter().any(|s| fills_in_order(s).is_some())
    }

    /// The order of `pipeline`, whose stages mongod lists as `listed`.
    pub(crate) fn of(listed: &[Bson], pipeline: &[Bson]) -> Self {
        let mut order = Self::default();
        let skips_none = |s: &&Bson| {
            stage_name(s) == "$skip"
                && s.as_document()
                    .and_then(|d| crate::util::as_i64(d.get("$skip")?))
                    == Some(0)
        };
        let sorts = |s: &Bson| matches!(stage_name(s), "$sort" | WINDOW_SORT);
        for kind in [Fills::Window, Fills::Densify] {
            let places = |stages: &[Bson]| -> Vec<usize> {
                (0..stages.len())
                    .rev()
                    .filter(|i| fills_in_order(&stages[*i]) == Some(kind))
                    .collect()
            };
            for (at, there) in places(pipeline).into_iter().zip(places(listed)) {
                let ahead = listed[..there]
                    .iter()
                    .rev()
                    .take_while(|s| fills_in_order(s).is_none())
                    .any(|s| stage_name(s) == WINDOW_SORT);
                if kind == Fills::Window && ahead {
                    order.sorting.push(at);
                }
                let next = |stages: &[Bson], at: usize| {
                    let behind = &stages[at + 1..];
                    let skips = behind.iter().take_while(skips_none).count();
                    behind
                        .get(skips)
                        .is_some_and(sorts)
                        .then_some(at + 1 + skips)
                };
                if let (Some(sort), None) = (next(pipeline, at), next(listed, there)) {
                    order.taken_in.push(sort);
                }
            }
        }
        order
    }

    /// The `stages` from `base` on as the cursor stage is read through them: a
    /// window that sorts takes all it is given first, and a `$sort` taken in
    /// is not there. `reads` is what each had read.
    pub(crate) fn apply(
        &self,
        stages: &mut [Bson],
        base: usize,
        reads: &mut std::collections::BTreeMap<usize, Vec<usize>>,
    ) {
        for (i, stage) in stages.iter_mut().enumerate() {
            if self.sorting.contains(&(base + i)) {
                *stage = Bson::Document(doc! { "$sort": { "_id": 1 } });
                reads.remove(&i);
            } else if self.taken_in.contains(&(base + i)) {
                *stage =
                    Bson::Document(doc! { secantus_core::aggregate::INHIBIT_OPTIMIZATION: {} });
                reads.remove(&i);
            }
        }
    }
}

/// The stages that take their documents in an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fills {
    Window,
    Densify,
}

fn fills_in_order(stage: &Bson) -> Option<Fills> {
    match stage_name(stage) {
        "$setWindowFields" | "$_internalSetWindowFields" => Some(Fills::Window),
        "$densify" | crate::fills::INTERNAL_DENSIFY => Some(Fills::Densify),
        _ => None,
    }
}

thread_local! {
    /// The order of the pipeline the next run has.
    static ORDER: RefCell<Order> = const {
        RefCell::new(Order { sorting: Vec::new(), taken_in: Vec::new() })
    };
}

pub(crate) fn set_order(order: Order) {
    ORDER.with(|o| *o.borrow_mut() = order);
}

pub(crate) fn take_order() -> Order {
    ORDER.with(|o| std::mem::take(&mut *o.borrow_mut()))
}

/// Whether the stage gives one document for each it takes, as it takes it.
fn passes_each_on(name: &str) -> bool {
    matches!(
        name,
        "$project"
            | "$addFields"
            | "$set"
            | "$unset"
            | "$replaceRoot"
            | "$replaceWith"
            | secantus_core::aggregate::INHIBIT_OPTIMIZATION
            | secantus_core::sbe::ENGINE_STAGE
    )
}

/// How many documents the `$unwind` at `at` of `pipeline` makes of each of
/// `docs`, where the `$lookup` ahead of it takes it in.
pub(crate) fn unwound(pipeline: &[Bson], at: usize, docs: &[Document]) -> Option<Vec<usize>> {
    let spec = pipeline.get(at)?.as_document()?.get("$unwind")?;
    if at == 0 || !absorbs_unwind(pipeline, at - 1) {
        return None;
    }
    let (path, keeps) = match spec {
        Bson::String(path) => (path.as_str(), false),
        Bson::Document(d) => (
            d.get_str("path").ok()?,
            d.get_bool("preserveNullAndEmptyArrays").unwrap_or(false),
        ),
        _ => return None,
    };
    let parts: Vec<&str> = path.strip_prefix('$')?.split('.').collect();
    let made = |doc: &Document| {
        let (last, ahead) = parts.split_last()?;
        let mut holder = doc;
        for part in ahead {
            holder = holder.get_document(part).ok()?;
        }
        holder.get_array(last).ok().map(Vec::len)
    };
    Some(
        docs.iter()
            .map(|d| made(d).unwrap_or(0).max(usize::from(keeps)))
            .collect(),
    )
}

/// What the locks a stage takes are kept for, rather than taken.
#[derive(Default)]
pub(crate) struct Kept {
    /// The stage whose documents they are kept by is running.
    claimed: bool,
    waiting: usize,
    docs: Vec<Vec<usize>>,
}

thread_local! {
    static KEPT: RefCell<Option<Kept>> = const { RefCell::new(None) };
    /// What each result of the command's own pipeline took, while it is to
    /// be kept.
    static RESULTS: RefCell<Option<Each>> = const { RefCell::new(None) };
    /// The operation is a cursor's first `getMore`, whose own lock its
    /// pipeline's first buffer is loaded under.
    static FIRST: Cell<bool> = const { Cell::new(false) };
    /// That lock is still to be used.
    static HELD: Cell<bool> = const { Cell::new(false) };
}

/// Keep what each result of the next run of the command's pipeline takes.
pub(crate) fn keep_results() {
    RESULTS.with(|r| *r.borrow_mut() = Some(Each::default()));
}

pub(crate) fn set_results(results: Option<Each>) {
    RESULTS.with(|r| *r.borrow_mut() = results);
}

pub(crate) fn take_results() -> Option<Each> {
    RESULTS.with(|r| r.borrow_mut().take())
}

/// While alive, the locks taken on this thread are kept for its stage, and
/// those of the stage around it wait.
pub(crate) struct Keeping(Option<Kept>);

pub(crate) fn keep() -> Keeping {
    Keeping(KEPT.with(|k| k.borrow_mut().replace(Kept::default())))
}

impl Keeping {
    /// The locks by the stage's documents.
    pub(crate) fn by_document(self) -> Vec<Vec<usize>> {
        KEPT.with(|k| k.borrow_mut().take())
            .map(|k| k.docs)
            .unwrap_or_default()
    }

    /// The locks of a stage that reads once.
    pub(crate) fn all(self) -> Vec<usize> {
        let kept = KEPT.with(|k| k.borrow_mut().take()).unwrap_or_default();
        let mut took = vec![1; kept.waiting];
        took.extend(kept.docs.into_iter().flatten());
        took
    }
}

impl Drop for Keeping {
    fn drop(&mut self) {
        KEPT.with(|k| *k.borrow_mut() = self.0.take());
    }
}

/// The documents of a join: the command's own stage keeps its locks by them.
pub(crate) struct Joining(bool);

pub(crate) fn joining() -> Joining {
    Joining(KEPT.with(|k| {
        k.borrow_mut()
            .as_mut()
            .is_some_and(|k| !std::mem::replace(&mut k.claimed, true))
    }))
}

impl Joining {
    /// One document is joined. `read`: the locks its read took, each by the
    /// joined document it was taken for ([`rows_read`]).
    pub(crate) fn document(&self, read: Vec<usize>) -> Result<(), crate::CommandError> {
        if !self.0 {
            return crate::cursors::take_loads(read.len());
        }
        KEPT.with(|k| {
            if let Some(k) = k.borrow_mut().as_mut() {
                let mut took = vec![1; std::mem::take(&mut k.waiting)];
                took.extend(read);
                k.docs.push(took);
            }
        });
        Ok(())
    }
}

/// `n` locks are about to be taken: how many of them are to be taken now.
pub(crate) fn to_take(n: usize) -> usize {
    let kept = KEPT.with(|k| k.borrow_mut().as_mut().map(|k| k.waiting += n).is_some());
    if kept || n == 0 {
        return 0;
    }
    n - usize::from(HELD.with(|h| h.replace(false)))
}

/// While alive, a pipeline run is that of a cursor's first `getMore`.
pub(crate) struct First(());

/// `locked`: the `getMore` took a lock of its own.
pub(crate) fn first_get_more(locked: bool) -> First {
    FIRST.with(|f| f.set(locked));
    First(())
}

impl Drop for First {
    fn drop(&mut self) {
        FIRST.with(|f| f.set(false));
        HELD.with(|h| h.set(false));
    }
}

/// The command's pipeline is about to be run whole.
pub(crate) fn hold_first() {
    HELD.with(|h| h.set(FIRST.with(Cell::take)));
}

/// The locks a read of documents of `sizes` takes: its collection's, and one
/// for each buffer of its cursor stage, by the document each is loaded for.
pub(crate) fn rows_read(sizes: &[usize]) -> Vec<usize> {
    taken_by(sizes.len(), |pulls| {
        crate::agg_executor::cursor_loads(
            &[],
            sizes,
            false,
            &std::collections::BTreeMap::new(),
            pulls,
        )
    })
}

/// The locks of a read that gives `made` results, by the result each is
/// taken for. `loads`: how many buffers it has loaded to be asked for so
/// many.
pub(crate) fn taken_by(made: usize, loads: impl Fn(usize) -> Option<usize>) -> Vec<usize> {
    let loads = |pulls| loads(pulls).unwrap_or(1);
    let mut took = vec![1, 1];
    for load in 2..=loads(usize::MAX) {
        // The first pull that needs it.
        let (mut low, mut high) = (1, made + 1);
        while low < high {
            let mid = low + (high - low) / 2;
            if loads(mid) >= load {
                high = mid;
            } else {
                low = mid + 1;
            }
        }
        took.push(low);
    }
    took
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn pulls(each: &Each, batches: &[usize]) -> Vec<usize> {
        let mut each = each.clone();
        batches.iter().map(|n| each.pull(*n)).collect()
    }

    #[test]
    fn results_take_their_own() {
        let mut each = Each::new(4);
        each.joined(vec![vec![1, 1]; 4]);
        assert_eq!(pulls(&each, &[1, 2, 2]), [2, 4, 2]);
        let stages = [
            Bson::Document(doc! {"$skip": 1}),
            Bson::Document(doc! {"$limit": 2}),
        ];
        each.through(&stages, (0, &Order::default()), None, 2);
        assert_eq!(pulls(&each, &[1, 1, 1]), [4, 2, 0]);
    }

    #[test]
    fn rows_are_loaded_as_they_are_unwound() {
        // 32 documents, then 64, then the rest (measured 8.2.11).
        assert_eq!(rows_read(&[40; 100]), [1, 1, 33, 97]);
        assert_eq!(rows_read(&[]), [1, 1]);
        let mut each = Each::new(3);
        each.joined(vec![rows_read(&[40; 40]), rows_read(&[]), rows_read(&[1])]);
        each.unwind(each.rows.clone().as_deref(), &[40, 0, 1]);
        assert_eq!(pulls(&each, &[5, 35, 1, 1]), [2, 1, 4, 0]);
    }

    #[test]
    fn a_window_reads_ahead() {
        let mut each = Each::new(3);
        each.joined(vec![vec![1, 1]; 3]);
        each.read_ahead(&[2, 3, 4]);
        assert_eq!(pulls(&each, &[1, 1, 1]), [4, 2, 0]);
    }
}
