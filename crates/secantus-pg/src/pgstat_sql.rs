//! The session's side of the cumulative statistics (RP-070): its handle on
//! [`crate::pgstat`], the hooks the executor calls, and the
//! `pg_stat_get_*` functions the statistics views are defined over.

use std::collections::HashMap;

use bson::Bson;
use pgwire::error::PgWireResult;

use crate::pgstat::{Consistency, Disconnect, Stats};
use crate::PgHandler;

thread_local! {
    /// While a LIMIT may stop a sequential scan early (RP-224): `Some` once
    /// armed, holding the scan's table and its visible tuples once it ran,
    /// counted when the LIMIT is known instead of when the rows are read.
    static DEFERRED_SEQ: std::cell::RefCell<Option<Option<(String, i64)>>> =
        const { std::cell::RefCell::new(None) };
}

/// The visible tuples of `table` up to and including the one at `ctid`, in
/// heap order: what a sequential scan stopped there has read. A row
/// written before ctids were kept reads first.
pub(crate) fn tuples_through(
    storage: &secantus_storage::Storage,
    db: &str,
    table: &str,
    ctid: i64,
) -> Option<i64> {
    let filter = bson::doc! { "$or": [
        { "__sys_ctid": { "$lte": ctid } },
        { "__sys_ctid": { "$exists": false } },
    ] };
    storage
        .count_matching(db, table, &filter, None)
        .ok()
        .map(|n| n as i64)
}

/// A `void` function's value: the empty string, not NULL.
const VOID: Bson = Bson::String(String::new());

/// `shared_buffers`' default, in 8 kB pages.
const DEFAULT_BUFFERS: usize = 16_384;

fn time(t: Option<std::time::SystemTime>) -> Bson {
    t.map_or(Bson::Null, |t| {
        Bson::DateTime(bson::DateTime::from_system_time(t))
    })
}

impl PgHandler {
    /// This session's progress slot (RP-100).
    pub(crate) fn progress(&self) -> crate::progress::Progress {
        crate::progress::Progress {
            store: std::sync::Arc::as_ptr(&self.storage) as usize,
            pid: self.backend_pid.load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// This session's handle on its store's statistics.
    pub(crate) fn stats(&self) -> Stats {
        let db = *self.stat_db_oid.get_or_init(|| {
            self.databases
                .lookup(&self.storage, self.db())
                .ok()
                .flatten()
                .map_or(0, |d| d.oid)
        });
        Stats {
            store: std::sync::Arc::as_ptr(&self.storage) as usize,
            pid: self.backend_pid.load(std::sync::atomic::Ordering::Relaxed),
            db,
        }
    }

    fn stat_setting(&self, name: &str) -> Option<String> {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    /// `track_counts`: off stops the table and index counters.
    pub(crate) fn tracking(&self) -> bool {
        // Remembered per generation: every write asks (RP-014).
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .memo(crate::GucSlot::TrackCounts, |s| {
                !matches!(
                    s.get("track_counts").map(String::as_str),
                    Some("off" | "false" | "0" | "no")
                )
            })
    }

    fn consistency(&self) -> Consistency {
        Consistency::from_setting(self.stat_setting("stats_fetch_consistency").as_deref())
    }

    /// `shared_buffers`, in pages.
    pub(crate) fn buffer_pages(&self) -> usize {
        thread_local! {
            /// The answer for the settings generation it was read under
            /// (unique across sessions): every page a write touches asks
            /// (RP-014).
            static MEMO: std::cell::Cell<(u64, usize)> = const { std::cell::Cell::new((0, 0)) };
        }
        let generation = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation();
        let (g, pages) = MEMO.with(std::cell::Cell::get);
        if g == generation && g != 0 {
            return pages;
        }
        let pages = self.buffer_pages_read();
        MEMO.with(|m| m.set((generation, pages)));
        pages
    }

    fn buffer_pages_read(&self) -> usize {
        match self.stat_setting("shared_buffers") {
            Some(v) => {
                let v = v.trim().to_ascii_lowercase();
                let (num, unit) = v
                    .find(|c: char| !c.is_ascii_digit())
                    .map_or((v.as_str(), ""), |i| (&v[..i], v[i..].trim()));
                let n: usize = num.parse().unwrap_or(DEFAULT_BUFFERS);
                match unit {
                    "kb" => n / 8,
                    "mb" => n * 128,
                    "gb" => n * 131_072,
                    _ => n,
                }
            }
            None => DEFAULT_BUFFERS,
        }
    }

    // ----------------------------------------------------- executor hooks

    /// Rows of `table` written: inserted (no old version) or updated, `hot`
    /// of the updates heap-only.
    /// `rel` is the table's `relation_oid` when the caller knows it
    /// already (`Some`), as a write's stamping does.
    pub(crate) fn stat_writes_of(
        &self,
        table: &str,
        rel: Option<Option<i64>>,
        inserted: i64,
        updated: i64,
        hot: i64,
    ) {
        if !self.tracking() || table.starts_with("__") {
            return;
        }
        let rel = rel.unwrap_or_else(|| self.relation_oid(table)).unwrap_or(0);
        let s = self.stats();
        if inserted > 0 {
            s.inserted(rel, inserted);
        }
        if updated > 0 {
            s.updated(rel, updated, hot);
        }
    }

    pub(crate) fn stat_deletes(&self, table: &str, n: i64) {
        if !self.tracking() || table.starts_with("__") || n == 0 {
            return;
        }
        let rel = self.relation_oid(table).unwrap_or(0);
        self.stats().deleted(rel, n);
    }

    /// Pages of `table` touched (each a read or a hit, as the pool holds
    /// it).
    pub(crate) fn stat_pages(&self, table: &str, blocks: impl IntoIterator<Item = i64>) {
        self.stat_pages_of(table, None, blocks);
    }

    /// [`Self::stat_pages`] for a caller that knows the table's
    /// `relation_oid` already (`Some`).
    pub(crate) fn stat_pages_of(
        &self,
        table: &str,
        rel: Option<Option<i64>>,
        blocks: impl IntoIterator<Item = i64>,
    ) {
        if !self.tracking() || table.starts_with("__") {
            return;
        }
        let rel = rel.unwrap_or_else(|| self.relation_oid(table)).unwrap_or(0);
        self.stats().pages(rel, blocks, self.buffer_pages());
    }

    /// Every page of `table`'s heap is touched by a sequential scan.
    pub(crate) fn stat_heap_pages(&self, table: &str) {
        if !self.tracking() || table.starts_with("__") || !self.has_heap(table) {
            return;
        }
        let blocks = self.heap_blocks(table).unwrap_or(0);
        self.stat_pages(table, 0..i64::from(blocks));
    }

    /// The oid of `table`'s index `index` (the storage's `_id_` is its
    /// primary key), read once per catalog version.
    pub(crate) fn stat_index_oid(&self, table: &str, index: &str) -> i64 {
        type Key = (u64, u64, String, String);
        thread_local! {
            static MEMO: std::cell::RefCell<HashMap<Key, i64>> = std::cell::RefCell::new(HashMap::new());
        }
        let name = if index == "_id_" {
            format!("{}_pkey", secantus_pgplan::schemas::split_key(table).1)
        } else {
            index.to_string()
        };
        let key: Key = (
            crate::catalog_cache()
                .version
                .load(std::sync::atomic::Ordering::SeqCst),
            if self.block_wrote_catalog() {
                self.session_serial
            } else {
                0
            },
            table.to_string(),
            name.clone(),
        );
        if let Some(o) = MEMO.with(|m| m.borrow().get(&key).copied()) {
            return o;
        }
        let oid = self
            .index_relations()
            .iter()
            .find(|ix| {
                ix.table.name == table && secantus_pgplan::schemas::split_key(&ix.name).1 == name
            })
            .map_or(0, |ix| ix.oid);
        MEMO.with(|m| {
            let mut m = m.borrow_mut();
            if m.len() > 4096 {
                m.clear();
            }
            m.insert(key, oid);
        });
        oid
    }

    /// The B-tree levels above the leaves of an index on `table`, from the
    /// heap's tuples, recounted when the heap grows a page.
    fn stat_btree_levels(&self, table: &str) -> i64 {
        // By table, the blocks it had when its tuples were counted. A count
        // reads every page with the heaps locked, and stands for a table a
        // little larger or smaller, whose levels are the same.
        thread_local! {
            static MEMO: std::cell::RefCell<HashMap<String, (u32, i64)>> = std::cell::RefCell::new(HashMap::new());
        }
        let blocks = self.heap_blocks(table).unwrap_or(0);
        let known = MEMO.with(|m| m.borrow().get(table).copied());
        if let Some((_, levels)) = known.filter(|(b, _)| b.abs_diff(blocks) <= b / 64) {
            return levels;
        }
        let levels = btree_levels(self.heap_tuple_count(table) as f64);
        MEMO.with(|m| {
            let mut m = m.borrow_mut();
            if m.len() > 4096 {
                m.clear();
            }
            m.insert(table.to_string(), (blocks, levels));
        });
        levels
    }

    /// The index the storage reads the rows of `table` under `filter` by,
    /// when it is one: also that of a conjunct (`id = 1 AND n <> 2`), which
    /// the plan it explains does not look into.
    fn index_read(&self, table: &str, filter: &bson::Document) -> Option<String> {
        if let Ok(secantus_storage::ExplainPlan::IxScan { index_name, .. }) =
            self.storage.explain_plan(self.db(), table, filter)
        {
            return Some(index_name);
        }
        let conjuncts = filter.get_array("$and").ok()?;
        let mut parts = conjuncts.iter().filter_map(bson::Bson::as_document);
        parts.find_map(|part| self.index_read(table, part))
    }

    /// A query's scan of `table` under `filter` returned `rows`: a
    /// sequential scan, which reads every visible tuple, or an index scan,
    /// which returns the entries the index bounds give -- whichever the
    /// storage planner runs, as `EXPLAIN` shows it.
    pub(crate) fn stat_scan(&self, table: &str, filter: &bson::Document, rows: &[Vec<u8>]) {
        if !self.tracking() || table.starts_with("__") || !self.has_heap(table) {
            return;
        }
        match self.index_read(table, filter) {
            Some(index_name) => {
                let oid = self.stat_index_oid(table, &index_name);
                let ctids: Vec<i64> = rows.iter().filter_map(|b| raw_ctid(b)).collect();
                self.stat_index_scan(table, oid, &ctids);
            }
            _ => {
                let total = if filter.is_empty() {
                    rows.len()
                } else {
                    self.storage
                        .count_matching(self.db(), table, &bson::Document::new(), None)
                        .unwrap_or(rows.len())
                };
                let deferred = DEFERRED_SEQ.with(|d| match d.borrow_mut().as_mut() {
                    Some(slot @ None) => {
                        *slot = Some((table.to_string(), total as i64));
                        true
                    }
                    _ => false,
                });
                if !deferred {
                    self.stat_seq_scan(table, total as i64);
                }
            }
        }
    }

    /// A scan that streams its rows, planned here and counted when it
    /// ends -- on whichever thread reads it.
    pub(crate) fn scan_stat(&self, table: &str, filter: &bson::Document) -> Option<ScanStat> {
        self.scan_stat_of(table, filter, false)
    }

    /// `scan_stat`; `whole` says that `finish` is given every row the scan
    /// read, so with no filter the table is not counted for it first.
    pub(crate) fn scan_stat_of(
        &self,
        table: &str,
        filter: &bson::Document,
        whole: bool,
    ) -> Option<ScanStat> {
        if !self.tracking() || table.starts_with("__") || !self.has_heap(table) {
            return None;
        }
        let rel = self.relation_oid(table).unwrap_or(0);
        let index = self
            .index_read(table, filter)
            .map(|name| self.stat_index_oid(table, &name));
        let total = if index.is_some() {
            Some(0)
        } else if whole && filter.is_empty() {
            None
        } else {
            Some(
                self.storage
                    .count_matching(self.db(), table, &bson::Document::new(), None)
                    .unwrap_or(0) as i64,
            )
        };
        Some(ScanStat {
            stats: self.stats(),
            rel,
            index,
            blocks: self.heap_blocks(table).unwrap_or(0),
            capacity: self.buffer_pages(),
            levels: if index.is_some() {
                self.stat_btree_levels(table)
            } else {
                0
            },
            total,
        })
    }

    /// A write's scan of `table` under `filter`, its rows not in hand: a
    /// sequential one needs only the table's size, an index one the rows it
    /// reaches.
    pub(crate) fn stat_scan_filter(&self, table: &str, filter: &bson::Document) {
        if !self.tracking() || table.starts_with("__") || !self.has_heap(table) {
            return;
        }
        if self.index_read(table, filter).is_none() && self.collection_scan(table, filter) {
            let total = self
                .storage
                .count_matching(self.db(), table, &bson::Document::new(), None)
                .unwrap_or(0);
            self.stat_seq_scan(table, total as i64);
            return;
        }
        let rows = self
            .storage
            .find_matching(self.db(), table, filter)
            .unwrap_or_default();
        self.stat_scan(table, filter, &rows);
    }

    /// Run `scan` with its sequential scan's count held back: the scan's
    /// table and visible tuples, if it ran one, for `stat_seq_scan_to` once
    /// the LIMIT over it is known (RP-224).
    pub(crate) fn deferring_seq_scan<T>(
        &self,
        scan: impl FnOnce() -> T,
    ) -> (T, Option<(String, i64)>) {
        DEFERRED_SEQ.with(|d| *d.borrow_mut() = Some(None));
        let out = scan();
        let held = DEFERRED_SEQ.with(|d| d.borrow_mut().take().flatten());
        (out, held)
    }

    /// A sequential scan of `table` (`total` visible tuples) that a LIMIT
    /// stopped once it returned the tuple at `last` -- or, `None`, read to
    /// the end: the tuples and pages up to there (RP-224).
    pub(crate) fn stat_seq_scan_to(&self, table: &str, total: i64, last: Option<i64>) {
        if !self.tracking() || table.starts_with("__") {
            return;
        }
        let Some(ctid) = last else {
            self.stat_seq_scan(table, total);
            return;
        };
        let tuples = tuples_through(&self.storage, self.db(), table, ctid).unwrap_or(total);
        let rel = self.relation_oid(table).unwrap_or(0);
        self.stats().seq_scan(rel, tuples);
        if self.has_heap(table) {
            self.stat_pages(table, 0..=ctid / 65536);
        }
    }

    pub(crate) fn stat_seq_scan(&self, table: &str, tuples: i64) {
        if !self.tracking() || table.starts_with("__") {
            return;
        }
        let rel = self.relation_oid(table).unwrap_or(0);
        self.stats().seq_scan(rel, tuples);
        self.stat_heap_pages(table);
    }

    /// An index scan of `index` on `table` returned `n` entries and
    /// fetched as many live heap tuples, at `ctids`.
    pub(crate) fn stat_index_scan(&self, table: &str, index_oid: i64, ctids: &[i64]) {
        if !self.tracking() || table.starts_with("__") || index_oid == 0 {
            return;
        }
        let s = self.stats();
        let n = ctids.len() as i64;
        s.index_scan(index_oid, n, n);
        let capacity = self.buffer_pages();
        // The descent: the metapage, then a page a level down to the leaf.
        s.pages(index_oid, 0..=self.stat_btree_levels(table), capacity);
        let mut blocks: Vec<i64> = ctids.iter().map(|c| c / 65536).collect();
        blocks.dedup();
        self.stat_pages(table, blocks);
    }

    /// A VACUUM (`analyze` false) or ANALYZE of `table` reports what it
    /// found: the live rows, and the dead tuples left on the heap.
    pub(crate) fn stat_maintained(&self, table: &str, analyze: bool) -> PgWireResult<()> {
        if !self.tracking() || !self.has_heap(table) {
            return Ok(());
        }
        // A count, not the rows: decoding every row to count them was half
        // of a VACUUM of a large table.
        let live = self
            .storage
            .count_matching(self.db(), table, &bson::Document::new(), None)
            .map_err(|e| Self::storage_err("could not read", e))? as i64;
        let dead = self.dead_tuple_count(table);
        let rel = self.relation_oid(table).unwrap_or(0);
        let s = self.stats();
        if analyze {
            s.report_analyze(rel, live, dead);
        } else {
            s.report_vacuum(rel, live, dead);
        }
        Ok(())
    }

    pub(crate) fn stat_truncated(&self, table: &str) {
        if table.starts_with("__") {
            return;
        }
        let rel = self.relation_oid(table).unwrap_or(0);
        self.stats().truncated(rel);
    }

    /// A user function's call ended: counted when `track_functions` covers
    /// its language (`pl`: the procedural ones; `all`: SQL too).
    pub(crate) fn stat_function_call(&self, oid: i64, language: &str, total: i64, own: i64) {
        let track = self.stat_setting("track_functions").unwrap_or_default();
        let counted = match track.to_ascii_lowercase().as_str() {
            "all" => true,
            "pl" => !matches!(language, "sql" | "c" | "internal"),
            _ => false,
        };
        if counted {
            self.stats().function_call(oid, total, own);
        }
    }

    /// A command starts a transaction, unless it is in a block: one the
    /// message cycle's end ends, if nothing does sooner.
    pub(crate) fn stat_xact_start(&self) {
        if !self
            .in_transaction
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.stat_implicit
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert(false);
        }
    }

    /// An error ended the command: outside a block, the transaction it was
    /// in rolls back.
    pub(crate) fn stat_xact_failed(&self) {
        if self
            .in_transaction
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        if let Some(failed) = self
            .stat_implicit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            *failed = true;
        }
    }

    /// The transaction is over, or set aside: the message cycle's end has
    /// none of it left to end.
    pub(crate) fn stat_xact_take(&self) {
        self.stat_implicit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    /// A transaction has ended (`AtEOXact_PgStat`, and the catalog caches'
    /// `AtEOXact_Inval`): its counts are kept, and its reads' snapshot goes
    /// (RP-1318). Every way a transaction ends comes here, and once.
    pub(crate) fn stat_xact_end(&self, commit: bool) {
        self.stat_xact_take();
        if self.backend_pid.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return;
        }
        self.stats().end_xact(commit);
        self.catcache_end_xact(commit);
    }

    /// The session ends (`pgstat_shutdown_hook`), once: an open block
    /// aborts, and its counts and times go out with how it ended.
    pub(crate) fn stat_end_session(&self, in_block: bool) {
        use std::sync::atomic::Ordering::Relaxed;
        if self.stat_ended.swap(true, Relaxed) {
            return;
        }
        let s = self.stats();
        if in_block {
            s.end_xact(false);
        }
        let how = if self.backend.terminate.load(Relaxed) {
            Disconnect::Killed
        } else if self.stat_abandoned.load(Relaxed) {
            Disconnect::Abandoned
        } else {
            Disconnect::Normal
        };
        s.disconnect(
            self.stat_session_start.elapsed().as_secs_f64() * 1000.0,
            how,
        );
    }

    // ------------------------------------------------------------ the SQL

    /// `pg_stat_*`: a counter read, a flush forced, a snapshot or a counter
    /// reset.
    pub(crate) fn pgstat_call(&self, name: &str, args: &[Bson]) -> PgWireResult<Bson> {
        let s = self.stats();
        let c = self.consistency();
        let oid = || -> i64 {
            match args.first() {
                Some(Bson::Null) | None => -1,
                Some(v) => crate::bson_i64(v)
                    .or_else(|| secantus_pgplan::regclass_oid(v))
                    .unwrap_or(-1),
            }
        };
        let int = |v: i64| Bson::Int64(v);
        match name {
            "pg_stat_force_next_flush" => {
                s.force_next_flush();
                return Ok(VOID);
            }
            "pg_stat_clear_snapshot" => {
                s.clear_snapshot();
                return Ok(VOID);
            }
            "pg_stat_get_snapshot_timestamp" => return Ok(time(s.snapshot_timestamp())),
            // A record per backend running the command (RP-100).
            "pg_stat_get_progress_info" => {
                let cmd = match args.first() {
                    Some(Bson::String(c)) => c.clone(),
                    _ => return Ok(Bson::Array(Vec::new())),
                };
                let rows = crate::progress::info(s.store, &cmd)
                    .map_err(|m| Self::user_error("22023", m))?;
                let names: Vec<String> = ["pid", "datid", "relid"]
                    .iter()
                    .map(|n| (*n).to_string())
                    .chain((1..=20).map(|i| format!("param{i}")))
                    .collect();
                let types: Vec<&str> = ["int4", "oid", "oid"]
                    .into_iter()
                    .chain(std::iter::repeat_n("int8", 20))
                    .collect();
                let strings =
                    |v: Vec<String>| Bson::Array(v.into_iter().map(Bson::String).collect());
                return Ok(Bson::Array(
                    rows.into_iter()
                        .map(|fields| {
                            let mut d = bson::Document::new();
                            d.insert(secantus_pgplan::RECORD_KEY, Bson::Array(fields));
                            d.insert(
                                secantus_pgplan::RECORD_TYPES_KEY,
                                strings(types.iter().map(|t| (*t).to_string()).collect()),
                            );
                            d.insert(secantus_pgplan::RECORD_NAMES_KEY, strings(names.clone()));
                            Bson::Document(d)
                        })
                        .collect(),
                ));
            }
            // A slot's counters (RP-1712): `pgstat_fetch_replslot` finds no
            // entry for a slot this server never decoded through, and
            // PostgreSQL 15 then answers the name with every counter zero
            // and `stats_reset` NULL.
            "pg_stat_get_replication_slot" => {
                let slot = match args.first() {
                    Some(Bson::String(n)) => n.clone(),
                    _ => return Ok(Bson::Null),
                };
                let names = [
                    "slot_name",
                    "spill_txns",
                    "spill_count",
                    "spill_bytes",
                    "stream_txns",
                    "stream_count",
                    "stream_bytes",
                    "total_txns",
                    "total_bytes",
                    "stats_reset",
                ];
                let types = ["text"]
                    .into_iter()
                    .chain(std::iter::repeat_n("int8", 8))
                    .chain(["timestamptz"]);
                let mut fields = vec![Bson::String(slot)];
                fields.extend(std::iter::repeat_n(Bson::Int64(0), 8));
                fields.push(Bson::Null);
                let strings =
                    |v: Vec<String>| Bson::Array(v.into_iter().map(Bson::String).collect());
                let mut d = bson::Document::new();
                d.insert(secantus_pgplan::RECORD_KEY, Bson::Array(fields));
                d.insert(
                    secantus_pgplan::RECORD_TYPES_KEY,
                    strings(types.map(str::to_string).collect()),
                );
                d.insert(
                    secantus_pgplan::RECORD_NAMES_KEY,
                    strings(names.map(str::to_string).to_vec()),
                );
                return Ok(Bson::Document(d));
            }
            "pg_stat_reset" => {
                s.reset_database();
                return Ok(VOID);
            }
            "pg_stat_reset_single_table_counters" | "pg_stat_reset_single_function_counters" => {
                let o = oid();
                if o >= 0 {
                    s.reset_single(name.ends_with("function_counters"), o);
                }
                return Ok(VOID);
            }
            _ => {}
        }
        let o = oid();
        if o < 0 {
            return Ok(Bson::Null);
        }
        if let Some(field) = name.strip_prefix("pg_stat_get_db_") {
            let e = s.db_entry(c, o).unwrap_or_default();
            return Ok(match field {
                // Every status entry in the database, the background
                // processes' (no database) included (RP-1141).
                "numbackends" => Bson::Int32(
                    s.numbackends(o)
                        + if o == 0 {
                            crate::background::running(&self.storage).len() as i32
                        } else {
                            0
                        },
                ),
                "xact_commit" => int(e.xact_commit),
                "xact_rollback" => int(e.xact_rollback),
                "blocks_fetched" => int(e.blocks_fetched),
                "blocks_hit" => int(e.blocks_hit),
                "tuples_returned" => int(e.tuples_returned),
                "tuples_fetched" => int(e.tuples_fetched),
                "tuples_inserted" => int(e.tuples_inserted),
                "tuples_updated" => int(e.tuples_updated),
                "tuples_deleted" => int(e.tuples_deleted),
                "deadlocks" => int(e.deadlocks),
                // No standby, so no recovery conflicts; nothing spills to
                // temporary files here.
                "conflict_all" | "temp_files" | "temp_bytes" => int(0),
                // Data checksums are off (`initdb` without `-k`).
                "checksum_failures" | "checksum_last_failure" => Bson::Null,
                // `track_io_timing` is off.
                "blk_read_time" | "blk_write_time" => Bson::Double(0.0),
                "session_time" => Bson::Double(e.session_time),
                "active_time" => Bson::Double(e.active_time),
                "idle_in_transaction_time" => Bson::Double(e.idle_in_transaction_time),
                "sessions" => int(e.sessions),
                "sessions_abandoned" => int(e.sessions_abandoned),
                "sessions_fatal" => int(e.sessions_fatal),
                "sessions_killed" => int(e.sessions_killed),
                "stat_reset_time" => time(e.stat_reset_timestamp),
                _ => Bson::Null,
            });
        }
        if let Some(field) = name.strip_prefix("pg_stat_get_xact_") {
            if let Some(f) = field.strip_prefix("function_") {
                let Some(e) = s.xact_func(o) else {
                    return Ok(Bson::Null);
                };
                return Ok(match f {
                    "calls" => int(e.calls),
                    "total_time" => Bson::Double(e.total_time as f64 / 1000.0),
                    _ => Bson::Double(e.self_time as f64 / 1000.0),
                });
            }
            let e = s.xact_rel(o).unwrap_or_default();
            return Ok(int(match field {
                "numscans" => e.numscans,
                "tuples_returned" => e.tuples_returned,
                "tuples_fetched" => e.tuples_fetched,
                "tuples_inserted" => e.tuples_inserted,
                "tuples_updated" => e.tuples_updated,
                "tuples_deleted" => e.tuples_deleted,
                "tuples_hot_updated" => e.tuples_hot_updated,
                "blocks_fetched" => e.blocks_fetched,
                _ => e.blocks_hit,
            }));
        }
        if let Some(f) = name.strip_prefix("pg_stat_get_function_") {
            let Some(e) = s.func_entry(c, o) else {
                return Ok(Bson::Null);
            };
            return Ok(match f {
                "calls" => int(e.calls),
                "total_time" => Bson::Double(e.total_time as f64 / 1000.0),
                _ => Bson::Double(e.self_time as f64 / 1000.0),
            });
        }
        let e = s.rel_entry(c, o).unwrap_or_default();
        Ok(match name.trim_start_matches("pg_stat_get_") {
            "numscans" => int(e.numscans),
            "tuples_returned" => int(e.tuples_returned),
            "tuples_fetched" => int(e.tuples_fetched),
            "tuples_inserted" => int(e.tuples_inserted),
            "tuples_updated" => int(e.tuples_updated),
            "tuples_deleted" => int(e.tuples_deleted),
            "tuples_hot_updated" => int(e.tuples_hot_updated),
            "live_tuples" => int(e.live_tuples),
            "dead_tuples" => int(e.dead_tuples),
            "mod_since_analyze" => int(e.changes_since_analyze),
            "ins_since_vacuum" => int(e.inserts_since_vacuum),
            "blocks_fetched" => int(e.blocks_fetched),
            "blocks_hit" => int(e.blocks_hit),
            "last_vacuum_time" => time(e.vacuum_timestamp),
            "last_autovacuum_time" => time(e.autovac_vacuum_timestamp),
            "last_analyze_time" => time(e.analyze_timestamp),
            "last_autoanalyze_time" => time(e.autovac_analyze_timestamp),
            "vacuum_count" => int(e.vacuum_count),
            "autovacuum_count" => int(e.autovac_vacuum_count),
            "analyze_count" => int(e.analyze_count),
            "autoanalyze_count" => int(e.autovac_analyze_count),
            _ => Bson::Null,
        })
    }
}

/// A B-tree's levels above its leaves for `rows` entries, as a freshly
/// built one has them: a leaf holds about 367 int4 entries, an inner page
/// about 286 downlinks.
fn btree_levels(rows: f64) -> i64 {
    let mut pages = (rows / 367.0).ceil().max(1.0);
    let mut levels = 1;
    while pages > 1.0 {
        pages = (pages / 286.0).ceil();
        levels += 1;
    }
    levels
}

/// A streamed scan's statistics, settled when it ends.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScanStat {
    stats: Stats,
    rel: i64,
    index: Option<i64>,
    blocks: u32,
    capacity: usize,
    levels: i64,
    /// The heap's visible tuples; `None` where they are the rows returned.
    total: Option<i64>,
}

impl ScanStat {
    /// The scan ended having returned `returned` rows: a sequential scan
    /// read the heap's visible tuples and every page; an index scan
    /// returned its entries through the index's descent.
    pub(crate) fn finish(&self, returned: i64) {
        self.finish_at(returned, None);
    }

    /// As `finish`, for a scan a LIMIT stopped once it returned the tuple
    /// at `last`, the `tuples` up to it (`tuples_through`): a sequential
    /// scan read the heap up to there (RP-224).
    pub(crate) fn finish_at(&self, returned: i64, last: Option<(i64, i64)>) {
        if let (None, Some((ctid, tuples))) = (self.index, last) {
            self.stats.seq_scan(self.rel, tuples);
            self.stats.pages(self.rel, 0..=ctid / 65536, self.capacity);
            return;
        }
        match self.index {
            Some(ix) => {
                self.stats.index_scan(ix, returned, returned);
                self.stats.pages(ix, 0..=self.levels, self.capacity);
            }
            None => {
                self.stats
                    .seq_scan(self.rel, self.total.unwrap_or(returned));
                self.stats
                    .pages(self.rel, 0..i64::from(self.blocks), self.capacity);
            }
        }
    }
}

/// A stored row's ctid, read from its bytes without decoding the row.
fn raw_ctid(bytes: &[u8]) -> Option<i64> {
    match bson::RawDocument::from_bytes(bytes)
        .ok()?
        .get("__sys_ctid")
        .ok()??
    {
        bson::RawBsonRef::Int64(v) => Some(v),
        bson::RawBsonRef::Int32(v) => Some(i64::from(v)),
        _ => None,
    }
}
