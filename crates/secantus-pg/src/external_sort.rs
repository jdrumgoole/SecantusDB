//! An ORDER BY for a streamed portal (`portal_stream`) with bounded memory.
//!
//! The rows are read in scan order and gathered into runs of at most
//! `RUN_BYTES`; each run is sorted as PostgreSQL's in-memory sort leaves it
//! (`sort_rows`, `tuplesort.rs`), so a sort that fits in one run puts tied
//! rows where PostgreSQL does, as the materialised path does. When more than
//! one run is needed each is written to an anonymous temporary file and the
//! runs are merged, ties going to the earlier run (PostgreSQL's external
//! merge is not transcribed). Memory is one run plus one buffered reader
//! per run; `MERGE_ORDER` runs in a row are merged into one as they are
//! written, so neither they nor their files grow with the rows.
//!
//! With a LIMIT the server sorts with PostgreSQL's bound of `OFFSET + LIMIT`
//! rows (`TupleSort`: a heap of that many once more than twice as many have
//! arrived), and nothing is written to disk.
//!
//! A sort given its rows' tuple sizes ([`RunBuilder::with_tuplesort`]) is
//! PostgreSQL 15's external sort instead: its runs end where `work_mem` as
//! tuplesort counts it is spent (`TupleSortMem`), they go to tapes round
//! robin, and they are merged by its balanced merge and its heap
//! (`mergeruns`, `mergeonerun`, `TSS_FINALMERGE`), so tied rows come out
//! where PostgreSQL's merge puts them (RP-1227).

use super::*;
use std::io::{BufReader, BufWriter, Read, Seek, Write};

/// The bytes of rows sorted in memory before a run is written out.
const RUN_BYTES: usize = 16 << 20;
/// A LIMIT whose rows are kept in memory however large the table.
const TOP_K_MAX: usize = 100_000;
/// How many runs are merged into one before the last merge
/// (`mergeruns`' merge order): a sort holds fewer files than this for each
/// level of merging, however many runs it writes.
const MERGE_ORDER: usize = 64;

/// A sort's failure: what a comparison raised (`vector_cmp` over two
/// dimensions), else the sort's own message.
pub(crate) fn error(e: String) -> PgWireError {
    match secantus_pgplan::vector::take_sort_error() {
        Some(raised) => PgHandler::err(&raised),
        None => PgHandler::user_error("XX000", format!("could not sort: {e}")),
    }
}

/// An `Err` when a comparison of this sort raised one, for [`error`].
fn compared() -> Result<(), String> {
    if secantus_pgplan::vector::sort_error() {
        return Err("a comparison failed".into());
    }
    Ok(())
}

/// Sort the rows `scan` hands over by `order` and pass them to `emit` in
/// batches of `batch`, after `skip` rows and at most `limit`. `scan` calls
/// its sink with each batch of stored rows and stops when the sink answers
/// `false`; `emit` answers `false` to stop. Errors are messages.
#[cfg(test)]
pub(crate) fn sorted_rows(
    scan: impl FnOnce(&mut dyn FnMut(Vec<Vec<u8>>) -> bool) -> Result<(), String>,
    order: &[OrderKey],
    skip: usize,
    limit: Option<usize>,
    batch: usize,
    mut emit: impl FnMut(Vec<Document>) -> bool,
) -> Result<(), String> {
    let mut sorted = sort_runs(scan, order, skip, limit, batch)?;
    loop {
        let docs = sorted.next_batch()?;
        if docs.is_empty() || !emit(docs) {
            return Ok(());
        }
    }
}

/// Read every row `scan` hands over into sorted runs (see `sorted_rows`)
/// and return the merge, which hands the rows out a batch at a time.
#[cfg(test)]
pub(crate) fn sort_runs(
    scan: impl FnOnce(&mut dyn FnMut(Vec<Vec<u8>>) -> bool) -> Result<(), String>,
    order: &[OrderKey],
    skip: usize,
    limit: Option<usize>,
    batch: usize,
) -> Result<Sorted, String> {
    sort_runs_with(scan, order, skip, limit, batch, None, None, &mut |_| Ok(()))
}

/// `sort_runs`, with each row first passed through `prepare` (an ORDER BY
/// over an expression computes its key into the row there), and with
/// `dedup`: the fields of a DISTINCT (or the keys of a DISTINCT ON), whose
/// equal rows `order` must make ADJACENT -- the first of each run of rows
/// equal on them (by `group_key_ident`, the materialised path's identity)
/// is kept, before OFFSET and LIMIT count.
///
/// `tuple`: `work_mem` and the Sort's tuple, for a sort of a table's rows.
/// An unbounded sort with no de-duplication then spills and merges as
/// PostgreSQL's tuplesort does ([`RunBuilder::with_sort_tuple`], RP-2127).
#[allow(clippy::too_many_arguments)]
pub(crate) fn sort_runs_with(
    scan: impl FnOnce(&mut dyn FnMut(Vec<Vec<u8>>) -> bool) -> Result<(), String>,
    order: &[OrderKey],
    skip: usize,
    limit: Option<usize>,
    batch: usize,
    dedup: Option<Vec<String>>,
    tuple: Option<(usize, crate::join_analyze::SortTuple)>,
    prepare: &mut dyn FnMut(&mut Document) -> Result<(), String>,
) -> Result<Sorted, String> {
    let cap = limit.map(|l| l.saturating_add(skip));
    // A top-k would drop rows the de-duplication has not yet seen.
    let top_k = cap.filter(|c| *c <= TOP_K_MAX && dedup.is_none());
    let mut runs = RunBuilder::new(order, top_k, batch);
    if let Some((work_mem_kb, tuple)) = tuple.filter(|_| cap.is_none() && dedup.is_none()) {
        runs = runs.with_sort_tuple(work_mem_kb, tuple);
    }
    // The de-duplication keeps the first row of each equal run: sorted
    // stably, that is the first in scan order, which the materialised
    // DISTINCT / DISTINCT ON keep too (what a HashAggregate keeps).
    runs.stable = dedup.is_some();
    let mut failed: Option<String> = None;
    {
        let mut sink = |blobs: Vec<Vec<u8>>| -> bool {
            match runs.push_blobs(blobs, prepare) {
                Ok(()) => true,
                Err(e) => {
                    failed = Some(e);
                    false
                }
            }
        };
        scan(&mut sink)?;
    }
    if let Some(e) = failed {
        return Err(e);
    }
    runs.finish(skip, limit, dedup)
}

/// `docs`, read whole, sorted as PostgreSQL 15's unbounded tuplesort sorts
/// them with `work_mem_kb`: each row's tuple space is `tuple`'s, and past
/// `work_mem` they go to tapes and merge, so tied rows land where
/// PostgreSQL's do (RP-2127).
pub(crate) fn tuplesorted(
    docs: Vec<Document>,
    order: &[OrderKey],
    work_mem_kb: usize,
    tuple: &crate::join_analyze::SortTuple,
) -> Result<Vec<Document>, String> {
    let n = docs.len();
    let mut runs = RunBuilder::new(order, None, 1000).with_tuplesort(work_mem_kb);
    for d in docs {
        let bytes = match tuple.space(&d) {
            Some(space) => space,
            None => bson::to_vec(&d)
                .map_err(|e| format!("could not write a sort run: {e}"))?
                .len(),
        };
        runs.push(d, bytes)?;
    }
    let mut sorted = runs.finish(0, None, None)?;
    let mut out = Vec::with_capacity(n);
    while let Some(d) = sorted.next_row()? {
        out.push(d);
    }
    Ok(out)
}

/// `scan`'s stored rows handed to `sink` in heap (ctid) order, as a
/// sequential scan reads a heap whose rows the free space map placed out
/// of insertion order (RP-192): put in that order by a sort of their own,
/// in bounded memory. A Sort over the scan reads its rows in this order,
/// and its ties fall by it, in memory or on tape.
pub(crate) fn in_heap_order(
    scan: impl FnOnce(&mut dyn FnMut(Vec<Vec<u8>>) -> bool) -> Result<(), String>,
    sink: &mut dyn FnMut(Vec<Vec<u8>>) -> bool,
    batch: usize,
) -> Result<(), String> {
    let mut sorted = sort_runs_with(
        scan,
        &[crate::heap::ctid_order_key()],
        0,
        None,
        batch,
        None,
        None,
        &mut |_| Ok(()),
    )?;
    loop {
        let docs = sorted.next_batch()?;
        if docs.is_empty() {
            return Ok(());
        }
        let blobs = docs
            .iter()
            .map(bson::to_vec)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("could not write a sort run: {e}"))?;
        if !sink(blobs) {
            return Ok(());
        }
    }
}

/// Rows gathered into sorted runs, spilled past `RUN_BYTES` (see
/// `sort_runs_with`), for a caller that drives its own scan.
pub(crate) struct RunBuilder {
    order: Vec<OrderKey>,
    top_k: Option<crate::tuplesort::TupleSort<Document>>,
    batch: usize,
    chunk: Vec<Document>,
    bytes: usize,
    /// The runs written, in the order of their rows, each with how many
    /// times its rows have been merged.
    runs: Vec<(u32, std::fs::File)>,
    /// Sort each run stably rather than as PostgreSQL's quicksort does.
    stable: bool,
    /// The bytes of rows in a run.
    run_bytes: usize,
    /// PostgreSQL's external sort, where the caller gives each row's
    /// tuple space: its memory, and its tapes.
    tape: Option<TapeRuns>,
    /// The Sort's tuple, which sizes each stored row [`Self::push_blobs`]
    /// adds in such a sort.
    tuple: Option<crate::join_analyze::SortTuple>,
    /// The first key, when it is a stored vector's distance to a constant.
    nearest: Option<secantus_pgplan::vector::ColumnDistance>,
}

/// The runs of a [`RunBuilder::with_tuplesort`] sort: the tapes, each a
/// file of runs, each run ended by a zero length (`markrunend`).
struct TapeRuns {
    mem: crate::join_analyze::TupleSortMem,
    tapes: Vec<BufWriter<std::fs::File>>,
    /// `currentRun`: the runs written.
    runs: usize,
}

impl RunBuilder {
    pub(crate) fn new(order: &[OrderKey], top_k: Option<usize>, batch: usize) -> Self {
        RunBuilder {
            order: order.to_vec(),
            top_k: top_k.map(|k| crate::tuplesort::TupleSort::new(Some(k))),
            batch,
            chunk: Vec::new(),
            bytes: 0,
            runs: Vec::new(),
            stable: false,
            run_bytes: RUN_BYTES,
            tape: None,
            tuple: None,
            nearest: order
                .first()
                .filter(|k| k.ascending)
                .and_then(|k| k.expr.as_ref())
                .and_then(secantus_pgplan::vector::ColumnDistance::of)
                .filter(|d| !d.field.starts_with("_id")),
        }
    }

    /// Sort as PostgreSQL 15's tuplesort does with `work_mem_kb`: each
    /// [`Self::push`] gives its row's tuple space (`TupleSortMem`), and the
    /// rows spill and merge where tuplesort's would. Not for a sort with a
    /// bound.
    pub(crate) fn with_tuplesort(mut self, work_mem_kb: usize) -> Self {
        self.top_k = None;
        self.tape = Some(TapeRuns {
            mem: crate::join_analyze::TupleSortMem::new(work_mem_kb),
            tapes: Vec::new(),
            runs: 0,
        });
        self
    }

    /// [`Self::with_tuplesort`] over a table's rows, each of which
    /// [`Self::push_blobs`] sizes as `tuple` (its encoded length where the
    /// table would toast it, which is not modelled).
    pub(crate) fn with_sort_tuple(
        self,
        work_mem_kb: usize,
        tuple: crate::join_analyze::SortTuple,
    ) -> Self {
        let mut runs = self.with_tuplesort(work_mem_kb);
        runs.tuple = Some(tuple);
        runs
    }

    /// Runs of `bytes` of rows, as the caller of `push` counts them.
    pub(crate) fn with_run_bytes(mut self, bytes: usize) -> Self {
        self.run_bytes = bytes;
        self
    }

    /// Whether a search keeping its nearest rows already has nearer ones
    /// than the stored row, found from its vector alone. Anything else --
    /// a NULL, a vector the operator refuses -- is the sort's to order.
    fn too_far(&self, blob: &[u8]) -> bool {
        let (Some(nearest), Some(sort)) = (&self.nearest, &self.top_k) else {
            return false;
        };
        let worst = match sort.worst().and_then(|d| d.get(&self.order[0].field)) {
            Some(Bson::Double(worst)) => *worst,
            _ => return false,
        };
        bson::RawDocument::from_bytes(blob)
            .ok()
            .and_then(|d| d.get_binary(&nearest.field).ok())
            .and_then(|b| secantus_pgplan::vector::elements_of(b.subtype.into(), b.bytes))
            .and_then(|v| nearest.to(v))
            .is_some_and(|d| d > worst)
    }

    /// Decode, prepare and add stored rows.
    pub(crate) fn push_blobs(
        &mut self,
        blobs: Vec<Vec<u8>>,
        prepare: &mut dyn FnMut(&mut Document) -> Result<(), String>,
    ) -> Result<(), String> {
        for blob in blobs {
            if self.too_far(&blob) {
                continue;
            }
            let mut d = decode_doc(&blob).map_err(|e| format!("could not decode a row: {e}"))?;
            prepare(&mut d)?;
            let bytes = match &self.tuple {
                Some(tuple) => {
                    let bytes = tuple.space(&d).unwrap_or(blob.len());
                    drop_unread(&mut d, tuple);
                    bytes
                }
                None => blob.len(),
            };
            self.push(d, bytes)?;
        }
        Ok(())
    }

    /// Add one row of about `bytes` bytes (its tuple space, for a
    /// [`Self::with_tuplesort`] sort).
    pub(crate) fn push(&mut self, d: Document, bytes: usize) -> Result<(), String> {
        let order = &self.order;
        if let Some(tape) = self.tape.as_mut() {
            self.chunk.push(d);
            if tape.mem.put(bytes) {
                tape.dump(&mut self.chunk, order)?;
            }
            return Ok(());
        }
        if let Some(sort) = self.top_k.as_mut() {
            sort.put(d, &mut |a, b| compare_rows(a, b, order));
            return Ok(());
        }
        self.chunk.push(d);
        self.bytes += bytes;
        if self.bytes >= self.run_bytes {
            sort_run(&mut self.chunk, order, self.stable);
            self.runs.push((0, spill(std::mem::take(&mut self.chunk))?));
            self.bytes = 0;
            self.merge_runs()?;
        }
        Ok(())
    }

    /// Merge the last `MERGE_ORDER` runs into one while they are of one
    /// level. They are consecutive, so ties still go to the earlier run.
    fn merge_runs(&mut self) -> Result<(), String> {
        while let Some(from) = self.runs.len().checked_sub(MERGE_ORDER) {
            let level = self.runs[from].0;
            if self.runs[from..].iter().any(|(l, _)| *l != level) {
                break;
            }
            let files = self.runs.drain(from..).map(|(_, f)| f).collect();
            let order: Arc<[OrderKey]> = self.order.clone().into();
            let mut merge = Sorted::over(order, self.batch);
            merge.open(files)?;
            let mut out = RunWriter::new()?;
            while let Some(d) = merge.next_row()? {
                out.push(&d)?;
            }
            self.runs.push((level + 1, out.finish()?));
        }
        Ok(())
    }

    /// The merge of the runs.
    pub(crate) fn finish(
        self,
        skip: usize,
        limit: Option<usize>,
        dedup: Option<Vec<String>>,
    ) -> Result<Sorted, String> {
        let RunBuilder {
            order,
            top_k,
            batch,
            mut chunk,
            runs: mut runs_in,
            stable,
            tape,
            ..
        } = self;
        if let Some(mut tape) = tape {
            let order: Arc<[OrderKey]> = order.into();
            let mut sorted = Sorted::over(order.clone(), batch);
            sorted.skip = skip;
            sorted.left = limit;
            sorted.dedup = dedup;
            if tape.mem.max_tapes().is_none() {
                // `TSS_INITIAL`: sorted in memory.
                sort_rows(&mut chunk, &order);
                compared()?;
                sorted.mem = chunk.into_iter();
            } else {
                // `tuplesort_performsort`: `dumptuples(alltuples)`, which
                // makes no empty run, then `mergeruns`.
                if !chunk.is_empty() {
                    tape.dump(&mut chunk, &order)?;
                }
                sorted.final_merge = Some(tape.merge(&order)?);
            }
            return Ok(sorted);
        }
        match top_k {
            Some(sort) => chunk = sort.finish(&mut |a, b| compare_rows(a, b, &order)),
            None => sort_run(&mut chunk, &order, stable),
        }
        compared()?;
        let order: Arc<[OrderKey]> = order.into();
        let mut sorted = Sorted::over(order, batch);
        sorted.skip = skip;
        sorted.left = limit;
        sorted.dedup = dedup;
        if runs_in.is_empty() {
            sorted.mem = chunk.into_iter();
            return Ok(sorted);
        }
        if !chunk.is_empty() {
            runs_in.push((0, spill(chunk)?));
        }
        sorted.open(runs_in.into_iter().map(|(_, f)| f).collect())?;
        Ok(sorted)
    }
}

/// Drop the wide values of a row that no column of its sort `tuple` has: the
/// tuple's space, which decides when the rows go to tape, is without them.
fn drop_unread(d: &mut Document, tuple: &crate::join_analyze::SortTuple) {
    const WIDE: usize = 1024;
    let unread: Vec<String> = d
        .iter()
        .filter(|(_, v)| match v {
            Bson::Binary(b) => b.bytes.len() > WIDE,
            Bson::String(s) => s.len() > WIDE,
            _ => false,
        })
        .filter(|(k, _)| tuple.fields().all(|f| f != *k))
        .map(|(k, _)| k.clone())
        .collect();
    for k in unread {
        d.remove(k);
    }
}

/// One run, sorted as PostgreSQL's quicksort leaves it unless `stable`.
fn sort_run(rows: &mut [Document], order: &[OrderKey], stable: bool) {
    if stable {
        rows.sort_by(|a, b| compare_rows(a, b, order));
    } else {
        sort_rows(rows, order);
    }
}

/// Sorted rows going out: the merge of the runs (or the one run kept in
/// memory), then OFFSET, LIMIT and batching.
pub(crate) struct Sorted {
    order: Arc<[OrderKey]>,
    skip: usize,
    left: Option<usize>,
    batch: usize,
    mem: std::vec::IntoIter<Document>,
    readers: Vec<BufReader<std::fs::File>>,
    heap: std::collections::BinaryHeap<Head>,
    /// DISTINCT's fields (see `sort_runs_with`) and the identity of the
    /// last row kept.
    dedup: Option<Vec<String>>,
    last: Option<Vec<Option<Bson>>>,
    /// A tuplesort's final merge, in place of `readers` and `heap`.
    final_merge: Option<TapeMerge>,
}

impl Sorted {
    /// No rows yet.
    fn over(order: Arc<[OrderKey]>, batch: usize) -> Sorted {
        Sorted {
            order,
            skip: 0,
            left: None,
            batch,
            mem: Vec::new().into_iter(),
            readers: Vec::new(),
            heap: std::collections::BinaryHeap::new(),
            dedup: None,
            last: None,
            final_merge: None,
        }
    }

    /// Merge the runs `files` hold, earlier ones first.
    fn open(&mut self, files: Vec<std::fs::File>) -> Result<(), String> {
        for mut f in files {
            f.rewind()
                .map_err(|e| format!("could not read a sort run: {e}"))?;
            self.readers.push(BufReader::with_capacity(64 << 10, f));
        }
        for run in 0..self.readers.len() {
            if let Some(doc) = read_one(&mut self.readers[run])? {
                self.heap.push(Head {
                    doc,
                    run,
                    order: self.order.clone(),
                });
            }
        }
        Ok(())
    }

    /// The next row of the merge (no OFFSET, LIMIT or DISTINCT applied).
    pub(crate) fn next_row(&mut self) -> Result<Option<Document>, String> {
        let row = self.next_row_compared();
        // A comparator's error, from this sort or the merge (RP-2116).
        crate::take_compare_error()?;
        row
    }

    fn next_row_compared(&mut self) -> Result<Option<Document>, String> {
        if let Some(merge) = self.final_merge.as_mut() {
            return merge.next(&self.order);
        }
        if self.readers.is_empty() {
            return Ok(self.mem.next());
        }
        let Some(Head { doc, run, .. }) = self.heap.pop() else {
            return Ok(None);
        };
        if let Some(next) = read_one(&mut self.readers[run])? {
            self.heap.push(Head {
                doc: next,
                run,
                order: self.order.clone(),
            });
        }
        Ok(Some(doc))
    }

    /// The next batch of rows; empty once there are no more.
    pub(crate) fn next_batch(&mut self) -> Result<Vec<Document>, String> {
        let mut docs = Vec::new();
        while docs.len() < self.batch && self.left != Some(0) {
            let Some(d) = self.next_row()? else { break };
            if let Some(fields) = self.dedup.as_ref() {
                let ident: Vec<Option<Bson>> = fields
                    .iter()
                    .map(|f| group_key_ident(&d.get(f).cloned()))
                    .collect();
                if self.last.as_ref() == Some(&ident) {
                    continue;
                }
                self.last = Some(ident);
            }
            if self.skip > 0 {
                self.skip -= 1;
                continue;
            }
            docs.push(d);
            if let Some(n) = self.left.as_mut() {
                *n -= 1;
            }
        }
        compared()?;
        Ok(docs)
    }
}

/// A run's next row in the merge, ordered so that the max-heap pops the
/// smallest row, and of equal rows the earliest run's.
struct Head {
    doc: Document,
    run: usize,
    order: Arc<[OrderKey]>,
}

impl PartialEq for Head {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Head {}
impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Head {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_rows(&self.doc, &other.doc, &self.order)
            .then(self.run.cmp(&other.run))
            .reverse()
    }
}

impl TapeRuns {
    /// `dumptuples`: sort the rows held as tuplesort's quicksort does and
    /// write them to the next tape as one run.
    fn dump(&mut self, rows: &mut Vec<Document>, order: &[OrderKey]) -> Result<(), String> {
        sort_rows(rows, order);
        let max = self.mem.max_tapes().unwrap_or(1);
        let tape = select_new_tape(&mut self.tapes, max, self.runs)?;
        self.runs += 1;
        for d in rows.drain(..) {
            write_tape_row(&mut self.tapes[tape], &d)?;
        }
        mark_run_end(&mut self.tapes[tape])
    }

    /// `mergeruns`: merge passes, each merging one run from every input
    /// tape at a time onto output tapes chosen as the runs were, until no
    /// input tape holds more than one run; then the final merge, read
    /// as it goes.
    fn merge(self, order: &[OrderKey]) -> Result<TapeMerge, String> {
        let max = self.mem.max_tapes().unwrap_or(1);
        let mut inputs = rewound(self.tapes)?;
        let mut in_runs = self.runs;
        while in_runs > inputs.len() {
            let mut outputs: Vec<BufWriter<std::fs::File>> = Vec::new();
            let mut out_runs = 0;
            while in_runs > 0 {
                let dest = select_new_tape(&mut outputs, max, out_runs)?;
                out_runs += 1;
                // `mergeonerun`.
                let mut merge = TapeMerge::begin(inputs, in_runs, order)?;
                while let Some(d) = merge.next(order)? {
                    write_tape_row(&mut outputs[dest], &d)?;
                }
                mark_run_end(&mut outputs[dest])?;
                in_runs = merge.runs;
                inputs = merge.tapes;
            }
            inputs = rewound(outputs)?;
            in_runs = out_runs;
        }
        TapeMerge::begin(inputs, in_runs, order)
    }
}

/// `selectnewtape`: a new tape for each run until there are `max`, then
/// the runs go round them in turn.
fn select_new_tape(
    tapes: &mut Vec<BufWriter<std::fs::File>>,
    max: usize,
    runs: usize,
) -> Result<usize, String> {
    if tapes.len() < max {
        let file = tempfile::tempfile().map_err(|e| format!("could not create a sort run: {e}"))?;
        tapes.push(BufWriter::with_capacity(64 << 10, file));
        return Ok(tapes.len() - 1);
    }
    Ok(runs % tapes.len())
}

/// Tapes written, to be read from their start.
fn rewound(tapes: Vec<BufWriter<std::fs::File>>) -> Result<Vec<BufReader<std::fs::File>>, String> {
    tapes
        .into_iter()
        .map(|w| {
            let mut f = w
                .into_inner()
                .map_err(|e| format!("could not write a sort run: {e}"))?;
            f.rewind()
                .map_err(|e| format!("could not read a sort run: {e}"))?;
            Ok(BufReader::with_capacity(64 << 10, f))
        })
        .collect()
}

fn write_tape_row(w: &mut BufWriter<std::fs::File>, d: &Document) -> Result<(), String> {
    let bytes = bson::to_vec(d).map_err(|e| format!("could not write a sort run: {e}"))?;
    let len = u32::try_from(bytes.len()).map_err(|_| "a row is too large".to_string())?;
    w.write_all(&len.to_le_bytes())
        .and_then(|()| w.write_all(&bytes))
        .map_err(|e| format!("could not write a sort run: {e}"))
}

/// `markrunend`: a zero length, which no row has.
fn mark_run_end(w: &mut BufWriter<std::fs::File>) -> Result<(), String> {
    w.write_all(&0u32.to_le_bytes())
        .map_err(|e| format!("could not write a sort run: {e}"))
}

/// The next row of the run a tape is at; `None` at the run's end
/// (`mergereadnext`).
fn read_tape_row(r: &mut BufReader<std::fs::File>) -> Result<Option<Document>, String> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)
        .map_err(|e| format!("could not read a sort run: {e}"))?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 {
        return Ok(None);
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)
        .map_err(|e| format!("could not read a sort run: {e}"))?;
    decode_doc(&buf)
        .map(Some)
        .map_err(|e| format!("could not read a sort run: {e}"))
}

/// One merge of a run from each of the first `min(tapes, runs)` tapes, as
/// tuplesort's merge heap orders it: the rows compared by the sort's keys
/// alone, so tied rows come out as the heap's shape leaves them, not by
/// tape (`tuplesort_heap_insert`, `tuplesort_heap_replace_top`,
/// `tuplesort_heap_delete_top`).
struct TapeMerge {
    tapes: Vec<BufReader<std::fs::File>>,
    /// `nInputRuns`: the runs not yet read to their end.
    runs: usize,
    /// `memtuples`: each row with the tape it came from (`srctape`).
    heap: Vec<(Document, usize)>,
}

impl TapeMerge {
    /// `beginmerge`.
    fn begin(
        mut tapes: Vec<BufReader<std::fs::File>>,
        runs: usize,
        order: &[OrderKey],
    ) -> Result<TapeMerge, String> {
        let active = tapes.len().min(runs);
        let mut heap = Vec::with_capacity(active);
        for (t, tape) in tapes.iter_mut().enumerate().take(active) {
            if let Some(d) = read_tape_row(tape)? {
                heap_insert_row(&mut heap, (d, t), order);
            }
        }
        Ok(TapeMerge { tapes, runs, heap })
    }

    /// The heap's top row, replaced by the next from its tape, or removed
    /// at the end of that tape's run.
    fn next(&mut self, order: &[OrderKey]) -> Result<Option<Document>, String> {
        let Some(tape) = self.heap.first().map(|(_, t)| *t) else {
            return Ok(None);
        };
        let top = match read_tape_row(&mut self.tapes[tape])? {
            Some(d) => heap_replace_top_row(&mut self.heap, (d, tape), order),
            None => {
                self.runs -= 1;
                let last = self.heap.pop().ok_or("an empty merge heap")?;
                if self.heap.is_empty() {
                    last
                } else {
                    heap_replace_top_row(&mut self.heap, last, order)
                }
            }
        };
        Ok(Some(top.0))
    }
}

/// `tuplesort_heap_insert`: sift up, stopping at a parent no greater.
fn heap_insert_row(heap: &mut Vec<(Document, usize)>, row: (Document, usize), order: &[OrderKey]) {
    let mut j = heap.len();
    heap.push(row);
    while j > 0 {
        let i = (j - 1) >> 1;
        if compare_rows(&heap[j].0, &heap[i].0, order) != Ordering::Less {
            break;
        }
        heap.swap(i, j);
        j = i;
    }
}

/// `tuplesort_heap_replace_top`: put `row` in the top's place and sift it
/// down, to the right child only where the left is greater, and stopping
/// where it is no greater than the child. Returns the old top.
fn heap_replace_top_row(
    heap: &mut [(Document, usize)],
    row: (Document, usize),
    order: &[OrderKey],
) -> (Document, usize) {
    let top = std::mem::replace(&mut heap[0], row);
    let n = heap.len();
    let mut i = 0;
    loop {
        let mut j = 2 * i + 1;
        if j >= n {
            break;
        }
        if j + 1 < n && compare_rows(&heap[j].0, &heap[j + 1].0, order) == Ordering::Greater {
            j += 1;
        }
        if compare_rows(&heap[i].0, &heap[j].0, order) != Ordering::Greater {
            break;
        }
        heap.swap(i, j);
        i = j;
    }
    top
}

/// A sorted run being written to an anonymous temporary file (removed when
/// the file is closed), each row its length and its BSON.
struct RunWriter(BufWriter<std::fs::File>);

impl RunWriter {
    fn new() -> Result<RunWriter, String> {
        let file = tempfile::tempfile().map_err(|e| format!("could not create a sort run: {e}"))?;
        Ok(RunWriter(BufWriter::with_capacity(64 << 10, file)))
    }

    fn push(&mut self, d: &Document) -> Result<(), String> {
        let bytes = bson::to_vec(d).map_err(|e| format!("could not write a sort run: {e}"))?;
        let len = u32::try_from(bytes.len()).map_err(|_| "a row is too large".to_string())?;
        self.0
            .write_all(&len.to_le_bytes())
            .and_then(|()| self.0.write_all(&bytes))
            .map_err(|e| format!("could not write a sort run: {e}"))
    }

    fn finish(self) -> Result<std::fs::File, String> {
        self.0
            .into_inner()
            .map_err(|e| format!("could not write a sort run: {e}"))
    }
}

fn spill(rows: Vec<Document>) -> Result<std::fs::File, String> {
    let mut w = RunWriter::new()?;
    for d in rows {
        w.push(&d)?;
    }
    w.finish()
}

fn read_one(r: &mut BufReader<std::fs::File>) -> Result<Option<Document>, String> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(format!("could not read a sort run: {e}")),
    }
    let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
    r.read_exact(&mut buf)
        .map_err(|e| format!("could not read a sort run: {e}"))?;
    decode_doc(&buf)
        .map(Some)
        .map_err(|e| format!("could not read a sort run: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(n: usize) -> Vec<Vec<u8>> {
        (0..n)
            .map(|i| {
                let d = bson::doc! {"k": ((i * 7919) % 101) as i32, "i": i as i32, "pad": "x".repeat(200)};
                bson::to_vec(&d).unwrap()
            })
            .collect()
    }

    fn run(n: usize, skip: usize, limit: Option<usize>) -> Vec<(i32, i32)> {
        let order = vec![OrderKey {
            junk: false,
            field: "k".into(),
            ascending: false,
            nulls: Nulls::First,
            jsonb: false,
            bpchar: false,
            expr: None,
        }];
        let data = rows(n);
        let mut got = Vec::new();
        sorted_rows(
            |sink| {
                for c in data.chunks(256) {
                    if !sink(c.to_vec()) {
                        break;
                    }
                }
                Ok(())
            },
            &order,
            skip,
            limit,
            100,
            |batch| {
                got.extend(
                    batch
                        .iter()
                        .map(|d| (d.get_i32("k").unwrap(), d.get_i32("i").unwrap())),
                );
                true
            },
        )
        .unwrap();
        got
    }

    /// What PostgreSQL's in-memory sort answers: descending key, ties where
    /// its quicksort (or, under a bound, its heap) leaves them.
    fn expected(n: usize, skip: usize, limit: Option<usize>) -> Vec<(i32, i32)> {
        let all: Vec<(i32, i32)> = (0..n)
            .map(|i| (((i * 7919) % 101) as i32, i as i32))
            .collect();
        let bound = limit.map(|l| l + skip);
        crate::tuplesort::sort(all, bound, &mut |a, b| b.0.cmp(&a.0))
            .into_iter()
            .skip(skip)
            .take(limit.unwrap_or(usize::MAX))
            .collect()
    }

    /// A spilled sort: every row once, in descending key order.
    fn check_spilled(got: &[(i32, i32)], n: usize, skip: usize, limit: Option<usize>) {
        assert!(got.windows(2).all(|w| w[0].0 >= w[1].0));
        assert!(got
            .iter()
            .all(|(k, i)| (*i as usize * 7919) % 101 == *k as usize));
        let mut ids: Vec<i32> = got.iter().map(|r| r.1).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), got.len());
        assert_eq!(
            got.len(),
            n.saturating_sub(skip).min(limit.unwrap_or(usize::MAX))
        );
    }

    #[test]
    fn dedup_keeps_the_first_of_each_equal_run_before_offset_and_limit() {
        let order = vec![OrderKey {
            junk: false,
            field: "k".into(),
            ascending: true,
            nulls: Nulls::Last,
            jsonb: false,
            bpchar: false,
            expr: None,
        }];
        // 120,000 rows over 101 keys: spilled runs, duplicates across them.
        let data = rows(120_000);
        for (skip, limit) in [(0, None), (3, Some(10)), (100, Some(5))] {
            let mut sorted = sort_runs_with(
                |sink| {
                    for c in data.chunks(256) {
                        if !sink(c.to_vec()) {
                            break;
                        }
                    }
                    Ok(())
                },
                &order,
                skip,
                limit,
                64,
                Some(vec!["k".into()]),
                None,
                &mut |d| {
                    let k = d.get_i32("k").unwrap();
                    d.insert("k2", k * 2);
                    Ok(())
                },
            )
            .unwrap();
            let mut got = Vec::new();
            loop {
                let b = sorted.next_batch().unwrap();
                if b.is_empty() {
                    break;
                }
                got.extend(b.iter().map(|d| {
                    assert_eq!(d.get_i32("k2").unwrap(), d.get_i32("k").unwrap() * 2);
                    (d.get_i32("k").unwrap(), d.get_i32("i").unwrap())
                }));
            }
            // The first row (in scan order) of each key: the runs of a
            // de-duplicating sort are sorted stably.
            let mut want: Vec<(i32, i32)> = Vec::new();
            for k in 0..101 {
                let i = (0..120_000).find(|i| (i * 7919) % 101 == k).unwrap();
                want.push((k, i));
            }
            let want: Vec<_> = want
                .into_iter()
                .skip(skip)
                .take(limit.unwrap_or(usize::MAX))
                .collect();
            assert_eq!(got, want, "{skip} {limit:?}");
        }
    }

    /// Enough runs to be merged as they are written, on two levels: every
    /// row once, in order, ties in the order of their runs, and few files.
    #[test]
    fn many_runs_are_merged_as_they_are_written() {
        let order = vec![OrderKey {
            junk: false,
            field: "k".into(),
            ascending: true,
            nulls: Nulls::Last,
            jsonb: false,
            bpchar: false,
            expr: None,
        }];
        let runs = MERGE_ORDER * MERGE_ORDER + 3;
        let mut b = RunBuilder::new(&order, None, 100);
        for i in 0..runs as i32 {
            // One row fills a run.
            b.push(bson::doc! {"k": i * 7919 % 101, "i": i}, RUN_BYTES)
                .unwrap();
            assert!(b.runs.len() < 3 * MERGE_ORDER, "{}", b.runs.len());
        }
        let levels: Vec<u32> = b.runs.iter().map(|(l, _)| *l).collect();
        assert_eq!(levels, [2, 0, 0, 0]);
        let mut sorted = b.finish(0, None, None).unwrap();
        let mut got = Vec::new();
        while let Some(d) = sorted.next_row().unwrap() {
            got.push((d.get_i32("k").unwrap(), d.get_i32("i").unwrap()));
        }
        let mut want: Vec<(i32, i32)> = (0..runs as i32).map(|i| (i * 7919 % 101, i)).collect();
        want.sort_unstable();
        assert_eq!(got, want);
    }

    #[test]
    fn in_memory_and_top_k_sorts_agree_with_postgres_and_spilled_ones_sort() {
        for (n, skip, limit) in [
            (1000, 0, None),
            (1000, 5, Some(17)),
            (1000, 400, Some(200)),
            (120_000, 1000, Some(5000)),
        ] {
            assert_eq!(
                run(n, skip, limit),
                expected(n, skip, limit),
                "{n} {skip} {limit:?}"
            );
        }
        // 120,000 rows of ~230 bytes are ~27 MB: two runs on disk.
        for (n, skip, limit) in [(120_000, 0, None), (120_000, 3, Some(200_000))] {
            check_spilled(&run(n, skip, limit), n, skip, limit);
        }
    }

    /// A tuplesort of 64 kB over 20,000 tuples of 48 bytes writes 23 runs
    /// (about 850 tuples each) to six tapes, more runs than tapes, so they
    /// are merged in a pass before the final merge: every row comes out
    /// once, in key order.
    #[test]
    fn a_tuplesort_spills_merges_and_keeps_every_row() {
        let order = vec![OrderKey {
            junk: false,
            field: "k".into(),
            ascending: true,
            nulls: Nulls::Last,
            jsonb: false,
            bpchar: false,
            expr: None,
        }];
        let mut b = RunBuilder::new(&order, None, 100).with_tuplesort(64);
        let n = 20_000;
        for i in 0..n {
            b.push(
                bson::doc! {"k": ((i * 7919) % 101) as i32, "i": i as i32},
                48,
            )
            .unwrap();
        }
        let runs = b.tape.as_ref().map(|t| t.runs).unwrap();
        assert_eq!(runs, 23);
        let mut sorted = b.finish(0, None, None).unwrap();
        let mut seen = vec![false; n];
        let mut last = i32::MIN;
        while let Some(d) = sorted.next_row().unwrap() {
            let k = d.get_i32("k").unwrap();
            assert!(k >= last, "{k} after {last}");
            last = k;
            let i = d.get_i32("i").unwrap() as usize;
            assert!(!seen[i], "row {i} twice");
            seen[i] = true;
        }
        assert!(seen.iter().all(|s| *s));
    }

    /// What fits in `work_mem` is sorted in memory, as `TSS_INITIAL` does,
    /// with no tape.
    #[test]
    fn a_tuplesort_that_fits_writes_no_tape() {
        let order = vec![OrderKey {
            junk: false,
            field: "k".into(),
            ascending: true,
            nulls: Nulls::Last,
            jsonb: false,
            bpchar: false,
            expr: None,
        }];
        let mut b = RunBuilder::new(&order, None, 100).with_tuplesort(4096);
        for i in 0..1000 {
            b.push(bson::doc! {"k": 1000 - i}, 48).unwrap();
        }
        assert_eq!(b.tape.as_ref().map(|t| t.runs), Some(0));
        let mut sorted = b.finish(0, None, None).unwrap();
        assert_eq!(sorted.next_row().unwrap().unwrap().get_i32("k").unwrap(), 1);
    }
}
