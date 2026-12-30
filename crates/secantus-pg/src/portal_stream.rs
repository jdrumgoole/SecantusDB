//! Streaming a read-only extended-protocol portal outside a transaction
//! block.
//!
//! An Execute used to materialise its whole result before the first row
//! went out, so a large SELECT held every row in memory however the client
//! fetched it. A WiredTiger session is thread-affine and an Execute runs on
//! whichever tokio worker polls the connection, so a storage cursor cannot
//! simply be left open between two Executes. Instead the portal gets a
//! THREAD of its own, which owns a WiredTiger session, its snapshot and its
//! cursor (`Storage::scan_matching_batches`), and hands the rows over in
//! batches through a bounded channel. pgwire's portal pulls `max_rows` at a
//! time and answers PortalSuspended; between Executes the thread is parked
//! on the full channel, so the server holds at most a few batches of the
//! result. Dropping the portal (Close, the end of the group at Sync, the
//! connection) closes the channel and the thread ends with its session.
//!
//! Only where the read needs nothing the block owns:
//! - an extended-protocol statement outside a transaction block, whose
//!   implicit group has written nothing, at READ COMMITTED (the portal's own
//!   snapshot is then a statement snapshot, as PostgreSQL's is). Inside a
//!   block the portal must read the BLOCK's snapshot, which lives on the
//!   block's session, so a block's portal is materialised as before;
//! - a plain SELECT of stored columns from one stored table of built-in
//!   types: no join, subquery source, series, window, DISTINCT, per-row
//!   WHERE residual or computed column (each of those needs every row, or
//!   thread-local session state, before the first row can go out). An ORDER
//!   BY of stored columns is sorted in bounded memory (`external_sort`): by
//!   the reader outside a block, and inside one (a portal or a `DECLARE
//!   CURSOR`) at the first fetch, through the block's transaction;
//! - with a WHERE, when the client fetches in pieces (`max_rows > 0`), or
//!   when the storage would answer the WHERE by a collection scan anyway:
//!   the streamed read is a collection scan, which an indexed lookup should
//!   not be traded for when the whole result is wanted at once.
//!
//! A cancel and `statement_timeout` are checked before each batch: the
//! thread sends the error in place of the next rows, and the Execute that
//! reaches it fails with 57014 as the statement would have. The timeout
//! counts the reader's working time only (PostgreSQL times each Execute, so
//! a client's pause between two fetches is not the statement running). A
//! cancel that arrives while the client is idle between two fetches is seen
//! at the next one -- PostgreSQL would ignore it, there being no statement
//! running at that moment.

use super::*;

/// Rows per hand-off, and how many hand-offs may wait in the channel.
const BATCH: usize = 256;
const IN_FLIGHT: usize = 2;

/// May the next statement be streamed: never, only without a WHERE,
/// whatever its WHERE (see the module doc), or only as a join is, whose rows
/// are read before the statement returns (`allow_join_stream`).
pub(crate) const STREAM_NEVER: u8 = 0;
pub(crate) const STREAM_UNFILTERED: u8 = 1;
pub(crate) const STREAM_ANY: u8 = 2;
pub(crate) const STREAM_JOINS: u8 = 3;

type Job = Box<dyn FnOnce() + Send>;

/// A reader thread's way to be given its next job, or `None` to end.
type Reader = std::sync::mpsc::Sender<Option<Job>>;

/// Idle reader threads, each waiting on its own job channel: a portal reuses
/// one rather than paying a thread start for every streamed SELECT (a small
/// result's whole cost is otherwise mostly the spawn).
fn idle_readers() -> &'static std::sync::Mutex<Vec<Reader>> {
    static IDLE: std::sync::OnceLock<std::sync::Mutex<Vec<Reader>>> = std::sync::OnceLock::new();
    IDLE.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// End the reader threads that are idle now.
pub(crate) fn end_idle_readers() {
    for reader in idle_readers()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
    {
        // One already gone needs no telling.
        let _ = reader.send(None);
    }
}

/// At most this many reader threads wait idle; more are let go.
const MAX_IDLE_READERS: usize = 16;

/// Run `job` on a reader thread: an idle one, or a new one that parks itself
/// when the job is done.
fn run_on_reader(job: Job) -> std::io::Result<()> {
    let mut job = Some(job);
    loop {
        let idle = idle_readers()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop();
        let Some(worker) = idle else { break };
        match worker.send(job.take()) {
            Ok(()) => return Ok(()),
            // That worker is gone: take the job back and try another.
            Err(std::sync::mpsc::SendError(back)) => job = back,
        }
    }
    let (tx, rx) = std::sync::mpsc::channel::<Option<Job>>();
    tx.send(job.take())
        .map_err(|_| std::io::Error::other("reader channel closed"))?;
    // The reader compares and keys values for the connection that starts it,
    // so it takes that thread's BinData order (`server::mark_bytea_order`).
    let order = secantus_core::order::bindata_order();
    std::thread::Builder::new()
        .name("secantusd-pg-portal".into())
        .spawn(move || {
            secantus_core::order::set_thread_bindata_order(order);
            while let Ok(Some(job)) = rx.recv() {
                job();
                let mut idle = idle_readers().lock().unwrap_or_else(|e| e.into_inner());
                if idle.len() >= MAX_IDLE_READERS {
                    return;
                }
                idle.push(tx.clone());
            }
        })?;
    Ok(())
}

/// The rows past which a DISTINCT with no ORDER BY is streamed (sorted)
/// rather than held whole for the HashAggregate's order.
const STREAM_DISTINCT_ROWS: usize = 200_000;

impl PgHandler {
    /// Set by an extended Execute before it runs its statement: may the
    /// SELECT it plans be streamed? (`STREAM_*`; armed after planning, for a
    /// top-level SELECT only.)
    pub(crate) fn allow_portal_stream(&self, max_rows: usize) {
        let in_block = self
            .in_transaction
            .load(std::sync::atomic::Ordering::Relaxed);
        let group = self
            .implicit_extended
            .load(std::sync::atomic::Ordering::Relaxed);
        let clean = self
            .txn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_none_or(|h| !h.has_written());
        let failed = self.txn_failed.load(std::sync::atomic::Ordering::Relaxed);
        self.stream_in_block
            .store(in_block, std::sync::atomic::Ordering::Relaxed);
        let mode = if in_block && !failed {
            // Inside a block the portal reads through the block's own
            // transaction, one batch per fetch (`BlockScan`).
            if max_rows > 0 {
                STREAM_ANY
            } else {
                STREAM_UNFILTERED
            }
        } else if !in_block && group && clean && self.read_committed_default() {
            if max_rows > 0 {
                STREAM_ANY
            } else {
                STREAM_UNFILTERED
            }
        } else {
            STREAM_NEVER
        };
        self.stream_request
            .store(mode, std::sync::atomic::Ordering::Relaxed);
    }

    /// Set by a simple Query of ONE statement that runs no user code, before
    /// it runs: outside any transaction (no block, no extended group open)
    /// at READ COMMITTED, the SELECT it plans may stream on a reader thread
    /// of its own snapshot -- the statement's snapshot, as PostgreSQL's --
    /// and pgwire sends its rows as they arrive instead of the whole result
    /// being built first. Without a WHERE, or with one the storage would
    /// answer by a collection scan (`STREAM_UNFILTERED`): the whole result
    /// is wanted at once, so an indexed lookup is not traded for the
    /// reader's collection scan.
    pub(crate) fn allow_simple_stream(&self) {
        let idle = self.txn.lock().unwrap_or_else(|e| e.into_inner()).is_none();
        let in_block = self
            .in_transaction
            .load(std::sync::atomic::Ordering::Relaxed);
        let failed = self.txn_failed.load(std::sync::atomic::Ordering::Relaxed);
        // Batch 64: inside a block the SELECT streams through the block's
        // own transaction, a batch each time pgwire polls the response
        // (`BlockScan`, as an extended portal in a block) -- the response is
        // sent in full before the next message is read, and any statement
        // first drains a scan still open (`drain_block_scans`). Batch 65:
        // under READ COMMITTED too. The statement's snapshot is then the
        // block's own -- refreshed for it, or the block moved onto a fresh
        // one (`with_isolation_judged`) -- which the scan reads through;
        // a statement that instead runs APART from the block, in a fresh
        // transaction that ends when it returns (`read_apart`), keeps the
        // materialised path (`running_apart`, checked in
        // `try_stream_select`): a scan polled later would read the block's
        // older snapshot, which is what the first version of batch 64 did.
        if in_block && !idle && !failed {
            self.stream_in_block
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.stream_request
                .store(STREAM_UNFILTERED, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        let mode = if idle
            && !self
                .in_transaction
                .load(std::sync::atomic::Ordering::Relaxed)
            && !self
                .implicit_extended
                .load(std::sync::atomic::Ordering::Relaxed)
            && !self.txn_failed.load(std::sync::atomic::Ordering::Relaxed)
            && self.read_committed_default()
        {
            STREAM_UNFILTERED
        } else {
            STREAM_NEVER
        };
        self.stream_in_block
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.stream_request
            .store(mode, std::sync::atomic::Ordering::Relaxed);
    }

    /// Set by a simple Query of one statement that reads several relations,
    /// before it runs in a transaction of its own (`reads_several`). That
    /// transaction ends when the statement returns, so no scan may be left
    /// for pgwire to poll; a join is read by then (`stream_join`), in bounded
    /// memory and no further than its LIMIT.
    pub(crate) fn allow_join_stream(&self) {
        self.stream_in_block
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.stream_request
            .store(STREAM_JOINS, std::sync::atomic::Ordering::Relaxed);
    }

    /// The SELECT as a streamed result, or `None` to run it as before.
    pub(crate) fn try_stream_select(
        &self,
        sel: &secantus_pgplan::Select,
        env: &RowEnv,
    ) -> PgWireResult<Option<Response>> {
        let _hint = crate::am_ssi::hint_select(sel);
        let mode = self
            .stream_portal
            .swap(STREAM_NEVER, std::sync::atomic::Ordering::Relaxed);
        // A WHERE the storage would answer by an index keeps that route when
        // the whole result is wanted at once; one it would answer by a
        // collection scan anyway streams (batch 63) -- the reader's scan is
        // the same read, in bounded memory.
        // Batch 64: an indexed WHERE streams too -- the reader walks the
        // same index route a batch at a time (`scan_routed_batches`), so no
        // cardinality estimate is needed. A primary-key point lookup alone
        // keeps the direct path: one row, and a reader thread would only
        // add its hand-off.
        // Inside a block the scan reads through the block's transaction
        // by collection scan (`BlockScan`), so there an indexed WHERE keeps
        // the index route when the whole result is wanted at once.
        let block_indexed = mode == STREAM_UNFILTERED
            && self
                .stream_in_block
                .load(std::sync::atomic::Ordering::Relaxed)
            && !sel.filter.is_empty()
            && !matches!(
                self.storage
                    .explain_plan(self.db(), &sel.table, &sel.filter),
                Ok(secantus_storage::ExplainPlan::CollScan)
            );
        // A READ COMMITTED statement running apart from its block reads in
        // a transaction that ends when it returns: materialised.
        if self
            .stream_in_block
            .load(std::sync::atomic::Ordering::Relaxed)
            && self
                .running_apart
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.stream_in_block
                .store(false, std::sync::atomic::Ordering::Relaxed);
            return Ok(None);
        }
        // A join (batch 65): read now, on this thread, in bounded memory
        // (`stream_join`).
        if mode != STREAM_NEVER && (sel.sub.is_some() || sel.join.is_some()) {
            self.stream_in_block
                .store(false, std::sync::atomic::Ordering::Relaxed);
            return self.try_stream_join_select(sel, env);
        }
        if mode == STREAM_NEVER
            || mode == STREAM_JOINS
            || block_indexed
            || (mode == STREAM_UNFILTERED && self.primary_key_point(sel))
        {
            return Ok(None);
        }
        // An ORDER BY of stored columns is sorted in bounded memory
        // (`external_sort`): outside a block by the reader thread, inside
        // one at the portal's first fetch through the block's transaction.
        let Some(def) = self.streamable(sel, true) else {
            return Ok(None);
        };
        // A `DECLARE CURSOR` capture needs the rows as they are encoded on
        // this thread.
        if self
            .cursor_capture
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Ok(None);
        }
        self.stream_select_of(sel, &def, env)
    }

    /// Is `sel`'s WHERE an equality (or `IN` list) on the `_id` field alone,
    /// which the storage answers by a point lookup?
    fn primary_key_point(&self, sel: &secantus_pgplan::Select) -> bool {
        if sel.filter.len() != 1 {
            return false;
        }
        match sel.filter.get("_id") {
            Some(Bson::Document(d)) => {
                d.len() == 1 && (d.contains_key("$eq") || d.contains_key("$in"))
            }
            Some(_) => true,
            None => false,
        }
    }

    /// The table definition of `sel` when it is a plain read of one stored
    /// table that can be streamed (see the module doc), else `None`.
    fn streamable(&self, sel: &secantus_pgplan::Select, sorted: bool) -> Option<TableDef> {
        self.streamable_with(sel, sorted, false)
    }

    /// `streamable`, `residual_ok` when the reader tests a per-row WHERE
    /// itself (a cursor's, `CursorTail::residual`).
    fn streamable_with(
        &self,
        sel: &secantus_pgplan::Select,
        sorted: bool,
        residual_ok: bool,
    ) -> Option<TableDef> {
        // A `FOR UPDATE` locks the rows it returns, which the reader
        // thread's own session could not do for this transaction.
        let plain = sel.lock.is_none()
            && sel.lock_clauses.is_empty()
            && sel.sub.is_none()
            && sel.join.is_none()
            && sel.series.is_none()
            && sel.windows.is_empty()
            && (sel.order.is_empty() || sorted)
            && (sel.distinct == secantus_pgplan::Distinct::None || sorted)
            && (sel.residual.is_none() || residual_ok)
            && sel.casts.iter().all(Option::is_none)
            && sel.offset >= 0
            // WITH TIES reads past the LIMIT, which the streamed sort's
            // top-k has already dropped.
            && !sel.with_ties
            && !sel.table.is_empty()
            && Self::virtual_table(&sel.table).is_none();
        if !plain || self.choose_nearest(sel) {
            return None;
        }
        let def = self.lookup(&sel.table)?;
        // A sequence read as a relation, and anything of a type this
        // session resolves from its own catalog, keep the materialised path.
        let builtin = def.columns.iter().all(|c| {
            secantus_pgplan::pgtypes::oid_of_name(&c.pg_type).is_some()
                    // A vector is read and ordered by its value alone.
                    || secantus_pgplan::vector::is_vector_type(&c.pg_type)
        });
        if !builtin || def.column("is_called").is_some() || def.temp {
            return None;
        }
        self.stream_order(sel, &def)?;
        Some(def)
    }

    /// The order a streamed `sel` is sorted in, and the fields its DISTINCT
    /// (or DISTINCT ON) de-duplicates on, or `None` when it cannot stream.
    ///
    /// A DISTINCT is sorted on its ORDER BY and then on every output field,
    /// so equal rows meet and the first of each run is kept
    /// (`external_sort::sort_runs_with`): the sort-based DISTINCT
    /// PostgreSQL's planner also uses, in bounded memory. Without an ORDER
    /// BY its rows come out in that field order, which PostgreSQL leaves
    /// unspecified too. A DISTINCT ON's keys lead its ORDER BY (PostgreSQL
    /// requires it), or are the order when there is none.
    pub(crate) fn stream_order(
        &self,
        sel: &secantus_pgplan::Select,
        def: &TableDef,
    ) -> Option<(Vec<OrderKey>, Option<Vec<String>>)> {
        let (order, mut dedup) = self.stream_order_of(sel, def)?;
        // A timestamp is its millisecond date plus the hidden
        // sub-millisecond companion (present only when non-zero, as every
        // write path keeps it), so the companion is part of a DISTINCT's
        // identity; the sort already orders equal dates by it
        // (`compare_rows`), so equal timestamps meet.
        let stamp = |f: &str| {
            def.columns.iter().any(|c| {
                c.field() == f
                    && matches!(
                        secantus_pgplan::pgtypes::oid_of_name(&c.pg_type),
                        Some(1114 | 1184)
                    )
            })
        };
        if let Some(fields) = dedup.as_mut() {
            let extra: Vec<String> = fields
                .iter()
                .filter(|f| stamp(f))
                .map(|f| secantus_pgplan::companion_field(f))
                .filter(|c| !fields.contains(c))
                .collect();
            fields.extend(extra);
        }
        Some((order, dedup))
    }

    fn stream_order_of(
        &self,
        sel: &secantus_pgplan::Select,
        def: &TableDef,
    ) -> Option<(Vec<OrderKey>, Option<Vec<String>>)> {
        let asc = |f: &str| OrderKey {
            junk: false,
            field: f.to_string(),
            ascending: true,
            nulls: secantus_pgplan::Nulls::Last,
            jsonb: false,
            bpchar: false,
            expr: None,
        };
        // A column keeping its `bpchar` value as written holds `'xy '` and
        // `'xy'` apart, which `bpchareq` does not, and the streamed
        // de-duplication compares stored values: such a DISTINCT is
        // materialised, which compares by `typed_ident` (RP-693).
        let as_written = |f: &String| {
            def.columns
                .iter()
                .any(|c| c.field() == *f && c.keeps_written_bpchar())
        };
        match &sel.distinct {
            secantus_pgplan::Distinct::None => Some((sel.order.clone(), None)),
            secantus_pgplan::Distinct::All if sel.columns.iter().any(|(_, f)| as_written(f)) => {
                None
            }
            secantus_pgplan::Distinct::On(keys) if keys.iter().any(as_written) => None,
            // A DISTINCT with no ORDER BY comes out in the HashAggregate's
            // order, which the materialised path reproduces (RP-028); a
            // sort would hand back the rows ordered. Streamed only past the
            // size where holding the rows costs more than the order is
            // worth.
            secantus_pgplan::Distinct::All
                if sel.order.is_empty()
                    && self
                        .storage
                        .count_matching(self.db(), &sel.table, &Document::new(), None)
                        .is_ok_and(|n| n <= STREAM_DISTINCT_ROWS) =>
            {
                None
            }
            secantus_pgplan::Distinct::All => {
                // The identity is the stored value, except for a tsvector /
                // tsquery, whose output the materialised path reassembles
                // from a document when the Python server wrote it: there the
                // identity is its TEXT, computed per row into a hidden field
                // (`fts_text_key`) that the sort and the de-duplication use
                // in the column's place (batch 64).
                let schema = self.row_schema(def, &sel.columns, &sel.casts);
                let mut fields: Vec<String> = Vec::new();
                let mut order = sel.order.clone();
                for (i, (_, f)) in sel.columns.iter().enumerate() {
                    let fts = schema.get(i).is_some_and(|c| {
                        let t = c.datatype();
                        *t == Type::TS_VECTOR || *t == Type::TSQUERY
                    });
                    if fts {
                        // An ORDER BY of the column itself sorts by the
                        // stored value, which would keep equal texts of two
                        // spellings apart: materialised, as before.
                        if sel.order.iter().any(|k| k.expr.is_none() && k.field == *f) {
                            return None;
                        }
                        let key = fts_text_key(i, f);
                        fields.push(key.field.clone());
                        if !order.iter().any(|k| k.field == key.field) {
                            order.push(key);
                        }
                        continue;
                    }
                    fields.push(f.clone());
                    if !order.iter().any(|k| k.expr.is_none() && k.field == *f) {
                        order.push(asc(f));
                    }
                }
                Some((order, Some(fields)))
            }
            secantus_pgplan::Distinct::On(keys) => {
                let stored = |k: &String| def.columns.iter().any(|c| c.field() == *k);
                if !keys.iter().all(stored) {
                    return None;
                }
                if sel.order.is_empty() {
                    return Some((keys.iter().map(|k| asc(k)).collect(), Some(keys.clone())));
                }
                let lead = sel.order.get(..keys.len())?;
                let leads = lead
                    .iter()
                    .all(|k| k.expr.is_none() && keys.contains(&k.field))
                    && keys.iter().all(|k| lead.iter().any(|o| o.field == *k));
                leads.then(|| (sel.order.clone(), Some(keys.clone())))
            }
        }
    }

    /// `sel` (see `streamable`) as a streamed result.
    fn stream_select_of(
        &self,
        sel: &secantus_pgplan::Select,
        def: &TableDef,
        env: &RowEnv,
    ) -> PgWireResult<Option<Response>> {
        let schema = Arc::new(self.row_schema(def, &sel.columns, &sel.casts));
        let fields: Vec<String> = sel.columns.iter().map(|(_, f)| f.clone()).collect();
        let in_block = self
            .stream_in_block
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        let Some((mut order, dedup)) = self.stream_order(sel, def) else {
            return Ok(None);
        };
        // The few rows an ORDER BY with a LIMIT returns, off an index.
        if dedup.is_none() && sel.limit.is_some() && !order.is_empty() {
            let first = if in_block {
                self.in_open_transaction(|| self.first_rows_of(sel))?
            } else {
                self.first_rows_of(sel)?
            };
            if let Some(first) = first {
                let mut docs = first
                    .iter()
                    .map(|b| crate::decode_row(b))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| Self::storage_err("could not decode a row", e))?;
                crate::sort_rows(&mut docs, &order);
                let count = |n: i64| usize::try_from(n.max(0)).unwrap_or(usize::MAX);
                let docs: Vec<PgWireResult<Document>> = docs
                    .into_iter()
                    .skip(count(sel.offset))
                    .take(sel.limit.map_or(usize::MAX, count))
                    .map(Ok)
                    .collect();
                self.streamed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                return Ok(Some(Response::Query(self.project_stream(
                    stream::iter(docs).boxed(),
                    schema,
                    fields,
                    sel.casts.clone(),
                    env,
                ))));
            }
        }
        // An unordered scan of a heap whose tuples have moved reads them in
        // ctid order, as a sequential scan does (RP-192): sorted in bounded
        // memory like any ORDER BY.
        let seq = self.collection_scan(&sel.table, &sel.filter);
        // A sequential scan prunes the pages it reads (RP-193).
        if seq && !in_block {
            self.prune_pages(&sel.table, None)?;
        }
        // The order the scan PostgreSQL's planner picks reads them in
        // (RP-028), as in `in_scan_order`: a sequential or bitmap heap
        // scan's is the heap's -- a bitmap's reaches a HOT-updated row at
        // its chain's root, which only the materialised read reorders --
        // and a B-tree index scan's is the index's, ties in heap order.
        let mut priced = false;
        if order.is_empty() && !sel.filter.is_empty() && self.has_heap(&sel.table) {
            use crate::serializable::{PricedScan, ScanIndex};
            let scan = self
                .client_scan(&sel.table, &sel.filter, Some(sel))
                .or_else(|| self.executor_scan(&sel.table, &sel.filter));
            match scan {
                Some(PricedScan::Seq) => {
                    priced = true;
                    if !seq || self.heap_scan_disordered(&sel.table) {
                        order.push(crate::heap::ctid_order_key());
                    }
                }
                Some(PricedScan::Bitmap(_)) => {
                    if self.heap_has_hot(&sel.table) {
                        return Ok(None);
                    }
                    priced = true;
                    if !seq || self.heap_scan_disordered(&sel.table) {
                        order.push(crate::heap::ctid_order_key());
                    }
                }
                Some(PricedScan::Index(ScanIndex::Btree(shape))) => {
                    if let Some(keys) = shape.order_keys(def) {
                        priced = true;
                        order.extend(keys);
                        order.push(crate::heap::ctid_order_key());
                    }
                }
                Some(PricedScan::Index(ScanIndex::Hash(_)) | PricedScan::Am(..)) | None => {}
            }
        }
        if !priced && order.is_empty() && seq && self.heap_scan_disordered(&sel.table) {
            order.push(crate::heap::ctid_order_key());
        }
        let source: futures::stream::BoxStream<'static, PgWireResult<Vec<Document>>> = if in_block {
            self.block_scan_stream(sel, order, dedup)?
        } else if order.iter().any(|k| k.expr.is_some()) {
            // An ORDER BY expression is evaluated with this session's state,
            // which only this thread has installed: the rows are read and
            // sorted here, now, in bounded memory, and handed out of the
            // merge a batch per fetch.
            self.sorted_here(sel, order, dedup)?
        } else {
            let rx = self.spawn_portal_reader(sel, order, dedup)?;
            futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            })
            .boxed()
        };
        let source = source.flat_map(|item| match item {
            Ok(docs) => stream::iter(docs.into_iter().map(Ok)).boxed(),
            Err(e) => stream::iter(vec![Err(e)]).boxed(),
        });
        self.streamed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(Some(Response::Query(self.project_stream(
            source.boxed(),
            schema,
            fields,
            sel.casts.clone(),
            env,
        ))))
    }

    /// `sel`'s rows read and sorted on this thread (outside a block), then
    /// handed out of the merge a batch at a time.
    /// `work_mem` and `sel`'s Sort tuple, for its unbounded ORDER BY over
    /// its table: the sort then spills and merges as PostgreSQL's
    /// tuplesort does, and leaves tied rows where it does (RP-2127).
    /// `None` with a LIMIT, which bounds the sort, or no ORDER BY.
    fn sort_tuple(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<(usize, crate::join_analyze::SortTuple)> {
        if sel.order.is_empty() || sel.limit.is_some() {
            return None;
        }
        let def = self.lookup(&sel.table)?;
        Some((
            self.kb_setting("work_mem", 4096),
            crate::join_analyze::SortTuple::of(sel, &def, false)?,
        ))
    }

    fn sorted_here(
        &self,
        sel: &secantus_pgplan::Select,
        order: Vec<OrderKey>,
        dedup: Option<Vec<String>>,
    ) -> PgWireResult<futures::stream::BoxStream<'static, PgWireResult<Vec<Document>>>> {
        let skip = usize::try_from(sel.offset).unwrap_or(0);
        let left = sel
            .limit
            .map(|l| usize::try_from(l.max(0)).unwrap_or(usize::MAX));
        let mut stopped: Option<PgWireError> = None;
        let mut failed: Option<PgWireError> = None;
        let keys = order.clone();
        let scan_stat = self.scan_stat_of(&sel.table, &sel.filter, true);
        self.ssi_scan(&sel.table, &sel.filter)?;
        let mut scanned_rows = 0i64;
        let heap_order = self.heap_scan_disordered(&sel.table);
        let sorted = crate::external_sort::sort_runs_with(
            |sink| {
                let mut scan = |sink: &mut dyn FnMut(Vec<Vec<u8>>) -> bool| {
                    self.storage
                        .scan_routed_batches(self.db(), &sel.table, &sel.filter, BATCH, |blobs| {
                            if let Err(e) = self.check_cancel() {
                                stopped = Some(e);
                                return false;
                            }
                            scanned_rows += blobs.len() as i64;
                            sink(blobs)
                        })
                        .map_err(|e| e.to_string())
                };
                if heap_order {
                    crate::external_sort::in_heap_order(scan, sink, BATCH)
                } else {
                    scan(sink)
                }
            },
            &order,
            skip,
            left,
            BATCH,
            dedup,
            self.sort_tuple(sel),
            &mut |d| compute_order_keys(&keys, d, &mut failed),
        );
        if let Some(s) = scan_stat {
            s.finish(scanned_rows);
        }
        if let Some(e) = stopped.or(failed) {
            return Err(e);
        }
        let sorted = sorted.map_err(crate::external_sort::error)?;
        Ok(self.sorted_stream(sorted))
    }

    /// Rows already sorted (or gathered) on this thread, handed out of the
    /// merge a batch per poll.
    pub(crate) fn sorted_stream(
        &self,
        sorted: crate::external_sort::Sorted,
    ) -> futures::stream::BoxStream<'static, PgWireResult<Vec<Document>>> {
        let backend = self.backend.clone();
        futures::stream::unfold(Some(sorted), move |state| {
            let backend = backend.clone();
            async move {
                let mut sorted = state?;
                let out = crate::blocking_wait(|| -> PgWireResult<Vec<Document>> {
                    if backend.terminate.load(std::sync::atomic::Ordering::Relaxed) {
                        return Err(PgHandler::admin_shutdown());
                    }
                    if backend.cancelled() {
                        return Err(PgHandler::query_canceled());
                    }
                    sorted.next_batch().map_err(crate::external_sort::error)
                });
                match out {
                    Ok(docs) if docs.is_empty() => None,
                    Ok(docs) => Some((Ok(docs), Some(sorted))),
                    Err(e) => Some((Err(e), None)),
                }
            }
        })
        .boxed()
    }

    /// Start the thread that reads `sel`'s rows and hands them over.
    fn spawn_portal_reader(
        &self,
        sel: &secantus_pgplan::Select,
        order: Vec<OrderKey>,
        dedup: Option<Vec<String>>,
    ) -> PgWireResult<tokio::sync::mpsc::Receiver<PgWireResult<Vec<Document>>>> {
        let (tx, rx) = tokio::sync::mpsc::channel::<PgWireResult<Vec<Document>>>(IN_FLIGHT);
        let storage = self.storage.clone();
        let db = self.db().to_string();
        let table = sel.table.clone();
        let filter = sel.filter.clone();
        let mut skip = usize::try_from(sel.offset).unwrap_or(0);
        let mut left = sel
            .limit
            .map(|l| usize::try_from(l.max(0)).unwrap_or(usize::MAX));
        let backend = self.backend.clone();
        let scan_stat = self.scan_stat(&table, &filter);
        let sort_tuple = self.sort_tuple(sel);
        let heap_order = self.heap_scan_disordered(&sel.table);
        self.ssi_scan(&table, &filter)?;
        // `statement_timeout` counts the time the statement WORKS, not the
        // time the client takes between two Executes of a suspended portal
        // (PostgreSQL times each Execute): the reader's budget is what is left
        // of the statement's, spent only while it reads.
        let budget = self
            .backend
            .deadline
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|d| d.saturating_duration_since(std::time::Instant::now()));
        run_on_reader(Box::new(move || {
            if left == Some(0) {
                return;
            }
            let mut worked = std::time::Duration::ZERO;
            let mut since = std::time::Instant::now();
            let stop = |tx: &tokio::sync::mpsc::Sender<PgWireResult<Vec<Document>>>,
                        worked: std::time::Duration| {
                let err = if backend.terminate.load(std::sync::atomic::Ordering::Relaxed) {
                    Some(PgHandler::admin_shutdown())
                } else if backend.cancelled() {
                    Some(PgHandler::query_canceled())
                } else if budget.is_some_and(|b| worked >= b) {
                    Some(PgHandler::user_error(
                        "57014",
                        "canceling statement due to statement timeout".into(),
                    ))
                } else {
                    None
                };
                // The receiver may already be gone (the portal was
                // closed): then nobody is waiting for the error either.
                err.map(|e| tx.blocking_send(Err(e)).is_ok())
            };
            if !order.is_empty() {
                // An ORDER BY: every row is read before the first goes out,
                // sorted in bounded memory (`external_sort`).
                let stopped = std::cell::Cell::new(false);
                let worked = std::cell::Cell::new(worked);
                let since = std::cell::Cell::new(since);
                // Work since the last hand-off; `false` once stopped.
                let tick = || {
                    worked.set(worked.get() + since.get().elapsed());
                    since.set(std::time::Instant::now());
                    if stop(&tx, worked.get()).is_some() {
                        stopped.set(true);
                    }
                    !stopped.get()
                };
                let scanned_rows = std::cell::Cell::new(0i64);
                // A heap read in ctid order stops where a LIMIT is met.
                let mut limit_left = left.filter(|_| ctid_order_only(&order));
                let mut stopped_at: Option<i64> = None;
                let sorted = crate::external_sort::sort_runs_with(
                    |sink| {
                        let scan = |sink: &mut dyn FnMut(Vec<Vec<u8>>) -> bool| {
                            storage
                                .scan_routed_batches(&db, &table, &filter, BATCH, |blobs| {
                                    scanned_rows.set(scanned_rows.get() + blobs.len() as i64);
                                    tick() && sink(blobs)
                                })
                                .map_err(|e| e.to_string())
                        };
                        if heap_order {
                            crate::external_sort::in_heap_order(scan, sink, BATCH)
                        } else {
                            scan(sink)
                        }
                    },
                    &order,
                    skip,
                    left,
                    BATCH,
                    dedup,
                    sort_tuple,
                    &mut |_| Ok(()),
                )
                .and_then(|mut sorted| loop {
                    let docs = sorted.next_batch()?;
                    if let Some(n) = limit_left.as_mut() {
                        *n = n.saturating_sub(docs.len());
                        if *n == 0 && !docs.is_empty() {
                            stopped_at = docs.last().and_then(crate::heap::ctid_of);
                        }
                    }
                    if docs.is_empty() || !tick() {
                        return Ok(());
                    }
                    if tx.blocking_send(Ok(docs)).is_err() {
                        return Ok(());
                    }
                    // Waiting for the client to fetch is not work.
                    since.set(std::time::Instant::now());
                });
                if let Some(s) = scan_stat {
                    let last = stopped_at.and_then(|c| {
                        crate::pgstat_sql::tuples_through(&storage, &db, &table, c).map(|n| (c, n))
                    });
                    s.finish_at(scanned_rows.get(), last);
                }
                if let Err(e) = sorted {
                    if !stopped.get() {
                        let _sent = tx.blocking_send(Err(crate::external_sort::error(e)));
                    }
                }
                return;
            }
            let mut scanned_rows = 0i64;
            // The tuple that completed the LIMIT, where the scan stopped.
            let mut stopped_at: Option<i64> = None;
            let scanned = storage.scan_routed_batches(&db, &table, &filter, BATCH, |blobs| {
                scanned_rows += blobs.len() as i64;
                worked += since.elapsed();
                since = std::time::Instant::now();
                if stop(&tx, worked).is_some() {
                    return false;
                }
                let mut docs = Vec::with_capacity(blobs.len());
                for blob in blobs {
                    if skip > 0 {
                        skip -= 1;
                        continue;
                    }
                    match decode_row(&blob) {
                        Ok(d) => docs.push(d),
                        Err(e) => {
                            let _sent = tx.blocking_send(Err(PgHandler::storage_err(
                                "could not decode a row",
                                e,
                            )));
                            return false;
                        }
                    }
                    if let Some(n) = left.as_mut() {
                        *n -= 1;
                        if *n == 0 {
                            stopped_at = docs.last().and_then(crate::heap::ctid_of);
                            break;
                        }
                    }
                }
                worked += since.elapsed();
                if !docs.is_empty() && tx.blocking_send(Ok(docs)).is_err() {
                    // The portal was dropped: stop reading.
                    return false;
                }
                // Waiting for the client to fetch is not work.
                since = std::time::Instant::now();
                left != Some(0)
            });
            if let Some(s) = scan_stat {
                let last = stopped_at.and_then(|c| {
                    crate::pgstat_sql::tuples_through(&storage, &db, &table, c).map(|n| (c, n))
                });
                s.finish_at(scanned_rows, last);
            }
            if let Err(e) = scanned {
                let _sent = tx.blocking_send(Err(PgHandler::storage_err("could not read", e)));
            }
        }))
        .map_err(|e| PgHandler::storage_err("could not start a portal reader", e))?;
        Ok(rx)
    }
}

/// A portal of a transaction BLOCK streamed through the block's own
/// transaction: the rows it has not yet handed out are read one batch per
/// fetch, on the block's session, so they see the block's snapshot and its
/// own uncommitted writes. A WiredTiger session may be used by one thread
/// at a time, not only by one thread, so each batch is read on whichever
/// thread polls the portal, holding the block's transaction lock.
///
/// The portal's snapshot is the one its statement ran in. Any other
/// statement of the block would refresh that snapshot (READ COMMITTED) or
/// write, so before one runs, every open block scan reads its rest into
/// memory (`drain_block_scans`): the result is then exactly what it would
/// have been, and memory is bounded whenever the client fetches the portal
/// without interleaving other statements -- the cursor-fetch pattern
/// (pgjdbc's `setFetchSize`) this exists for.
#[derive(Clone)]
pub(crate) struct BlockScan {
    db: String,
    table: String,
    filter: Document,
    /// Resume after this RecordId (`None`: from the start).
    after: Option<secantus_storage::RecordId>,
    /// The collection is exhausted (or OFFSET / LIMIT is satisfied).
    done: bool,
    /// Rows read by a drain, handed out before anything else.
    pending: std::collections::VecDeque<Document>,
    skip: usize,
    left: Option<usize>,
    /// The ORDER BY (stored columns only); empty for scan order.
    order: Vec<OrderKey>,
    /// With an ORDER BY: the rows sorted in bounded memory
    /// (`external_sort`), read whole at the first batch.
    sorted: Option<Arc<Mutex<crate::external_sort::Sorted>>>,
    /// A DISTINCT's fields (`stream_order`).
    dedup: Option<Vec<String>>,
    /// `work_mem` and the Sort's tuple, for an unbounded sort (RP-2127).
    sort_tuple: Option<(usize, crate::join_analyze::SortTuple)>,
    /// The heap's rows are out of insertion order: a sort reads them in
    /// ctid order, as its Seq Scan does (`external_sort::in_heap_order`).
    heap_order: bool,
    /// A portal's scan, counted once it ends (cursors' are not set).
    stat: Option<crate::pgstat_sql::ScanStat>,
    /// The stored rows read, and the ctid of the row that completed the
    /// LIMIT (RP-224).
    scanned: i64,
    stopped_at: Option<i64>,
    /// A WHERE that did not lower to `filter`, tested by an ordered scan
    /// before it sorts, and how many rows it kept.
    residual: Option<secantus_pgplan::ColumnExpr>,
    kept: usize,
}

/// Whether `order` is only a heap's ctid order (`ctid_order_key`), which a
/// sequential scan returns without sorting, so a LIMIT stops it.
fn ctid_order_only(order: &[OrderKey]) -> bool {
    matches!(order, [k] if k.field == "__sys_ctid" && k.expr.is_none())
}

/// Compute each ORDER BY expression into its synthetic field, as the
/// materialised path does before it sorts. The first error is kept in
/// `failed` with its SQLSTATE; the sort sees only that it stopped.
/// The hidden sort / DISTINCT key holding a tsvector / tsquery column's
/// TEXT (`compute_order_keys`): a value the Python server wrote is a
/// document, one this server wrote is that text already. The marker is a
/// `Casts` whose `source` names the stored field and whose chain is
/// [`FTS_TEXT`].
fn fts_text_key(i: usize, field: &str) -> OrderKey {
    OrderKey {
        junk: false,
        field: format!("__dfts{i}"),
        ascending: true,
        nulls: secantus_pgplan::Nulls::Last,
        jsonb: false,
        bpchar: false,
        expr: Some(secantus_pgplan::ColumnExpr::Casts {
            source: Some(field.to_string()),
            chain: vec![FTS_TEXT.to_string()],
        }),
    }
}

/// See [`fts_text_key`].
const FTS_TEXT: &str = "\u{0}fts_text";

/// The rows that `residual` is true of.
fn kept_by(
    residual: &secantus_pgplan::ColumnExpr,
    blobs: Vec<Vec<u8>>,
) -> PgWireResult<Vec<Vec<u8>>> {
    let mut kept = Vec::with_capacity(blobs.len());
    for blob in blobs {
        let row =
            decode_row(&blob).map_err(|e| PgHandler::storage_err("could not decode a row", e))?;
        let held = secantus_pgplan::apply_row_expr(residual, &row);
        if held.map_err(|e| PgHandler::err(&e))? == Bson::Boolean(true) {
            kept.push(blob);
        }
    }
    Ok(kept)
}

pub(crate) fn compute_order_keys(
    order: &[OrderKey],
    d: &mut Document,
    failed: &mut Option<PgWireError>,
) -> Result<(), String> {
    for key in order {
        let Some(expr) = key.expr.as_ref() else {
            continue;
        };
        if let secantus_pgplan::ColumnExpr::Casts {
            source: Some(field),
            chain,
        } = expr
        {
            if chain.len() == 1 && chain[0] == FTS_TEXT {
                let v = match d.get(field) {
                    Some(v) => secantus_pgplan::fts::python_text(v)
                        .map(Bson::String)
                        .unwrap_or_else(|| v.clone()),
                    None => Bson::Null,
                };
                d.insert(key.field.clone(), v);
                continue;
            }
        }
        match secantus_pgplan::sort_key_value(expr, d) {
            Ok(v) => {
                d.insert(key.field.clone(), v);
            }
            Err(e) => {
                *failed = Some(PgHandler::err(&e));
                return Err("an ORDER BY expression failed".into());
            }
        }
    }
    Ok(())
}

impl BlockScan {
    /// Read the next batch on the CURRENT session (inside the block's
    /// transaction), applying OFFSET and LIMIT. `check` is called between
    /// batches read from storage (a cancel, a terminate).
    fn read_batch(
        &mut self,
        storage: &Storage,
        check: &dyn Fn() -> PgWireResult<()>,
    ) -> PgWireResult<Vec<Document>> {
        if !self.order.is_empty() {
            return self.read_sorted_batch(storage, check);
        }
        let mut docs = Vec::new();
        while docs.is_empty() && !self.done {
            let (blobs, next) = storage
                .scan_batch_after(
                    &self.db,
                    &self.table,
                    &self.filter,
                    self.after.clone(),
                    BATCH,
                )
                .map_err(|e| PgHandler::storage_err("could not read", e))?;
            self.scanned += blobs.len() as i64;
            let finished = next.is_none();
            self.after = next;
            if finished {
                self.done = true;
            }
            for blob in blobs {
                if self.skip > 0 {
                    self.skip -= 1;
                    continue;
                }
                docs.push(
                    decode_row(&blob)
                        .map_err(|e| PgHandler::storage_err("could not decode a row", e))?,
                );
                if let Some(n) = self.left.as_mut() {
                    *n -= 1;
                    if *n == 0 {
                        self.stopped_at = docs.last().and_then(crate::heap::ctid_of);
                        self.done = true;
                        break;
                    }
                }
            }
        }
        if self.done {
            self.count_scan(storage);
        }
        Ok(docs)
    }

    /// An ordered scan's next batch: the first reads every row of the
    /// snapshot into sorted runs (spilled past `external_sort`'s run size,
    /// so memory stays bounded), the rest are handed out of their merge.
    fn read_sorted_batch(
        &mut self,
        storage: &Storage,
        check: &dyn Fn() -> PgWireResult<()>,
    ) -> PgWireResult<Vec<Document>> {
        if self.done {
            return Ok(Vec::new());
        }
        self.prime(storage, check)?;
        let docs = self
            .sorted
            .as_ref()
            .expect("set by prime")
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_batch()
            .map_err(crate::external_sort::error)?;
        if ctid_order_only(&self.order) {
            if let Some(n) = self.left.as_mut() {
                *n = n.saturating_sub(docs.len());
                if *n == 0 && !docs.is_empty() {
                    self.stopped_at = docs.last().and_then(crate::heap::ctid_of);
                }
            }
        }
        if docs.is_empty() {
            self.done = true;
            self.sorted = None;
            self.count_scan(storage);
        }
        Ok(docs)
    }

    /// Read every row into the sorted runs, once (see `read_sorted_batch`).
    fn prime(
        &mut self,
        storage: &Storage,
        check: &dyn Fn() -> PgWireResult<()>,
    ) -> PgWireResult<()> {
        if self.sorted.is_none() && !self.done {
            let mut stopped: Option<PgWireError> = None;
            let mut failed: Option<PgWireError> = None;
            let order = self.order.clone();
            let heap_order = self.heap_order;
            let sorted = crate::external_sort::sort_runs_with(
                |sink| {
                    let mut scan = |sink: &mut dyn FnMut(Vec<Vec<u8>>) -> bool| {
                        let mut after = None;
                        loop {
                            if let Err(e) = check() {
                                stopped = Some(e);
                                return Ok(());
                            }
                            let (mut blobs, next) = storage
                                .scan_batch_after(&self.db, &self.table, &self.filter, after, BATCH)
                                .map_err(|e| e.to_string())?;
                            self.scanned += blobs.len() as i64;
                            if let Some(residual) = &self.residual {
                                blobs = kept_by(residual, blobs).map_err(|e| {
                                    let text = e.to_string();
                                    stopped.get_or_insert(e);
                                    text
                                })?;
                                self.kept += blobs.len();
                            }
                            if !sink(blobs) || next.is_none() {
                                return Ok(());
                            }
                            after = next;
                        }
                    };
                    if heap_order {
                        crate::external_sort::in_heap_order(scan, sink, BATCH)
                    } else {
                        scan(sink)
                    }
                },
                &self.order,
                self.skip,
                self.left,
                BATCH,
                self.dedup.clone(),
                self.sort_tuple.clone(),
                &mut |d| compute_order_keys(&order, d, &mut failed),
            );
            if let Some(e) = stopped.or(failed) {
                return Err(e);
            }
            let sorted = sorted.map_err(crate::external_sort::error)?;
            self.sorted = Some(Arc::new(Mutex::new(sorted)));
        }
        Ok(())
    }
}

impl BlockScan {
    /// A scan of `sel`'s rows from the start, in `order` (`stream_order`).
    fn of(
        db: &str,
        sel: &secantus_pgplan::Select,
        order: Vec<OrderKey>,
        dedup: Option<Vec<String>>,
    ) -> Self {
        BlockScan {
            db: db.to_string(),
            table: sel.table.clone(),
            filter: sel.filter.clone(),
            after: None,
            done: sel.limit == Some(0),
            pending: std::collections::VecDeque::new(),
            skip: usize::try_from(sel.offset).unwrap_or(0),
            left: sel
                .limit
                .map(|l| usize::try_from(l.max(0)).unwrap_or(usize::MAX)),
            order,
            sorted: None,
            dedup,
            sort_tuple: None,
            heap_order: false,
            stat: None,
            scanned: 0,
            stopped_at: None,
            residual: None,
            kept: 0,
        }
    }

    /// The scan ended: count it, once (RP-224).
    fn count_scan(&mut self, storage: &Storage) {
        let Some(stat) = self.stat.take() else {
            return;
        };
        let last = self.stopped_at.and_then(|c| {
            crate::pgstat_sql::tuples_through(storage, &self.db, &self.table, c).map(|n| (c, n))
        });
        stat.finish_at(self.scanned, last);
    }
}

/// Rows a streamed cursor keeps behind its position, so a short step back
/// needs no re-read.
const KEEP_BEHIND: usize = BATCH;

/// A `DECLARE CURSOR` over a plain read of one table, read a batch per
/// FETCH through the block's transaction rather than all at DECLARE. Its
/// `CursorState` holds only a window of the rows (from `base + 1`); a step
/// back past the window reads the rows again from the start, which gives
/// the same rows because the snapshot is the DECLARE's: a FETCH / MOVE /
/// CLOSE keeps it, and any other statement first reads the cursor whole
/// (`drain_block_scans`), which is the materialised cursor the rest of the
/// server knows. So is a `WITH HOLD` cursor at COMMIT, as PostgreSQL
/// materialises one there.
pub(crate) struct CursorTail {
    /// Every row has been read (the window may still have dropped some, so
    /// the tail stays for a re-read from the start).
    exhausted: bool,
    scan: BlockScan,
    start: BlockScan,
    schema: Arc<Vec<FieldInfo>>,
    fields: Vec<String>,
    casts: Vec<Option<secantus_pgplan::ColumnExpr>>,
    env: RowEnv,
    /// A WHERE that did not lower to a filter, tested row by row as a
    /// FETCH reaches each row (RP-961).
    residual: Option<secantus_pgplan::ColumnExpr>,
    /// Rows the scan read that the residual has not tested yet.
    unfiltered: std::collections::VecDeque<Document>,
    /// Every row of the DECLARE's snapshot, once another statement made
    /// the cursor read them (`drain_block_scans`): a rewind reads them
    /// again, not the table.
    drained: Option<Arc<Vec<Document>>>,
}

impl CursorTail {
    /// Back to the cursor's first row.
    fn rewind(&mut self) {
        self.scan = self.start.clone();
        self.exhausted = false;
        self.unfiltered.clear();
        if let Some(drained) = &self.drained {
            self.unfiltered.extend(drained.iter().cloned());
            self.scan.done = true;
        }
    }
}

/// Drop the rows of a streamed cursor more than `KEEP_BEHIND` behind its
/// position.
pub(crate) fn trim_cursor(cursor: &mut CursorState) {
    let behind = usize::try_from(cursor.pos.max(1) - 1).unwrap_or(0);
    let drop_to = behind.saturating_sub(KEEP_BEHIND);
    if drop_to > cursor.base {
        let n = (drop_to - cursor.base).min(cursor.rows.len());
        cursor.drain_front(n);
    }
}

/// The rows of a `DECLARE CURSOR`'s query not computed yet (RP-744).
///
/// PostgreSQL's `PortalStart` only plans: the plan runs as the portal is
/// fetched, so a FETCH computes the rows it reaches and no others, and a
/// row no FETCH reaches never raises its error. The DECLARE keeps its
/// planned query unrun (`Unstarted`, RP-897); the first FETCH that needs a
/// row runs it in the snapshot the DECLARE took, and keeps the result's
/// row stream unpolled (`Running`), each row's select list computed when
/// the stream is pulled (`project_stream_into`). The rows computed so far
/// stay in the cursor, so moving back reads them again rather than
/// recomputing them.
pub(crate) enum PendingRows {
    /// The DECLARE's query, planned and not run.
    Unstarted {
        query: Box<Statement>,
        /// Whether the run arms the typed capture (`cursor_capture`).
        capture_typed: bool,
    },
    Running {
        rows: futures::stream::BoxStream<'static, PgWireResult<DataRow>>,
        /// The DECLARE armed the typed capture (`cursor_capture`) for its
        /// rows: each pull arms it again, around the rows it computes.
        capture_typed: bool,
        /// The select list left to the stream reads the database in the
        /// DECLARE's snapshot (`correlated::reads_portal_snapshot`): the
        /// rest is computed before another statement moves it.
        reads: bool,
        /// Each row's source row is kept with it, for a re-read to project
        /// it again (`reprojects`, RP-962).
        sources: bool,
    },
    /// The run failed when another statement of the block made it run
    /// before it moved the snapshot (`drain_block_scans`): the first FETCH
    /// that reaches a row raises it.
    Failed(PgWireError),
    /// A `UNION ALL`'s leaves, read in order as PostgreSQL's Append reads
    /// its subplans: a leaf runs when the one before it has ended (RP-896).
    Append(std::collections::VecDeque<PendingRows>),
    /// An Append leaf whose columns the set operation's unification
    /// converts: each row is converted to the Append's types as it is read,
    /// as the Result PostgreSQL puts over such a subplan does (RP-896).
    Converted {
        inner: Box<PendingRows>,
        conversion: Arc<LeafConversion>,
    },
}

/// How an Append leaf's rows become the Append's: the leaf's description,
/// the Append's, and the columns whose type differs.
pub(crate) struct LeafConversion {
    pub(crate) from: Vec<FieldInfo>,
    pub(crate) to: Arc<Vec<FieldInfo>>,
    pub(crate) columns: Vec<usize>,
    pub(crate) tz: secantus_pgplan::TimeZoneSetting,
    pub(crate) ds: secantus_pgplan::DateStyle,
    pub(crate) cenc: ClientEncoding,
}

impl LeafConversion {
    /// One leaf row, encoded in text in the leaf's description, as the
    /// Append's: each converted column read as its own type and cast to
    /// the Append's, as `set_op_rows` converts a whole side.
    fn convert(&self, row: &DataRow) -> PgWireResult<DataRow> {
        let cells = split_data_row(row);
        let mut values: Vec<Option<Bson>> = vec![None; cells.len()];
        for &i in &self.columns {
            let Some(Some(bytes)) = cells.get(i) else {
                continue;
            };
            let text = std::str::from_utf8(bytes).map_err(|e| {
                PgWireError::ApiError(Box::new(std::io::Error::other(e.to_string())))
            })?;
            let from = self.from[i].datatype();
            let Some(target) = PgHandler::planner_type_name(self.to[i].datatype()) else {
                continue;
            };
            values[i] = Some(if *from == Type::UNKNOWN {
                secantus_pgplan::cast_unknown_text_to(text, &target, &self.tz)
                    .map_err(|e| PgHandler::err(&e))?
            } else {
                let name = PgHandler::planner_type_name(from).unwrap_or_else(|| "text".into());
                let v = secantus_pgplan::cast_text_to(text, &name, &self.tz)
                    .map_err(|e| PgHandler::err(&e))?;
                // `bpchar` to a string type drops its padding (`rtrim1`).
                let v = match (v, from) {
                    (Bson::String(t), &Type::BPCHAR) => {
                        Bson::String(t.trim_end_matches(' ').to_string())
                    }
                    (v, _) => v,
                };
                secantus_pgplan::cast_value_with_tz(v, &target, &self.tz)
                    .map_err(|e| PgHandler::err(&e))?
            });
        }
        let encoded = split_data_row(&encode_typed_row(
            &self.to, &values, &self.tz, &self.ds, self.cenc,
        )?);
        // The columns already of the Append's type go out as the leaf
        // encoded them.
        let mut data = BytesMut::new();
        for (i, cell) in cells.into_iter().enumerate() {
            let cell = if self.columns.contains(&i) {
                encoded.get(i).cloned().flatten()
            } else {
                cell
            };
            match cell {
                None => data.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(b) => {
                    data.extend_from_slice(&(b.len() as i32).to_be_bytes());
                    data.extend_from_slice(&b);
                }
            }
        }
        Ok(DataRow::new(data, row.field_count))
    }
}

impl PendingRows {
    pub(crate) fn new(
        rows: futures::stream::BoxStream<'static, PgWireResult<DataRow>>,
        capture_typed: bool,
    ) -> Self {
        Self::Running {
            rows,
            capture_typed,
            reads: false,
            sources: false,
        }
    }

    pub(crate) fn deferred(query: Statement, capture_typed: bool) -> Self {
        Self::Unstarted {
            query: Box::new(query),
            capture_typed,
        }
    }

    /// An Append of `leaves`, each run when the one before it ends.
    pub(crate) fn append(leaves: Vec<(Statement, bool, Option<Arc<LeafConversion>>)>) -> Self {
        Self::Append(
            leaves
                .into_iter()
                .map(|(query, capture_typed, conversion)| match conversion {
                    // Its values are read back from the converted text.
                    Some(conversion) => Self::Converted {
                        inner: Box::new(Self::deferred(query, false)),
                        conversion,
                    },
                    None => Self::deferred(query, capture_typed),
                })
                .collect(),
        )
    }

    /// Is there a query in it not run yet?
    fn is_unstarted(&self) -> bool {
        match self {
            Self::Unstarted { .. } => true,
            Self::Append(leaves) => leaves.iter().any(Self::is_unstarted),
            Self::Converted { inner, .. } => inner.is_unstarted(),
            _ => false,
        }
    }

    /// Does a running stream in it read the database (`reads`)?
    fn reads(&self) -> bool {
        match self {
            Self::Running { reads, .. } => *reads,
            Self::Append(leaves) => leaves.iter().any(Self::reads),
            Self::Converted { inner, .. } => inner.reads(),
            _ => false,
        }
    }
}

/// Does `stmt`'s select list, left to its row stream when it runs as a
/// cursor's query, read the database (`correlated::reads_portal_snapshot`)?
fn reads_portal_snapshot(stmt: &Statement) -> bool {
    match stmt {
        Statement::Select(sel) => sel
            .casts
            .iter()
            .flatten()
            .chain(sel.residual.as_ref())
            .any(secantus_pgplan::correlated::reads_portal_snapshot),
        Statement::SetOp(set) => {
            reads_portal_snapshot(&set.left) || reads_portal_snapshot(&set.right)
        }
        _ => false,
    }
}

/// Does a cursor over `stmt` project a row again when it reads it again
/// (RP-962)? PostgreSQL's scan node projects every tuple it returns
/// (`ExecScan`), a backward one and one after a rewind included, so a
/// VOLATILE function in the select list runs again. Only a plain scan of
/// one source qualifies: a join, a subquery, a window, a DISTINCT or a
/// locking clause puts a node between the scan and the cursor (a Material
/// under a SCROLL cursor) that reads its rows back as computed. A column
/// computed below a Sort is read from the source row, as computed.
fn reprojects(stmt: &Statement) -> bool {
    let Statement::Select(sel) = stmt else {
        return false;
    };
    // A VALUES list in FROM is a Values Scan, which projects each row it
    // returns as a table scan does; another subquery's rows come from a
    // subplan of their own.
    let values_scan = sel
        .sub
        .as_ref()
        .is_none_or(|s| matches!(*s.plan, Statement::ValuesConstant(_)));
    sel.join.is_none()
        && values_scan
        && sel.windows.is_empty()
        && sel.distinct == secantus_pgplan::Distinct::None
        && sel.lock.is_none()
        && sel
            .casts
            .iter()
            .flatten()
            .any(secantus_pgplan::correlated::is_volatile)
}

/// What a pull from a cursor's pending rows produced, outside the cursor
/// lock.
struct Pulled {
    rows: Vec<DataRow>,
    /// The values the capture took of `rows`, when it was armed.
    captured: Option<CapturedRows>,
    /// The run's own row description, when the pull started it.
    schema: Option<Arc<Vec<FieldInfo>>>,
    /// What is left to compute; `None` when the stream ended or failed.
    rest: Option<PendingRows>,
    failure: Option<PgWireError>,
    /// How the run projects its rows, when it keeps their sources (RP-962).
    reproject: Option<Arc<crate::Reproject>>,
    /// The source row behind each of `rows`, when the run keeps them.
    sources: Option<Vec<Document>>,
}

/// The (lowest, highest) 1-based row a FETCH / MOVE of `direction` `count`
/// from position `pos` may touch; `None` for the highest is "to the end".
fn fetch_reach(
    pos: i64,
    direction: secantus_pgplan::FetchDirection,
    count: i64,
) -> (i64, Option<i64>) {
    use secantus_pgplan::FetchDirection as Fd;
    match direction {
        Fd::Forward if count >= 0 => (
            pos.saturating_add(1),
            (count != i64::MAX).then(|| pos.saturating_add(count)),
        ),
        Fd::Forward => (pos.saturating_add(count), Some(pos - 1)),
        Fd::Backward if count >= 0 => (pos.saturating_sub(count), Some(pos - 1)),
        Fd::Backward => (
            pos.saturating_add(1),
            (count != i64::MIN).then(|| pos.saturating_sub(count)),
        ),
        Fd::Relative => {
            let t = pos.saturating_add(count);
            (t, Some(t))
        }
        Fd::Absolute if count >= 0 => (count, Some(count)),
        Fd::Absolute => (1, None),
    }
}

impl PgHandler {
    /// Project every row cursor `name` has computed again, in order, as
    /// a rewound executor reads them (RP-962).
    fn reproject_all(&self, name: &str) -> PgWireResult<()> {
        let n = {
            let cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
            match cursors.get(name) {
                Some(c) if c.reproject.is_some() && !c.failed => c.sources.len(),
                _ => return Ok(()),
            }
        };
        for i in 0..n {
            self.reproject_row(name, i)?;
        }
        Ok(())
    }

    /// Project row `i` (0-based) of cursor `name` again from its source
    /// row, as PostgreSQL's scan projects a row it reads again (`ExecScan`):
    /// a VOLATILE function in the select list runs again (RP-962). The
    /// cursor lock is not held while it is computed. An error fails the
    /// cursor, as `PortalRunFetch` does.
    fn reproject_row(&self, name: &str, i: usize) -> PgWireResult<()> {
        let (spec, doc) = {
            let cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
            let Some(c) = cursors.get(name).filter(|c| !c.failed) else {
                return Ok(());
            };
            let (Some(spec), Some(doc)) = (c.reproject.clone(), c.sources.get(i).cloned()) else {
                return Ok(());
            };
            (spec, doc)
        };
        let mut projected = None;
        let ran = self.in_open_transaction(|| {
            self.with_executor_hooks(|| {
                projected = Some(self.check_cancel().and_then(|()| {
                    let cap: Arc<Mutex<Option<CapturedRows>>> =
                        Arc::new(Mutex::new(Some(Vec::new())));
                    let resp = self.project_stream_into(
                        stream::iter(std::iter::once(Ok(doc))).boxed(),
                        spec.schema.clone(),
                        spec.fields.clone(),
                        spec.casts.clone(),
                        &spec.env,
                        Some(cap.clone()),
                    );
                    let rows = futures::executor::block_on(resp.data_rows.try_collect::<Vec<_>>())?;
                    let typed = cap
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .unwrap_or_default();
                    Ok((rows, typed))
                }));
            });
            Ok(())
        });
        let projected = match (ran, projected) {
            (Err(e), _) | (Ok(()), Some(Err(e))) => Err(e),
            (Ok(()), Some(Ok(p))) => Ok(p),
            (Ok(()), None) => return Ok(()),
        };
        let mut cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
        let Some(c) = cursors.get_mut(name) else {
            return projected.map(|_| ());
        };
        match projected {
            Ok((rows, typed)) => {
                if let (Some(row), Some(slot)) = (rows.into_iter().next(), c.rows.get_mut(i)) {
                    *slot = row;
                }
                if let Some(all) = c.typed_rows.as_mut() {
                    match (typed.into_iter().next(), all.get_mut(i)) {
                        (Some(v), Some(slot)) => *slot = v,
                        _ => c.typed_rows = None,
                    }
                }
                Ok(())
            }
            Err(e) => {
                c.failed = true;
                Err(e)
            }
        }
    }

    /// Run a FETCH / MOVE on a cursor whose re-reads project again
    /// (RP-962) the way `DoPortalRunFetch` moves PostgreSQL's executor: each
    /// row the executor steps onto is projected -- a row not computed yet
    /// is computed from the pending rows, one computed already is projected
    /// again from its source -- in the order the executor reaches them.
    /// The FETCH then answers from the rows as last projected.
    fn replay_fetch(
        &self,
        name: &str,
        direction: secantus_pgplan::FetchDirection,
        count: i64,
        is_move: bool,
    ) -> PgWireResult<()> {
        use secantus_pgplan::FetchDirection as Fd;
        let mut e = {
            let cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
            match cursors.get(name) {
                Some(c) => c.pos,
                None => return Ok(()),
            }
        };
        let mut walk = ExecutorWalk {
            handler: self,
            name,
            e: &mut e,
        };
        const ALL: i64 = i64::MAX;
        // FORWARD / BACKWARD with a negative count turn round.
        let (direction, count) = match direction {
            Fd::Forward if count < 0 => (Fd::Backward, count.saturating_neg()),
            Fd::Backward if count < 0 => (Fd::Forward, count.saturating_neg()),
            Fd::Relative if count == 0 => (Fd::Forward, 0),
            d => (d, count),
        };
        match direction {
            Fd::Absolute if count > 0 => {
                // `portalPos` stays on the last row past the end, where
                // `pos` counts one more.
                let pos = walk.pos();
                let portal_pos = if walk.at_end() { pos - 1 } else { pos };
                if count - 1 <= portal_pos / 2 {
                    walk.rewind();
                    if count > 1 {
                        walk.run(true, count - 1)?;
                    }
                } else if count <= pos {
                    walk.run(false, pos - count + 1)?;
                } else if count > pos + 1 {
                    walk.run(true, count - pos - 1)?;
                }
                walk.run(true, 1)
            }
            Fd::Absolute if count < 0 => {
                walk.run(true, ALL)?;
                if count < -1 {
                    walk.run(false, count.saturating_neg() - 1)?;
                }
                walk.run(false, 1)
            }
            Fd::Absolute => {
                walk.rewind();
                Ok(())
            }
            Fd::Relative if count > 0 => {
                if count > 1 {
                    walk.run(true, count - 1)?;
                }
                walk.run(true, 1)
            }
            Fd::Relative => {
                if count < -1 {
                    walk.run(false, count.saturating_neg() - 1)?;
                }
                walk.run(false, 1)
            }
            Fd::Forward | Fd::Backward => {
                let forward = matches!(direction, Fd::Forward);
                if count == 0 {
                    // A FETCH 0 on a row backs up one and fetches it again;
                    // a MOVE 0 only counts it.
                    if !is_move && walk.on_row() {
                        walk.run(false, 1)?;
                        return walk.run(true, 1);
                    }
                    return Ok(());
                }
                // MOVE BACKWARD ALL is a rewind.
                if !forward && count == ALL && is_move {
                    walk.rewind();
                    return Ok(());
                }
                walk.run(forward, count)
            }
        }
    }

    /// Compute cursor `name`'s pending rows (`PendingRows`) through what a
    /// FETCH / MOVE of `direction` `count` reaches: up to the furthest row
    /// it moves to, and to the end when it counts from the end. A missing
    /// or failed cursor is left to the caller's own check.
    pub(crate) fn fill_pending(
        &self,
        name: &str,
        direction: secantus_pgplan::FetchDirection,
        count: i64,
        is_move: bool,
    ) -> PgWireResult<()> {
        let Some(pos) = self
            .cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .filter(|c| !c.failed)
            .map(|c| c.pos)
        else {
            return Ok(());
        };
        self.fill_pending_rows(name, direction, count, is_move)?;
        // The rows it reaches are locked as the executor returns them
        // (`ExecLockRows`, RP-1723).
        let (_, hi) = fetch_reach(pos, direction, count);
        self.lock_cursor_rows(name, hi)
    }

    fn fill_pending_rows(
        &self,
        name: &str,
        direction: secantus_pgplan::FetchDirection,
        count: i64,
        is_move: bool,
    ) -> PgWireResult<()> {
        let pos = {
            let cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
            // A SCROLL cursor that projects a row again when it reads it
            // again moves as the executor does (RP-962). A NO SCROLL one
            // never reads a row again.
            if cursors
                .get(name)
                .is_some_and(|c| c.reproject.is_some() && c.is_scrollable && !c.failed)
            {
                drop(cursors);
                return self.replay_fetch(name, direction, count, is_move);
            }
            match cursors.get(name) {
                Some(c) if c.pending.is_some() && !c.failed => c.pos,
                _ => return Ok(()),
            }
        };
        let (_, hi) = fetch_reach(pos, direction, count);
        self.pull_pending(name, hi)
    }

    /// Run `f` with the ids of the rows it computes captured, when `armed`:
    /// a simply updatable cursor's rows carry their stored `_id` for
    /// `WHERE CURRENT OF`, captured as each row is computed (RP-962).
    fn with_cursor_ids<T>(&self, armed: bool, f: impl FnOnce() -> T) -> (T, Option<Vec<Bson>>) {
        if !armed {
            return (f(), None);
        }
        let previous = self
            .cursor_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(Vec::new());
        let out = f();
        let ids = std::mem::replace(
            &mut *self.cursor_ids.lock().unwrap_or_else(|e| e.into_inner()),
            previous,
        );
        (out, ids)
    }

    /// Run `f` with the row locks of the query it starts recorded rather
    /// than taken, when `armed`, for the FETCHes that reach each row to
    /// take (`lock_cursor_rows`, RP-1723).
    fn with_cursor_row_locks<T>(
        &self,
        armed: bool,
        f: impl FnOnce() -> T,
    ) -> (T, Option<crate::CursorRowLocks>) {
        if !armed {
            return (f(), None);
        }
        let previous = self
            .cursor_row_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(None);
        let out = f();
        let locks = std::mem::replace(
            &mut *self
                .cursor_row_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            previous,
        );
        (out, locks.flatten())
    }

    /// Compute cursor `name`'s pending rows up to row `upto` (1-based), or
    /// all of them. The cursor lock is not held while they are computed: a
    /// row's select list may call a function that reads a cursor. An error
    /// ends the stream; the caller marks the cursor failed, as PostgreSQL's
    /// `PortalRunFetch` does.
    pub(crate) fn pull_pending(&self, name: &str, upto: Option<i64>) -> PgWireResult<()> {
        let (pending, wanted, ids) = {
            let mut cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cursor) = cursors.get_mut(name).filter(|c| !c.failed) else {
                return Ok(());
            };
            let have = cursor.base + cursor.rows.len();
            let wanted = match upto {
                Some(h) => usize::try_from(h).unwrap_or(0).saturating_sub(have),
                None => usize::MAX,
            };
            if wanted == 0 {
                return Ok(());
            }
            let Some(pending) = cursor.pending.take() else {
                return Ok(());
            };
            (pending, wanted, cursor.current_of.is_some())
        };
        let starts = pending.is_unstarted();
        let ((pulled, ids), row_locks) = self.with_cursor_row_locks(starts, || {
            self.with_cursor_ids(ids, || self.pull_rows(pending, wanted))
        });
        let mut cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
        let Some(cursor) = cursors.get_mut(name) else {
            return pulled.failure.map_or(Ok(()), Err);
        };
        if row_locks.is_some() {
            cursor.row_locks = row_locks;
        }
        if let Some(schema) = pulled.schema {
            cursor.schema = schema;
        }
        let typed = pulled
            .captured
            .or_else(|| typed_from_text(&cursor.schema, &pulled.rows, &cursor.tz));
        match (cursor.typed_rows.as_mut(), typed) {
            (Some(all), Some(typed)) if typed.len() == pulled.rows.len() => all.extend(typed),
            _ => cursor.typed_rows = None,
        }
        cursor.absorb_sources(pulled.reproject, pulled.sources, pulled.rows.len());
        cursor.absorb_ids(ids, pulled.rows.len());
        cursor.rows.extend(pulled.rows);
        cursor.pending = pulled.rest;
        pulled.failure.map_or(Ok(()), Err)
    }

    /// Run an unstarted cursor's query (`PendingRows::Unstarted`) in the
    /// block's transaction and snapshot, as `PortalRunSelect` first runs a
    /// portal's plan, leaving its row stream unpolled. A failed run is the
    /// error.
    fn start_pending(&self, query: Statement, capture_typed: bool) -> Pulled {
        let reads = reads_portal_snapshot(&query);
        // The rows are encoded in text, as the DECLARE's were, and the run
        // is a cursor's own, never a streamed portal's.
        let binary = self
            .binary_results
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        let stream = self
            .stream_portal
            .swap(STREAM_NEVER, std::sync::atomic::Ordering::Relaxed);
        let previous = capture_typed.then(|| {
            self.cursor_capture
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .replace(Vec::new())
        });
        let ran = self
            .cursor_run
            .swap(true, std::sync::atomic::Ordering::Relaxed);
        let keeps_sources = reprojects(&query);
        let previous_sources = keeps_sources.then(|| {
            self.cursor_sources
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .replace(crate::SourceCapture::default())
        });
        let out = self.in_open_transaction(|| self.execute(query, 0));
        // How the run projects its rows, when its select list is left to
        // the row stream.
        let reproject = previous_sources.and_then(|previous| {
            std::mem::replace(
                &mut *self
                    .cursor_sources
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
                previous,
            )
            .and_then(|c| c.spec)
        });
        self.cursor_run
            .store(ran, std::sync::atomic::Ordering::Relaxed);
        // What the run captured already: rows its executor computed whole.
        let computed = previous.and_then(|previous| {
            std::mem::replace(
                &mut *self
                    .cursor_capture
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
                previous,
            )
        });
        self.binary_results
            .store(binary, std::sync::atomic::Ordering::Relaxed);
        self.stream_portal
            .store(stream, std::sync::atomic::Ordering::Relaxed);
        let failed = |e: PgWireError| Pulled {
            rows: Vec::new(),
            captured: None,
            schema: None,
            rest: None,
            failure: Some(e),
            reproject: None,
            sources: None,
        };
        let q = match out.map(|r| r.into_iter().next()) {
            Ok(Some(Response::Query(q))) => q,
            Ok(_) => {
                return failed(Self::user_error(
                    "0A000",
                    "DECLARE CURSOR over this statement is not supported yet".into(),
                ))
            }
            Err(e) => return failed(e),
        };
        let schema = q.row_schema.clone();
        match computed.filter(|c| !c.is_empty()) {
            // The executor computed every row while it ran: they are the
            // cursor's, whole.
            Some(computed) => {
                let mut pulled = self.pull_rows(PendingRows::new(q.data_rows, false), usize::MAX);
                pulled.captured = Some(computed);
                pulled.schema = Some(schema);
                pulled
            }
            None => Pulled {
                rows: Vec::new(),
                captured: capture_typed.then(Vec::new),
                schema: Some(schema),
                reproject: reproject.clone(),
                sources: reproject.is_some().then(Vec::new),
                rest: Some(PendingRows::Running {
                    rows: q.data_rows,
                    capture_typed,
                    reads,
                    sources: reproject.is_some(),
                }),
                failure: None,
            },
        }
    }

    /// Pull up to `wanted` rows from `pending`, starting its run first when
    /// it has not started.
    fn pull_rows(&self, pending: PendingRows, wanted: usize) -> Pulled {
        let (mut rows, capture_typed, reads, keep_sources, schema, reproject) = match pending {
            PendingRows::Append(leaves) => return self.pull_append(leaves, wanted),
            PendingRows::Converted { inner, conversion } => {
                return self.pull_converted(*inner, conversion, wanted)
            }
            PendingRows::Failed(e) => {
                return Pulled {
                    rows: Vec::new(),
                    captured: None,
                    schema: None,
                    rest: None,
                    failure: Some(e),
                    reproject: None,
                    sources: None,
                }
            }
            PendingRows::Unstarted {
                query,
                capture_typed,
            } => {
                let started = self.start_pending(*query, capture_typed);
                let Some(PendingRows::Running {
                    rows,
                    capture_typed,
                    reads,
                    sources,
                }) = started.rest
                else {
                    return started;
                };
                (
                    rows,
                    capture_typed,
                    reads,
                    sources,
                    started.schema,
                    started.reproject,
                )
            }
            PendingRows::Running {
                rows,
                capture_typed,
                reads,
                sources,
            } => (rows, capture_typed, reads, sources, None, None),
        };
        // The rows' values are captured as the stream computes them, into
        // the buffer the DECLARE armed; put back whatever it held.
        let previous = capture_typed.then(|| {
            self.cursor_capture
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .replace(Vec::new())
        });
        let previous_sources = keep_sources.then(|| {
            self.cursor_sources
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .replace(crate::SourceCapture::default())
        });
        let mut out = Vec::new();
        let mut ended = false;
        let mut failure = None;
        // In the block's transaction, with the executor's hooks: a row's
        // select list may call a function, draw a sequence or run a
        // correlated subquery (RP-895).
        let pulled = self.in_open_transaction(|| {
            self.with_executor_hooks(|| {
                while out.len() < wanted {
                    if let Err(e) = self.check_cancel() {
                        failure = Some(e);
                        break;
                    }
                    match futures::executor::block_on(rows.next()) {
                        Some(Ok(row)) => out.push(row),
                        Some(Err(e)) => {
                            failure = Some(e);
                            break;
                        }
                        None => {
                            ended = true;
                            break;
                        }
                    }
                }
            });
            Ok(())
        });
        if let Err(e) = pulled {
            failure.get_or_insert(e);
        }
        let captured = previous.and_then(|previous| {
            std::mem::replace(
                &mut *self
                    .cursor_capture
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
                previous,
            )
        });
        let sources = previous_sources.and_then(|previous| {
            std::mem::replace(
                &mut *self
                    .cursor_sources
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
                previous,
            )
            .map(|c| c.docs)
        });
        let rest = (!ended && failure.is_none()).then_some(PendingRows::Running {
            rows,
            capture_typed,
            reads,
            sources: keep_sources,
        });
        Pulled {
            rows: out,
            captured,
            schema,
            rest,
            failure,
            reproject,
            sources,
        }
    }

    /// Pull up to `wanted` rows from a converted Append leaf, each converted
    /// as it is read; a row that will not convert raises when it is reached.
    fn pull_converted(
        &self,
        inner: PendingRows,
        conversion: Arc<LeafConversion>,
        wanted: usize,
    ) -> Pulled {
        let pulled = self.pull_rows(inner, wanted);
        let mut out = Pulled {
            rows: Vec::with_capacity(pulled.rows.len()),
            captured: None,
            schema: None,
            rest: None,
            failure: None,
            reproject: None,
            sources: None,
        };
        for row in &pulled.rows {
            match conversion.convert(row) {
                Ok(row) => out.rows.push(row),
                Err(e) => {
                    out.failure = Some(e);
                    return out;
                }
            }
        }
        out.failure = pulled.failure;
        out.rest = pulled.rest.map(|inner| PendingRows::Converted {
            inner: Box::new(inner),
            conversion,
        });
        out
    }

    /// Pull up to `wanted` rows from an Append's leaves, in order. Each
    /// leaf's rows are encoded in its own row description, which has the
    /// Append's column types (`PgHandler::append_leaves`), and the Append's
    /// description stays the cursor's.
    fn pull_append(
        &self,
        mut leaves: std::collections::VecDeque<PendingRows>,
        wanted: usize,
    ) -> Pulled {
        let mut out = Pulled {
            rows: Vec::new(),
            captured: Some(Vec::new()),
            schema: None,
            rest: None,
            failure: None,
            reproject: None,
            sources: None,
        };
        while out.rows.len() < wanted {
            let Some(leaf) = leaves.pop_front() else {
                return out;
            };
            let pulled = self.pull_rows(leaf, wanted - out.rows.len());
            out.captured = match (out.captured.take(), pulled.captured) {
                (Some(mut all), Some(more)) if more.len() == pulled.rows.len() => {
                    all.extend(more);
                    Some(all)
                }
                _ => None,
            };
            out.rows.extend(pulled.rows);
            if let Some(e) = pulled.failure {
                out.failure = Some(e);
                return out;
            }
            if let Some(rest) = pulled.rest {
                leaves.push_front(rest);
            }
        }
        out.rest = (!leaves.is_empty()).then_some(PendingRows::Append(leaves));
        out
    }

    /// Before a statement of the block moves its snapshot or writes, run
    /// every cursor's query not run yet (`PendingRows::Unstarted`), so it
    /// reads what the DECLARE's snapshot holds; its rows are still
    /// computed as they are fetched. A run that fails is kept for the
    /// FETCH that reaches it, which raises it, as PostgreSQL's would.
    pub(crate) fn start_deferred_cursors(&self) {
        let names: Vec<String> = self
            .cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, c)| c.pending.as_ref().is_some_and(PendingRows::is_unstarted))
            .map(|(name, _)| name.clone())
            .collect();
        for name in &names {
            self.start_one_deferred(name);
        }
        // A select list that reads the database computes its rest now, in
        // the snapshot it would have read at each FETCH; an error is kept
        // for the FETCH that reaches it.
        let reading: Vec<String> = self
            .cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, c)| c.pending.as_ref().is_some_and(PendingRows::reads))
            .map(|(name, _)| name.clone())
            .collect();
        for name in reading {
            if let Err(e) = self.pull_pending(&name, None) {
                if let Some(c) = self
                    .cursors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&name)
                {
                    c.pending = Some(PendingRows::Failed(e));
                }
            }
        }
    }

    /// Run an Append leaf not run yet, in the DECLARE's snapshot; a leaf
    /// that fails is kept, in its place, for the FETCH that reaches it.
    fn start_leaf(&self, leaf: PendingRows) -> PendingRows {
        match leaf {
            PendingRows::Converted { inner, conversion } => PendingRows::Converted {
                inner: Box::new(self.start_leaf(*inner)),
                conversion,
            },
            PendingRows::Unstarted {
                query,
                capture_typed,
            } => {
                let started = self.start_pending(*query, capture_typed);
                match (started.failure, started.rest) {
                    (Some(e), _) => PendingRows::Failed(e),
                    (None, Some(rest)) if started.rows.is_empty() => rest,
                    // Rows its executor computed whole: a
                    // stream over them, their values read
                    // back from the text.
                    (None, _) => PendingRows::new(
                        futures::stream::iter(started.rows.into_iter().map(Ok)).boxed(),
                        false,
                    ),
                }
            }
            other => other,
        }
    }

    /// Run cursor `name`'s query, not run yet, leaving its rows unpolled.
    fn start_one_deferred(&self, name: &str) {
        {
            let pending = self
                .cursors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(name)
                .and_then(|c| c.pending.take());
            let (query, capture_typed) = match pending {
                Some(PendingRows::Unstarted {
                    query,
                    capture_typed,
                }) => (query, capture_typed),
                // Each leaf runs now, in the DECLARE's snapshot; a leaf
                // that fails is kept, in its place, for the FETCH that
                // reaches it.
                Some(PendingRows::Append(leaves)) => {
                    let leaves = leaves
                        .into_iter()
                        .map(|leaf| self.start_leaf(leaf))
                        .collect();
                    if let Some(c) = self
                        .cursors
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(name)
                    {
                        c.pending = Some(PendingRows::Append(leaves));
                    }
                    return;
                }
                other => {
                    if let Some(c) = self
                        .cursors
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(name)
                    {
                        c.pending = other;
                    }
                    return;
                }
            };
            let armed = self
                .cursors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(name)
                .is_some_and(|c| c.current_of.is_some());
            let ((started, ids), row_locks) = self.with_cursor_row_locks(true, || {
                self.with_cursor_ids(armed, || self.start_pending(*query, capture_typed))
            });
            let mut cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cursor) = cursors.get_mut(name) else {
                return;
            };
            if row_locks.is_some() {
                cursor.row_locks = row_locks;
            }
            if let Some(schema) = started.schema {
                cursor.schema = schema;
            }
            cursor.pending = match (started.failure, started.rest) {
                (Some(e), _) => Some(PendingRows::Failed(e)),
                (None, rest) => {
                    // Rows the executor computed whole come with the run.
                    let typed = started
                        .captured
                        .or_else(|| typed_from_text(&cursor.schema, &started.rows, &cursor.tz));
                    match (cursor.typed_rows.as_mut(), typed) {
                        (Some(all), Some(typed)) if typed.len() == started.rows.len() => {
                            all.extend(typed)
                        }
                        _ => cursor.typed_rows = None,
                    }
                    cursor.absorb_sources(started.reproject, started.sources, started.rows.len());
                    cursor.absorb_ids(ids, started.rows.len());
                    cursor.rows.extend(started.rows);
                    rest
                }
            };
        }
    }

    /// `PreCommit_Portals`: a `WITH HOLD` cursor declared in the block
    /// computes the rest of its rows before the block commits, so an error
    /// there is the COMMIT's (RP-744).
    pub(crate) fn persist_holdable_cursors(&self) -> PgWireResult<()> {
        let names: Vec<String> = self
            .cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, c)| c.is_holdable && (c.pending.is_some() || c.reproject.is_some()))
            .map(|(name, _)| name.clone())
            .collect();
        for name in names {
            // `PersistHoldablePortal` rewinds the executor and runs the
            // query whole into the hold store: a row computed already is
            // projected again (RP-962), and the store is read back as kept.
            let persisted = self
                .reproject_all(&name)
                .and_then(|()| self.pull_pending(&name, None));
            if let Some(c) = self
                .cursors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&name)
            {
                c.reproject = None;
                c.sources.clear();
            }
            if let Err(e) = persisted {
                if let Some(c) = self
                    .cursors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&name)
                {
                    c.failed = true;
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// A streamed cursor's state for `DECLARE ... FOR sel`, or `None` when
    /// `sel` is not a plain read of one table (it is then materialised).
    pub(crate) fn declare_streamed(
        &self,
        sel: &secantus_pgplan::Select,
        statement: &str,
        scrollable: bool,
        holdable: bool,
    ) -> PgWireResult<Option<CursorState>> {
        // A per-row WHERE is tested as a FETCH reaches each row (RP-961),
        // unless it reads the database, which must be in the DECLARE's
        // snapshot.
        let residual_ok = sel.order.is_empty()
            && sel.distinct == secantus_pgplan::Distinct::None
            && sel.limit.is_none()
            && sel.offset == 0
            && !sel
                .residual
                .as_ref()
                .is_some_and(secantus_pgplan::correlated::reads_portal_snapshot);
        let Some(def) = self.streamable_with(sel, true, residual_ok) else {
            return Ok(None);
        };
        let tz = self.session_timezone();
        let env = RowEnv {
            tz: tz.clone(),
            ds: self.session_datestyle(),
            cenc: self.client_encoding(),
        };
        let Some((order, dedup)) = self.stream_order(sel, &def) else {
            return Ok(None);
        };
        let mut start = BlockScan::of(self.db(), sel, order, dedup);
        start.sort_tuple = self.sort_tuple(sel);
        start.heap_order = !start.order.is_empty() && self.heap_scan_disordered(&sel.table);
        // An ORDER BY expression is evaluated with this session's state,
        // which only a statement's own thread has installed: sorted now.
        // (A re-read from the start happens in a FETCH or a statement too.)
        let mut first = start.clone();
        if start.order.iter().any(|k| k.expr.is_some()) {
            self.in_open_transaction(|| first.prime(&self.storage, &|| self.check_cancel()))?;
            start.sorted = None;
        }
        Ok(Some(CursorState {
            born: next_cursor_born(),
            schema: Arc::new(self.row_schema(&def, &sel.columns, &sel.casts)),
            domains: secantus_pgplan::select_output_domains(statement, &[], &|n: &str| {
                self.lookup(n)
            }),
            rows: Vec::new(),
            pos: 0,
            statement: statement.to_string(),
            is_holdable: holdable,
            is_binary: false,
            is_scrollable: scrollable,
            creation_time: bson::DateTime::now(),
            typed_rows: Some(Vec::new()),
            tz,
            current_of: self.simply_updatable(sel).then(|| CurrentOf {
                table: sel.table.clone(),
                ids: Vec::new(),
            }),
            held: holdable
                && !self
                    .in_transaction
                    .load(std::sync::atomic::Ordering::Relaxed),
            tail: Some(CursorTail {
                exhausted: false,
                scan: first,
                start,
                schema: Arc::new(self.row_schema(&def, &sel.columns, &sel.casts)),
                fields: sel.columns.iter().map(|(_, f)| f.clone()).collect(),
                casts: sel.casts.clone(),
                env,
                residual: sel.residual.clone(),
                unfiltered: std::collections::VecDeque::new(),
                drained: None,
            }),
            base: 0,
            pending: None,
            failed: false,
            pinned: false,
            auto_held: false,
            returning: false,
            reproject: None,
            sources: Vec::new(),
            row_locks: None,
        }))
    }

    /// Encode a streamed cursor's documents: the text rows and the values
    /// a binary FETCH re-encodes.
    fn encode_cursor_docs(
        &self,
        tail: &CursorTail,
        docs: Vec<Document>,
    ) -> PgWireResult<(Vec<DataRow>, CapturedRows)> {
        let cap: Arc<Mutex<Option<CapturedRows>>> = Arc::new(Mutex::new(Some(Vec::new())));
        let resp = self.project_stream_into(
            stream::iter(docs.into_iter().map(Ok)).boxed(),
            tail.schema.clone(),
            tail.fields.clone(),
            tail.casts.clone(),
            &tail.env,
            Some(cap.clone()),
        );
        let rows = futures::executor::block_on(resp.data_rows.try_collect::<Vec<_>>())?;
        let typed = cap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_default();
        Ok((rows, typed))
    }

    /// Read a streamed cursor's next batch into its window; `false` once
    /// it is exhausted (the tail is then dropped: the window holds the
    /// rest).
    fn pull_cursor(&self, cursor: &mut CursorState) -> PgWireResult<bool> {
        let Some(tail) = cursor.tail.as_mut() else {
            return Ok(false);
        };
        if tail.exhausted {
            return Ok(false);
        }
        let docs = match tail.residual.clone() {
            None => tail
                .scan
                .read_batch(&self.storage, &|| self.check_cancel())?,
            // Tested a row at a time, up to the next it keeps: a row no
            // FETCH reaches is never tested (RP-961).
            Some(residual) => {
                let mut kept = Vec::new();
                loop {
                    if let Some(d) = tail.unfiltered.pop_front() {
                        let v = secantus_pgplan::apply_row_expr(&residual, &d)
                            .map_err(|e| Self::err(&e))?;
                        if v == Bson::Boolean(true) {
                            kept.push(d);
                            break;
                        }
                        continue;
                    }
                    if tail.scan.done && tail.scan.pending.is_empty() {
                        break;
                    }
                    let batch = tail
                        .scan
                        .read_batch(&self.storage, &|| self.check_cancel())?;
                    tail.unfiltered.extend(batch);
                }
                kept
            }
        };
        tail.exhausted =
            tail.scan.done && tail.scan.pending.is_empty() && tail.unfiltered.is_empty();
        let exhausted = tail.exhausted;
        if !docs.is_empty() {
            if let Some(c) = cursor.current_of.as_mut() {
                c.ids.extend(docs.iter().map(crate::row_id));
            }
            let tail = cursor.tail.as_ref().expect("checked");
            let (rows, typed) = self.encode_cursor_docs(tail, docs)?;
            cursor.rows.extend(rows);
            cursor.typed_rows.get_or_insert_with(Vec::new).extend(typed);
        }
        // Read whole with nothing dropped: an ordinary materialised cursor.
        if exhausted && cursor.base == 0 {
            cursor.tail = None;
        }
        Ok(!exhausted)
    }

    /// Read what a FETCH / MOVE of `direction` `count` reaches into a
    /// streamed cursor's window: up to the furthest row it moves to, from
    /// the start again when it moves back past the window, and to the end
    /// when it counts from the end.
    pub(crate) fn fill_cursor(
        &self,
        cursor: &mut CursorState,
        direction: secantus_pgplan::FetchDirection,
        count: i64,
    ) -> PgWireResult<()> {
        let (lo, hi) = fetch_reach(cursor.pos, direction, count);
        // Back past the window: read again from the start.
        if lo >= 1 && usize::try_from(lo - 1).unwrap_or(0) < cursor.base {
            if let Some(tail) = cursor.tail.as_mut() {
                tail.rewind();
                cursor.clear_window();
            }
        }
        loop {
            let have = (cursor.base + cursor.rows.len()) as i64;
            if hi.is_some_and(|h| have >= h) || cursor.tail.as_ref().is_none_or(|t| t.exhausted) {
                return Ok(());
            }
            self.check_cancel()?;
            // Rows below what this statement touches (less the margin) are
            // not kept while reading on to the end.
            if hi.is_none() {
                let keep_from = usize::try_from(have).unwrap_or(0).saturating_sub(
                    KEEP_BEHIND.max(usize::try_from(count.unsigned_abs()).unwrap_or(usize::MAX)),
                );
                if keep_from > cursor.base {
                    let n = (keep_from - cursor.base).min(cursor.rows.len());
                    cursor.drain_front(n);
                }
            }
            if !self.pull_cursor(cursor)? {
                return Ok(());
            }
        }
    }

    /// The rows of a `sel` ordered by an expression that its LIMIT keeps, in
    /// order, for one that is not streamed: the others are not held, as they
    /// may be more than there is memory for. `None`: read the table.
    pub(crate) fn first_by_expression(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> PgWireResult<Option<Vec<Document>>> {
        let Some(limit) = sel.limit else {
            return Ok(None);
        };
        let mut wanted = sel.clone();
        wanted.limit = Some(limit.max(0).saturating_add(sel.offset));
        wanted.offset = 0;
        // What the select list computes, it computes of the rows kept.
        wanted.casts.fill(None);
        if sel.order.iter().all(|k| k.expr.is_none())
            || sel.distinct != secantus_pgplan::Distinct::None
            || self.streamable_with(&wanted, true, true).is_none()
        {
            return Ok(None);
        }
        if self.collection_scan(&sel.table, &sel.filter) {
            self.prune_pages(&sel.table, None)?;
        }
        let mut scan = BlockScan::of(self.db(), &wanted, sel.order.clone(), None);
        scan.heap_order = self.heap_scan_disordered(&sel.table);
        scan.residual.clone_from(&sel.residual);
        if !scan.done {
            scan.stat = self.scan_stat(&sel.table, &sel.filter);
            self.ssi_scan(&sel.table, &sel.filter)?;
        }
        let mut rows = Vec::new();
        loop {
            let batch = scan.read_batch(&self.storage, &|| self.check_cancel())?;
            if batch.is_empty() {
                break;
            }
            rows.extend(batch);
        }
        if let Some(residual) = &sel.residual {
            crate::join_analyze::record_scan_run(crate::join_analyze::ScanRun {
                table: sel.table.clone(),
                residual: residual.clone(),
                evaluated: usize::try_from(scan.scanned).unwrap_or(0),
                kept: scan.kept,
                stopped: false,
            });
        }
        Ok(Some(rows))
    }

    /// The rows of `sel` streamed through the block's transaction (see
    /// `BlockScan`).
    fn block_scan_stream(
        &self,
        sel: &secantus_pgplan::Select,
        order: Vec<OrderKey>,
        dedup: Option<Vec<String>>,
    ) -> PgWireResult<futures::stream::BoxStream<'static, PgWireResult<Vec<Document>>>> {
        let primed = order.iter().any(|k| k.expr.is_some());
        let mut first = BlockScan::of(self.db(), sel, order, dedup);
        first.sort_tuple = self.sort_tuple(sel);
        first.heap_order = !first.order.is_empty() && self.heap_scan_disordered(&sel.table);
        if !first.done {
            first.stat = self.scan_stat(&sel.table, &sel.filter);
            self.ssi_scan(&sel.table, &sel.filter)?;
        }
        // An ORDER BY expression needs this statement's thread (see
        // `declare_streamed`): sorted now, through the block.
        if primed {
            self.in_open_transaction(|| first.prime(&self.storage, &|| self.check_cancel()))?;
        }
        let scan = Arc::new(Mutex::new(first));
        {
            let mut open = self.block_scans.lock().unwrap_or_else(|e| e.into_inner());
            open.retain(|w| w.strong_count() > 0);
            open.push(Arc::downgrade(&scan));
        }
        let txn = Arc::clone(&self.txn);
        let storage = self.storage.clone();
        let backend = self.backend.clone();
        Ok(futures::stream::unfold(Some(scan), move |state| {
            let txn = Arc::clone(&txn);
            let storage = storage.clone();
            let backend = backend.clone();
            async move {
                let scan = state?;
                let out = crate::blocking_wait(|| -> PgWireResult<Vec<Document>> {
                    let mut st = scan.lock().unwrap_or_else(|e| e.into_inner());
                    if !st.pending.is_empty() {
                        let n = st.pending.len().min(BATCH);
                        return Ok(st.pending.drain(..n).collect());
                    }
                    if st.done {
                        return Ok(Vec::new());
                    }
                    if backend.terminate.load(std::sync::atomic::Ordering::Relaxed) {
                        return Err(PgHandler::admin_shutdown());
                    }
                    if backend.cancelled() {
                        return Err(PgHandler::query_canceled());
                    }
                    let mut guard = txn.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(handle) = guard.as_mut() else {
                        // The block ended without the drain that precedes
                        // every statement: nothing is left to read through.
                        st.done = true;
                        return Err(PgHandler::user_error(
                            "34000",
                            "portal does not exist".into(),
                        ));
                    };
                    let check = || {
                        if backend.terminate.load(std::sync::atomic::Ordering::Relaxed) {
                            return Err(PgHandler::admin_shutdown());
                        }
                        if backend.cancelled() {
                            return Err(PgHandler::query_canceled());
                        }
                        Ok(())
                    };
                    storage
                        .with_user_transaction(handle, || st.read_batch(&storage, &check))
                        .map_err(|e| PgHandler::storage_err("transaction failed", e))?
                });
                match out {
                    Ok(docs) if docs.is_empty() => None,
                    Ok(docs) => Some((Ok(docs), Some(scan))),
                    // An error ends the portal after it is reported.
                    Err(e) => Some((Err(e), None)),
                }
            }
        })
        .boxed())
    }

    /// Read the rest of every streamed portal still open in the block into
    /// memory (see `BlockScan`): another statement is about to use the
    /// block's transaction.
    pub(crate) fn drain_block_scans(&self) -> PgWireResult<()> {
        let open: Vec<Arc<Mutex<BlockScan>>> = {
            let mut open = self.block_scans.lock().unwrap_or_else(|e| e.into_inner());
            open.retain(|w| w.strong_count() > 0);
            std::mem::take(&mut *open)
                .into_iter()
                .filter_map(|w| w.upgrade())
                .collect()
        };
        let cursors_streaming = self
            .cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|c| c.tail.is_some());
        if open.is_empty() && !cursors_streaming {
            return Ok(());
        }
        self.in_open_transaction(|| {
            for scan in open {
                let mut st = scan.lock().unwrap_or_else(|e| e.into_inner());
                while !st.done {
                    let docs = st.read_batch(&self.storage, &|| self.check_cancel())?;
                    st.pending.extend(docs);
                }
            }
            // A streamed cursor becomes a materialised one: every row, read
            // again from the start in the DECLARE's snapshot.
            let mut cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
            for cursor in cursors.values_mut() {
                let Some(tail) = cursor.tail.as_mut() else {
                    continue;
                };
                // Already read whole by an earlier statement.
                if tail.drained.is_some() {
                    continue;
                }
                tail.rewind();
                // A per-row WHERE is still tested as a FETCH reaches each
                // row: the snapshot's rows are kept for it (RP-961).
                if tail.residual.is_some() {
                    let mut all = Vec::new();
                    while !(tail.scan.done && tail.scan.pending.is_empty()) {
                        all.extend(
                            tail.scan
                                .read_batch(&self.storage, &|| self.check_cancel())?,
                        );
                    }
                    tail.drained = Some(Arc::new(all));
                    tail.rewind();
                    cursor.clear_window();
                    continue;
                }
                cursor.clear_window();
                while self.pull_cursor(cursor)? {}
            }
            Ok(())
        })
    }
}

/// PostgreSQL's executor position over a cursor whose re-reads project
/// again (`replay_fetch`): `e` is the cursor's own position, 0 before the
/// first row and one past the last after it.
struct ExecutorWalk<'a> {
    handler: &'a PgHandler,
    name: &'a str,
    e: &'a mut i64,
}

impl ExecutorWalk<'_> {
    /// The rows computed so far, and whether that is all of them.
    fn computed(&self) -> (i64, bool) {
        let cursors = self
            .handler
            .cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cursors.get(self.name).map_or((0, true), |c| {
            ((c.base + c.rows.len()) as i64, c.pending.is_none())
        })
    }

    /// `portalPos`, with one more when the portal is past its end, as
    /// `DoPortalRunFetch` counts for FETCH ABSOLUTE.
    fn pos(&self) -> i64 {
        *self.e
    }

    fn at_end(&self) -> bool {
        let (len, done) = self.computed();
        done && *self.e > len
    }

    fn on_row(&self) -> bool {
        let (len, done) = self.computed();
        *self.e >= 1 && (*self.e <= len || !done)
    }

    fn rewind(&mut self) {
        *self.e = 0;
    }

    /// `PortalRunSelect`: step `count` rows (`i64::MAX`: all) forward or
    /// back, each row stepped onto projected.
    fn run(&mut self, forward: bool, count: i64) -> PgWireResult<()> {
        let mut left = count;
        while left > 0 {
            if forward {
                let next = *self.e + 1;
                let (len, done) = self.computed();
                if next > len {
                    if done {
                        *self.e = len + 1;
                        return Ok(());
                    }
                    // Not computed yet: the pull is its projection.
                    let upto = if left == i64::MAX {
                        None
                    } else {
                        Some(self.e.saturating_add(left))
                    };
                    self.handler.pull_pending(self.name, upto)?;
                    let (now, _) = self.computed();
                    if now < next {
                        *self.e = now + 1;
                        return Ok(());
                    }
                    let stepped = now.min(self.e.saturating_add(left)) - *self.e;
                    *self.e += stepped;
                    if left != i64::MAX {
                        left -= stepped;
                    }
                    continue;
                }
                self.handler.reproject_row(self.name, (next - 1) as usize)?;
                *self.e = next;
            } else {
                if *self.e <= 1 {
                    *self.e = 0;
                    return Ok(());
                }
                *self.e -= 1;
                self.handler
                    .reproject_row(self.name, (*self.e - 1) as usize)?;
            }
            if left != i64::MAX {
                left -= 1;
            }
        }
        Ok(())
    }
}
