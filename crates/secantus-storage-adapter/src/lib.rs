//! `secantus-storage-adapter` — R4b: bridge the WiredTiger-backed
//! `secantus_storage::Storage` to the `secantus_commands::Storage` trait the
//! Rust server (R4a) dispatches against.
//!
//! The command crate stays WiredTiger-free by depending only on the trait; this
//! crate — which *does* link WiredTiger (via `secantus-storage`) and is therefore
//! excluded from the clean workspace and CI-validated only — supplies the
//! concrete implementation. It is a near-identity over the matching method
//! signatures, plus two translations:
//!
//! * **Hints:** the command seam passes the raw `hint` as `Bson`
//!   (`RawHint`); here it becomes a `secantus_storage::Hint`
//!   (`String` ⇒ `Name`, document ⇒ `KeySpec`).
//! * **Errors:** `secantus_storage::StorageError` → `secantus_commands::
//!   StorageError`, so duplicate keys keep their `keyPattern`/`keyValue`, bad
//!   hints / unsupported query constructs become a `BadValue` (2) write error,
//!   and engine/IO faults become `Internal`.

use secantus_commands::catalog_stats::{Features, INDEX_FEATURES};
use secantus_commands::storage::Pull;
use secantus_commands::vars::Vars;
use secantus_commands::MAX_GETMORE_BATCH_BYTES;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use bson::{Bson, Document};
use secantus_commands::storage::RecordId;
use secantus_commands::storage::{
    ChangeStreamBatch, ChangeStreamOptions, ChangeStreamScope, Collation, DuplicateKey, IdKeyRows,
    MatchedRows, RawHint, Storage as CmdStorage, StorageError, UpdateOutcome,
};
use secantus_commands::storage::{
    NewSearchIndex, SearchIndex, SearchIndexVersion, VectorField, VectorQuery, VectorSimilarity,
};
use secantus_storage::changestreams::{self, Scope as WtScope};
use secantus_storage::oplog_entry as wt_oplog_entry;
use secantus_storage::search_index as wt_search;
use secantus_storage::{
    ExplainPlan, Hint, Storage as WtStorage, StorageError as WtError, UserTransactionHandle,
};

/// Wraps a shared WiredTiger-backed `Storage` and presents it as the command
/// layer's `Storage`. Construct with [`StorageAdapter::new`] and hand the
/// resulting `Arc<dyn secantus_commands::Storage>` to `secantus_server::bind`.
pub struct StorageAdapter {
    inner: Arc<WtStorage>,
    /// Per `(db, collection, index)`: how many plans have read the index, and
    /// since when (`None`: since this process began). In memory, as mongod
    /// keeps its own, so a restart starts every count again.
    index_use: Mutex<HashMap<(String, String, String), IndexUse>>,
    /// Those uses by the kind of index (`serverStatus`'s `indexStats`).
    feature_use: [AtomicI64; INDEX_FEATURES],
    /// The time-series buckets held in memory: a restart starts it empty.
    open_buckets: secantus_commands::OpenBuckets,
    /// The spill engine, opened by the first stage that spills (RM-325).
    spill: Arc<secantus_storage::spill::SpillEngine>,
}

/// The fields the PostgreSQL server stamps on a SQL table's row for its
/// system columns (`ctid`, `xmin`, ...): that server's alone. The MongoDB
/// server shows the row without them, so a table written over the
/// PostgreSQL wire reads as its columns (Joe, 2026-10-23). They are kept
/// beside the record (RP-1074), except in a row a replay of the oplog wrote,
/// until the PostgreSQL server next writes it.
const SQL_SYSTEM_PREFIX: &str = "__sys_";

/// Might `blob` hold a SQL system field? (Every document a MongoDB client
/// wrote is answered by this check alone.) The fields are top-level, so only
/// the top-level field names are read, element by element, never the values:
/// a scan of every byte cost a debug build 15 s over 110 one-megabyte
/// documents. A document that does not parse answers yes, and the full
/// path decides.
fn may_hold_sql_system_fields(blob: &[u8]) -> bool {
    let Ok(raw) = bson::RawDocument::from_bytes(blob) else {
        return true;
    };
    raw.into_iter().any(|item| match item {
        Ok((key, _)) => key.starts_with(SQL_SYSTEM_PREFIX),
        Err(_) => true,
    })
}

/// `blob` without the SQL system fields.
fn without_sql_system_fields(blob: Vec<u8>) -> Vec<u8> {
    let Ok(raw) = bson::RawDocument::from_bytes(&blob) else {
        return blob;
    };
    let mut out = bson::RawDocumentBuf::new();
    for item in raw {
        let Ok((key, value)) = item else {
            return blob;
        };
        if !key.starts_with(SQL_SYSTEM_PREFIX) {
            out.append(key, value.to_raw_bson());
        }
    }
    out.into_bytes()
}

/// A document without the SQL system fields (see [`SQL_SYSTEM_PREFIX`]).
fn doc_without_sql_system_fields(mut doc: Document) -> Document {
    let keys: Vec<String> = doc
        .keys()
        .filter(|k| k.starts_with(SQL_SYSTEM_PREFIX))
        .cloned()
        .collect();
    for k in keys {
        doc.remove(&k);
    }
    doc
}

/// The table a namespace is kept in.
enum Stored {
    /// The collection registry.
    Catalog,
    /// The documents of the named collection.
    Collection(String),
}

/// One index's `$indexStats` accesses.
struct IndexUse {
    ops: i64,
    since: Option<bson::DateTime>,
    /// The kinds the index is of, read at its first use.
    features: Option<Features>,
}

/// `path` as the file system resolves it, whether or not it exists yet:
/// its deepest existing ancestor made canonical (links and `..` followed),
/// with the rest of it after.
fn resolved(path: &std::path::Path) -> std::path::PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut missing = Vec::new();
    let mut at = absolute.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(at) {
            return missing.iter().rev().fold(real, |p, part| p.join(part));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                at = parent;
            }
            _ => return absolute,
        }
    }
}

/// Whether `path` is `store` or inside it.
fn within(store: &std::path::Path, path: &std::path::Path) -> bool {
    resolved(path).starts_with(resolved(store))
}

impl StorageAdapter {
    /// The events of `scope` in the oplog entries `rows`, which follow
    /// `after_seq`.
    fn project_entries(
        &self,
        scope: &ChangeStreamScope,
        opts: &ChangeStreamOptions,
        after_seq: i64,
        rows: Vec<(i64, Vec<u8>)>,
    ) -> Result<ChangeStreamBatch, StorageError> {
        let wt_scope = to_wt_scope(scope);
        let mut events: Vec<Vec<u8>> = Vec::new();
        let (mut counted, mut read) = (0, 0);
        let mut new_position = after_seq;
        let mut invalidated = false;
        let mut fatal: Option<(i32, String)> = None;
        for (seq, blob) in rows {
            // Always advance the position past a scanned entry, even when it
            // projects to nothing (noop heartbeats / other-scope writes) — that
            // keeps the resume token moving and the next poll cheap.
            new_position = seq;
            let stored = secantus_commands::bsondoc::from_bytes(blob.as_slice())
                .map_err(|e| StorageError::Internal(format!("oplog decode: {e}")))?;
            // An `applyOps` entry (a transaction's writes, a batch's) is
            // several events, each told apart by its place in the entry
            // (`txnOpIndex`).
            for entry in wt_oplog_entry::unwind(&stored) {
                // `startAtOperationTime`: nothing before it is an event.
                if let Some(start) = opts.start_ts {
                    if matches!(entry.get("ts"), Some(bson::Bson::Timestamp(t)) if *t < start) {
                        continue;
                    }
                }
                // Resuming from an event inside an entry: the ones before it
                // were delivered.
                if let Some((at, index)) = opts.resume_skip {
                    if at == seq
                        && entry.get_i64(wt_oplog_entry::APPLY_OPS_INDEX).unwrap_or(0) < index
                    {
                        continue;
                    }
                }
                let projected = changestreams::project(
                    seq,
                    &entry,
                    &self.inner,
                    &opts.full_document,
                    &opts.full_document_before_change,
                    &wt_scope,
                    opts.show_expanded_events,
                );
                // A fatal projection error (e.g. fullDocument: required with
                // changeStreamPreAndPostImages disabled) ends the stream with an
                // ok: 0 reply rather than tearing down the poll — surface it via the
                // batch so the producer/getMore can report it. mongod 6.0.16 answers
                // a missing required pre-/post-image with 47 `NoMatchingDocument`
                // (measured 2026-08-29), NOT the 280 it uses when a pipeline strips
                // the resume token — every storage-side fatal here is the former.
                let (event, invalidates) = match projected {
                    Ok(v) => v,
                    Err(WtError::ChangeStreamFatal(m)) => {
                        fatal = Some((47, m));
                        break;
                    }
                    Err(e) => return Err(map_err(e)),
                };
                if let Some(ev) = event {
                    let trigger = invalidates.then(|| ev.clone());
                    push_event(&mut events, &ev)?;
                    if let Some(trigger) = trigger {
                        // An invalidating event (drop / rename / dropDatabase on the
                        // watched scope) is followed by a synthesized terminal
                        // `invalidate` event, then the cursor closes — mirroring
                        // `commands.py`'s producer (project → invalidate_event → break).
                        let inv =
                            changestreams::invalidate_event(&trigger, &entry).map_err(map_err)?;
                        push_event(&mut events, &inv)?;
                        invalidated = true;
                        break;
                    }
                }
            }
            // An event can be far larger than its entry: a batch of them is
            // enough, and the next read goes on from here.
            let bytes: usize = events[counted..].iter().map(Vec::len).sum();
            counted = events.len();
            read += bytes;
            if fatal.is_some() || invalidated || read >= MAX_GETMORE_BATCH_BYTES {
                break;
            }
        }
        Ok(ChangeStreamBatch {
            events,
            new_position,
            invalidated,
            fatal,
        })
    }

    /// Refuse a path an archive command would write that is this server's
    /// own data directory or inside it: an archive written there can
    /// replace a file of the open store, and one extracted there does.
    fn outside_the_store(
        &self,
        command: &str,
        field: &str,
        path: &str,
    ) -> Result<(), StorageError> {
        let home = std::path::Path::new(self.inner.home());
        if home.is_dir() && within(home, std::path::Path::new(path)) {
            return Err(StorageError::WriteError {
                code: 20,
                errmsg: format!(
                    "secantusAdmin.{command}: {field} is inside the data directory of the \
                     running server: {path}"
                ),
                exec: false,
            });
        }
        Ok(())
    }

    /// A row of `db.coll` as the MongoDB server shows it: a SQL table's
    /// (one the PostgreSQL server's catalog lists) without the SQL system
    /// fields, any other unchanged. The catalog is asked once per `view`,
    /// and only when a row holds the prefix at all.
    fn sql_view<'a>(&'a self, db: &'a str, coll: &'a str) -> impl FnMut(Vec<u8>) -> Vec<u8> + 'a {
        let mut sql_table: Option<bool> = None;
        move |blob: Vec<u8>| {
            if !may_hold_sql_system_fields(&blob) {
                return blob;
            }
            let is_sql = *sql_table.get_or_insert_with(|| {
                self.inner
                    .find_matching(db, "__sql_catalog__", &bson::doc! {"_id": coll})
                    .is_ok_and(|rows| !rows.is_empty())
            });
            if is_sql {
                without_sql_system_fields(blob)
            } else {
                blob
            }
        }
    }

    /// [`Self::sql_view`] for a decoded document (a post-image).
    fn sql_doc_view(&self, db: &str, coll: &str, doc: Document) -> Document {
        if !doc.keys().any(|k| k.starts_with(SQL_SYSTEM_PREFIX)) {
            return doc;
        }
        let is_sql = self
            .inner
            .find_matching(db, "__sql_catalog__", &bson::doc! {"_id": coll})
            .is_ok_and(|rows| !rows.is_empty());
        if is_sql {
            doc_without_sql_system_fields(doc)
        } else {
            doc
        }
    }

    pub fn new(inner: Arc<WtStorage>) -> Self {
        let cache_mb = secantus_storage::spill::cache_mb(secantus_commands::mem_limit_mb());
        let spill = Arc::new(if inner.in_memory() || inner.home().is_empty() {
            secantus_storage::spill::SpillEngine::temporary(cache_mb)
        } else {
            secantus_storage::spill::SpillEngine::new(std::path::Path::new(inner.home()), cache_mb)
        });
        StorageAdapter {
            inner,
            index_use: Mutex::new(HashMap::new()),
            feature_use: Default::default(),
            open_buckets: secantus_commands::OpenBuckets::new(),
            spill,
        }
    }

    fn index_use_map(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<(String, String, String), IndexUse>> {
        self.index_use.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An index made now: its count starts at nothing, from now.
    fn index_created(&self, db: &str, coll: &str, name: &str) {
        self.index_use_map().insert(
            (db.to_string(), coll.to_string(), name.to_string()),
            IndexUse {
                ops: 0,
                since: Some(bson::DateTime::now()),
                features: None,
            },
        );
    }

    /// Where the namespace `db.coll` is kept. `None`: not in a collection
    /// of the registry (a set member's `local.oplog.rs` is a table of its
    /// own that no registry row names).
    fn stored_as(&self, db: &str, coll: &str) -> Option<Stored> {
        if (db, coll) == ("local", "oplog.rs") {
            return None;
        }
        // A `system.views` that is not a collection is answered from the
        // collection registry's view rows. A store of this format keeps a
        // view as a document of a `system.views` collection, so it is a
        // collection whenever the database has a view.
        if coll == "system.views" && !self.inner.collection_exists(db, coll).unwrap_or(false) {
            return Some(Stored::Catalog);
        }
        // A `system.buckets.<name>` that is not a collection of its own is
        // answered as the time-series collection it belongs to. Its buckets
        // are a collection of their own, so this holds only for a
        // time-series collection a kill left without its bucket collection
        // (`create_missing_buckets` makes it as the store opens).
        if let Some(base) = coll.strip_prefix(secantus_commands::BUCKETS_PREFIX) {
            let derived = self
                .inner
                .get_collection_options(db, base)
                .is_ok_and(|o| o.contains_key("timeseries"))
                && !self.inner.collection_exists(db, coll).unwrap_or(false);
            if derived {
                return Some(Stored::Collection(base.to_string()));
            }
        }
        Some(Stored::Collection(coll.to_string()))
    }

    /// Count a use of an index of these kinds.
    fn features_used(&self, features: Features) {
        for (at, uses) in self.feature_use.iter().enumerate() {
            if features >> at & 1 == 1 {
                uses.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Forget the counts of the indexes `gone` picks out.
    fn indexes_gone(&self, gone: impl Fn(&str, &str, &str) -> bool) {
        self.index_use_map()
            .retain(|(db, coll, name), _| !gone(db, coll, name));
    }
}

impl CmdStorage for StorageAdapter {
    fn spill_tables(&self) -> Option<Arc<dyn secantus_commands::storage::SpillTables>> {
        Some(self.spill.clone())
    }

    fn open_spill_engine(
        &self,
    ) -> Result<Option<secantus_commands::storage::SpillOpening>, String> {
        let record = self.spill.open().map_err(|e| e.to_string())?;
        Ok(record.map(|r| secantus_commands::storage::SpillOpening {
            config: r.config,
            messages: r.messages,
            open: r.open,
            dropped_idents: r.dropped_idents,
        }))
    }

    fn open_buckets(&self) -> Option<&secantus_commands::OpenBuckets> {
        Some(&self.open_buckets)
    }

    fn storage_cache_bytes(&self) -> u64 {
        self.inner.cache_bytes()
    }

    fn in_memory(&self) -> bool {
        self.inner.in_memory()
    }

    fn opening(&self) -> Option<secantus_commands::storage::StoreOpening> {
        let r = self.inner.open_record();
        Some(secantus_commands::storage::StoreOpening {
            started: r.started,
            lock_file: r
                .lock_file
                .as_ref()
                .map(|l| (l.path.clone(), l.unclean, l.took)),
            new_store: r.new_store,
            wt_config: r.wt_config.clone(),
            wt_open: r.wt_open,
            wt_messages: r.wt_messages.clone(),
            recovery_timestamp: r.recovery_timestamp,
            open: r.open,
        })
    }

    fn data_path(&self) -> Option<String> {
        Some(self.inner.home().to_string())
    }

    fn peek_cluster_time(&self) -> bson::Timestamp {
        // Gossip must never fail a command — fall back to a zero timestamp
        // if the (read-only, mints-once-on-virgin) peek somehow errors.
        self.inner.peek_cluster_time().unwrap_or(bson::Timestamp {
            time: 0,
            increment: 0,
        })
    }

    fn current_cluster_time(&self) -> bson::Timestamp {
        self.inner
            .current_cluster_time()
            .unwrap_or(bson::Timestamp {
                time: 0,
                increment: 0,
            })
    }

    fn snapshot_clock(&self) -> Option<(bson::Timestamp, bson::Timestamp)> {
        if !self.inner.is_timestamped() {
            return None;
        }
        let oldest = self.inner.oldest_ts().ok()?;
        Some((self.inner.all_committed_ts(), oldest))
    }

    fn read_at(&self, at: bson::Timestamp, f: &mut dyn FnMut()) -> Result<(), StorageError> {
        self.inner.read_at(at, f).map_err(map_err)
    }

    fn outside_read_at(&self, f: &mut dyn FnMut()) {
        self.inner.outside_read_at(f);
    }

    fn majority_point(&self) -> Result<Option<bson::Timestamp>, StorageError> {
        self.inner.majority_point().map_err(map_err)
    }

    fn wait_for_majority(
        &self,
        at: bson::Timestamp,
        timeout: std::time::Duration,
    ) -> Result<bool, StorageError> {
        self.inner.wait_for_majority(at, timeout).map_err(map_err)
    }

    fn majority_tail_seq(&self) -> i64 {
        self.inner.majority_tail_seq()
    }

    fn wait_for_majority_oplog(&self, after_seq: i64, timeout_ms: u64) -> i64 {
        self.inner.wait_for_majority_oplog(after_seq, timeout_ms)
    }

    fn stable_checkpoint_seq(&self) -> i64 {
        self.inner.stable_checkpoint_seq()
    }

    fn begin_user_transaction(&self) -> Result<Box<dyn std::any::Any + Send>, StorageError> {
        let mut h = self.inner.begin_user_transaction().map_err(map_err)?;
        // A collection a MongoDB transaction creates is registered when it
        // commits: two that create one conflict at the second commit
        // (measured 8.2.11, 2026-10-14).
        h.set_defer_collection_creates(true);
        Ok(Box::new(h))
    }

    fn run_in_user_transaction(
        &self,
        handle: &mut (dyn std::any::Any + Send),
        f: &mut dyn FnMut() -> Document,
    ) -> Result<Document, StorageError> {
        let h = handle
            .downcast_mut::<UserTransactionHandle>()
            .ok_or_else(|| StorageError::Internal("bad transaction handle".into()))?;
        self.inner.with_user_transaction(h, f).map_err(map_err)
    }

    fn check_in_user_transaction(
        &self,
        handle: &mut (dyn std::any::Any + Send),
        f: &mut dyn FnMut(),
    ) -> Result<(), StorageError> {
        let h = handle
            .downcast_mut::<UserTransactionHandle>()
            .ok_or_else(|| StorageError::Internal("bad transaction handle".into()))?;
        self.inner
            .with_user_transaction_checks(h, f)
            .map_err(map_err)
    }

    fn take_write_conflict_cause(&self) -> Option<String> {
        secantus_storage::take_write_conflict_cause()
    }

    fn catalog_changed_since_snapshot(
        &self,
        handle: &(dyn std::any::Any + Send),
        db: &str,
        coll: &str,
    ) -> bool {
        handle
            .downcast_ref::<UserTransactionHandle>()
            .is_some_and(|h| h.catalog_changed_since_snapshot(db, coll))
    }

    fn commit_user_transaction(
        &self,
        handle: &mut (dyn std::any::Any + Send),
    ) -> Result<(), StorageError> {
        let h = handle
            .downcast_mut::<UserTransactionHandle>()
            .ok_or_else(|| StorageError::Internal("bad transaction handle".into()))?;
        self.inner.commit_user_transaction(h).map_err(map_err)
    }

    fn rollback_user_transaction(
        &self,
        handle: &mut (dyn std::any::Any + Send),
    ) -> Result<(), StorageError> {
        let h = handle
            .downcast_mut::<UserTransactionHandle>()
            .ok_or_else(|| StorageError::Internal("bad transaction handle".into()))?;
        self.inner.rollback_user_transaction(h).map_err(map_err)
    }

    fn split_change_event(&self, event: Document) -> Result<Vec<Document>, StorageError> {
        changestreams::stamp_split_event(event).map_err(map_err)
    }

    fn change_stream_poll(
        &self,
        scope: &ChangeStreamScope,
        opts: &ChangeStreamOptions,
        after_seq: i64,
        limit: usize,
    ) -> Result<ChangeStreamBatch, StorageError> {
        // The start is inclusive; after_seq is the last consumed. A stream
        // delivers only what a crash cannot take back.
        let rows = self
            .inner
            .read_majority_oplog(after_seq + 1, limit, MAX_GETMORE_BATCH_BYTES)
            .map_err(map_err)?;
        // `updateLookup` reads the document as majority-committed: at a
        // point no older than the entries just read.
        let looks_up =
            !rows.is_empty() && opts.full_document == changestreams::FULL_DOC_UPDATE_LOOKUP;
        let at = match looks_up && self.inner.is_timestamped() {
            true => self.inner.majority_point().map_err(map_err)?,
            false => None,
        };
        match at {
            Some(at) => self
                .inner
                .read_at(at, || self.project_entries(scope, opts, after_seq, rows))
                .map_err(map_err)?,
            None => self.project_entries(scope, opts, after_seq, rows),
        }
    }

    fn wait_for_oplog(&self, after_seq: i64, timeout_ms: u64) -> i64 {
        self.inner.wait_for_oplog(after_seq, timeout_ms)
    }

    fn notify_oplog_waiters(&self) {
        self.inner.notify_oplog_waiters();
    }

    fn wait_for_oplog_visibility(&self) {
        self.inner.wait_for_oplog_visibility();
    }

    fn oplog_tail_seq(&self) -> i64 {
        // The change-stream OPEN position (this trait method's only caller
        // is the open-seeding path): sync mode, the visible tail — the
        // minted tail can sit past an entry whose transaction has not
        // committed yet, and a watch opened there would permanently miss the
        // entry when it commits. Async mode, `oplog_open_seq` additionally
        // waits for the drainer to reach the minted tail so writes acked
        // before the open can't surface as post-open events.
        self.inner.oplog_open_seq()
    }

    fn oplog_floor_seq(&self) -> i64 {
        // History is lost only once entries have been pruned: until then the
        // oplog reaches its first entry, and a resume from before that finds
        // no token, as mongod's does (280; 8.2.11 gives 280 for every time
        // before its oplog's first entry).
        match self.inner.oplog_reaches_genesis() {
            Ok(true) => 0,
            _ => self.inner.oplog_floor_seq().unwrap_or(0),
        }
    }

    fn coll_mod_recording(
        &self,
        db: &str,
        coll: &str,
        opts: &Document,
        given: &Document,
    ) -> Result<(), StorageError> {
        let change = self.inner.catalog_change(&[(db, coll)]);
        self.inner
            .coll_mod_recording(db, coll, opts, given)
            .map_err(map_err)?;
        change.committed();
        Ok(())
    }

    fn set_oplog_session(&self, session: Option<(Vec<u8>, i64)>) {
        let decoded = session.and_then(|(lsid, txn)| {
            secantus_commands::bsondoc::from_bytes(lsid.as_slice())
                .ok()
                .map(|d| (d, txn))
        });
        secantus_storage::set_oplog_session(decoded);
    }

    fn set_retryable_session(&self, session: Option<(Vec<u8>, i64, Vec<i32>)>) {
        let decoded = session.and_then(|(lsid, txn, ids)| {
            secantus_commands::bsondoc::from_bytes(lsid.as_slice())
                .ok()
                .map(|d| (d, txn, ids))
        });
        secantus_storage::set_retryable_session(decoded);
    }

    fn remap_retryable_statements(&self, ids: Vec<i32>) {
        secantus_storage::remap_retryable_statements(ids);
    }

    fn set_statement_position(&self, position: Option<usize>) {
        secantus_storage::set_statement_position(position);
    }

    fn set_bucket_positions(&self, positions: Vec<usize>) {
        secantus_storage::set_bucket_positions(positions);
    }

    fn set_insert_positions(&self, positions: Option<Vec<usize>>) {
        secantus_storage::set_insert_positions(positions);
    }

    fn set_retry_image(&self, post: Option<bool>) {
        secantus_storage::set_retry_image(post);
    }

    fn take_last_retryable_ts(&self) -> Option<bson::Timestamp> {
        secantus_storage::take_last_retryable_ts()
    }

    fn take_last_commit_ts(&self) -> Option<bson::Timestamp> {
        secantus_storage::take_last_commit_ts()
    }

    fn take_last_logged_seq(&self) -> Option<i64> {
        secantus_storage::take_last_logged_seq()
    }

    fn finish_time_series_create(&self, db: &str, coll: &str) -> Result<(), StorageError> {
        self.inner
            .finish_time_series_create(db, coll)
            .map_err(map_err)
    }

    fn unreplicated(&self) -> Option<Box<dyn std::any::Any>> {
        Some(Box::new(secantus_storage::unreplicated()))
    }

    fn op_scope(&self) -> Option<Box<dyn std::any::Any>> {
        Some(Box::new(self.inner.op_scope()))
    }

    fn high_water_mark_token(&self, seq: i64) -> Vec<u8> {
        match changestreams::make_high_water_mark_token(seq) {
            Ok(doc) => {
                let mut buf = Vec::new();
                if secantus_commands::bsondoc::write(&doc, &mut buf).is_ok() {
                    buf
                } else {
                    Vec::new()
                }
            }
            Err(_) => Vec::new(),
        }
    }

    fn insert(
        &self,
        db: &str,
        coll: &str,
        docs: Vec<Vec<u8>>,
        ordered: bool,
    ) -> Result<(usize, Vec<Document>), StorageError> {
        // Same return shape (inserted_count, write_error docs) on both sides.
        self.inner.insert(db, coll, docs, ordered).map_err(map_err)
    }

    fn insert_from_oplog_application(
        &self,
        db: &str,
        coll: &str,
        docs: Vec<Vec<u8>>,
        ordered: bool,
    ) -> Result<(usize, Vec<Document>), StorageError> {
        self.inner
            .insert_from_oplog_application(db, coll, docs, ordered)
            .map_err(map_err)
    }

    fn update_matching(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        update: &Document,
        multi: bool,
        upsert: bool,
    ) -> Result<UpdateOutcome, StorageError> {
        let o = self
            .inner
            .update_matching(
                db,
                coll,
                filter,
                update,
                multi,
                upsert,
                &[],
                &secantus_commands::vars::Vars::new(),
                None,
                None,
                false,
            )
            .map_err(map_err)?;
        Ok(UpdateOutcome {
            matched: o.matched,
            modified: o.modified,
            upserted_id: o.upserted_id,
            post_image: o.post_image.map(|d| self.sql_doc_view(db, coll, d)),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn update_matching_array_filters(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        update: &Document,
        multi: bool,
        upsert: bool,
        array_filters: &[Document],
        let_vars: &Vars,
        collation: Option<&Collation>,
        validator: Option<&Document>,
        validator_moderate: bool,
        want_post_image: bool,
    ) -> Result<UpdateOutcome, StorageError> {
        let o = self
            .inner
            .update_matching_leveled(
                db,
                coll,
                filter,
                update,
                multi,
                upsert,
                array_filters,
                let_vars,
                collation,
                validator,
                validator_moderate,
                want_post_image,
            )
            .map_err(map_err)?;
        Ok(UpdateOutcome {
            matched: o.matched,
            modified: o.modified,
            upserted_id: o.upserted_id,
            post_image: o.post_image.map(|d| self.sql_doc_view(db, coll, d)),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn update_matching_pipeline(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        pipeline: &[Bson],
        multi: bool,
        upsert: bool,
        let_vars: &Vars,
        collation: Option<&Collation>,
        validator: Option<&Document>,
        validator_moderate: bool,
        want_post_image: bool,
    ) -> Result<UpdateOutcome, StorageError> {
        let o = self
            .inner
            .update_matching_pipeline(
                db,
                coll,
                filter,
                pipeline,
                multi,
                upsert,
                let_vars,
                collation,
                validator,
                validator_moderate,
                want_post_image,
            )
            .map_err(map_err)?;
        Ok(UpdateOutcome {
            matched: o.matched,
            modified: o.modified,
            upserted_id: o.upserted_id,
            post_image: o.post_image.map(|d| self.sql_doc_view(db, coll, d)),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn update_matching_pipeline_supplied(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        pipeline: &[Bson],
        multi: bool,
        upsert: bool,
        supplied: Option<&Document>,
        let_vars: &Vars,
        collation: Option<&Collation>,
        validator: Option<&Document>,
        validator_moderate: bool,
        want_post_image: bool,
    ) -> Result<UpdateOutcome, StorageError> {
        let o = self
            .inner
            .update_matching_pipeline_supplied(
                db,
                coll,
                filter,
                pipeline,
                multi,
                upsert,
                supplied,
                let_vars,
                collation,
                validator,
                validator_moderate,
                want_post_image,
            )
            .map_err(map_err)?;
        Ok(UpdateOutcome {
            matched: o.matched,
            modified: o.modified,
            upserted_id: o.upserted_id,
            post_image: o.post_image.map(|d| self.sql_doc_view(db, coll, d)),
        })
    }

    fn delete_matching(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        limit: usize,
    ) -> Result<usize, StorageError> {
        self.inner
            .delete_matching(
                db,
                coll,
                filter,
                limit,
                &secantus_commands::vars::Vars::new(),
                None,
            )
            .map_err(map_err)
    }

    #[allow(clippy::too_many_arguments)]
    fn delete_matching_with_let(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        limit: usize,
        let_vars: &Vars,
        collation: Option<&Collation>,
    ) -> Result<usize, StorageError> {
        self.inner
            .delete_matching(db, coll, filter, limit, let_vars, collation)
            .map_err(map_err)
    }

    fn delete_matching_hinted(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        limit: usize,
        let_vars: &Vars,
        collation: Option<&Collation>,
        hint: Option<RawHint<'_>>,
    ) -> Result<usize, StorageError> {
        let resolved = hint.map(to_hint);
        self.inner
            .delete_matching_hinted(
                db,
                coll,
                filter,
                limit,
                let_vars,
                collation,
                resolved.as_ref(),
            )
            .map_err(map_err)
    }

    fn count_matching(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
    ) -> Result<usize, StorageError> {
        self.inner
            .count_matching(db, coll, filter, None)
            .map_err(map_err)
    }

    fn count_collated(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        collation: Option<&Collation>,
    ) -> Result<usize, StorageError> {
        self.inner
            .count_matching(db, coll, filter, collation)
            .map_err(map_err)
    }

    fn find(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        sort: Option<&Document>,
        hint: Option<RawHint<'_>>,
    ) -> Result<Vec<Vec<u8>>, StorageError> {
        let resolved = hint.map(to_hint);
        self.inner
            .find_matching_with(
                db,
                coll,
                filter,
                sort,
                resolved.as_ref(),
                None,
                &secantus_commands::vars::Vars::new(),
            )
            .map(|docs| docs.into_iter().map(self.sql_view(db, coll)).collect())
            .map_err(map_err)
    }

    #[allow(clippy::too_many_arguments)]
    fn find_collated(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        sort: Option<&Document>,
        hint: Option<RawHint<'_>>,
        collation: Option<&Collation>,
        let_vars: &Vars,
    ) -> Result<Vec<Vec<u8>>, StorageError> {
        let resolved = hint.map(to_hint);
        self.inner
            .find_matching_with(
                db,
                coll,
                filter,
                sort,
                resolved.as_ref(),
                collation,
                let_vars,
            )
            .map(|docs| docs.into_iter().map(self.sql_view(db, coll)).collect())
            .map_err(map_err)
    }

    fn list_collections(&self, db: &str) -> Result<Vec<String>, StorageError> {
        self.inner.list_collections(db).map_err(map_err)
    }

    fn list_databases(&self) -> Result<Vec<String>, StorageError> {
        self.inner.list_databases().map_err(map_err)
    }

    fn create_collection(&self, db: &str, coll: &str) -> Result<bool, StorageError> {
        let created = self.inner.create_collection(db, coll).map_err(map_err)?;
        if created {
            self.indexes_gone(|d, c, _| (d, c) == (db, coll));
            self.index_created(db, coll, "_id_");
        }
        Ok(created)
    }

    fn create_collection_with_options(
        &self,
        db: &str,
        coll: &str,
        options: &Document,
    ) -> Result<bool, StorageError> {
        let created = self
            .inner
            .create_collection_with_options(db, coll, options)
            .map_err(map_err)?;
        if created {
            self.indexes_gone(|d, c, _| (d, c) == (db, coll));
            self.index_created(db, coll, "_id_");
        }
        Ok(created)
    }

    fn get_collection_options(&self, db: &str, coll: &str) -> Result<Document, StorageError> {
        // `system.buckets.<name>` of a time-series collection is not stored:
        // it reads as a view that derives the buckets from the measurements.
        if let Some(name) = coll.strip_prefix(secantus_commands::BUCKETS_PREFIX) {
            let base = self
                .inner
                .get_collection_options(db, name)
                .map_err(map_err)?;
            if base.contains_key("timeseries")
                && !self.inner.collection_exists(db, coll).map_err(map_err)?
            {
                let mut view = Document::new();
                view.insert("viewOn", name);
                view.insert(
                    "viewPipeline",
                    vec![bson::doc! { secantus_commands::BUCKETS_STAGE: name }],
                );
                return Ok(view);
            }
        }
        // `system.views` likewise: it lists the database's views, and its
        // time-series collections, when there are any.
        if coll == "system.views" && !self.inner.collection_exists(db, coll).map_err(map_err)? {
            for name in self.inner.list_collections(db).map_err(map_err)? {
                let options = self
                    .inner
                    .get_collection_options(db, &name)
                    .map_err(map_err)?;
                if options.contains_key("viewOn") || options.contains_key("timeseries") {
                    let mut view = Document::new();
                    view.insert("viewOn", coll);
                    view.insert(
                        "viewPipeline",
                        vec![bson::doc! { secantus_commands::VIEWS_STAGE: 1 }],
                    );
                    return Ok(view);
                }
            }
        }
        self.inner.get_collection_options(db, coll).map_err(map_err)
    }

    fn index_is_multikey(&self, db: &str, coll: &str, name: &str) -> bool {
        self.inner.index_is_multikey(db, coll, name)
    }

    fn matching_rows(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        hint: Option<RawHint<'_>>,
        collation: Option<&Collation>,
        let_vars: &Vars,
    ) -> Result<Option<MatchedRows>, StorageError> {
        let resolved = hint.map(to_hint);
        self.inner
            .matching_rows(db, coll, filter, resolved.as_ref(), collation, let_vars)
            .map(|found| {
                found.map(|m| MatchedRows {
                    rows: {
                        let mut view = self.sql_view(db, coll);
                        m.rows.into_iter().map(|(r, d)| (r, view(d))).collect()
                    },
                    via: m.via,
                })
            })
            .map_err(map_err)
    }

    fn text_rows(
        &self,
        db: &str,
        coll: &str,
        ask: &secantus_commands::storage::TextAsk,
    ) -> Result<Option<secantus_commands::storage::TextRows>, StorageError> {
        let found = self
            .inner
            .text_rows(
                db,
                coll,
                &secantus_storage::TextAsk {
                    index: ask.index,
                    prefix: ask.prefix,
                    terms: ask.terms,
                    filter: ask.filter,
                    vars: ask.vars,
                    collation: ask.collation,
                    max: ask.max,
                },
            )
            .map_err(map_err)?;
        let mut view = self.sql_view(db, coll);
        Ok(found.map(|found| secantus_commands::storage::TextRows {
            rows: found
                .rows
                .into_iter()
                .map(|r| secantus_commands::storage::TextRow {
                    rid: r.rid,
                    score: r.score,
                    blob: view(r.blob),
                })
                .collect(),
            keys: found.keys,
            docs: found.docs,
        }))
    }

    fn validate_wt_config(&self, method: &str, config: &str) -> Result<(), (i32, String)> {
        self.inner.validate_wt_config(method, config)
    }

    fn table_creation_string(&self, uri: &str) -> Option<(String, String)> {
        self.inner.table_creation_string(uri).ok()?
    }

    fn table_statistics(&self, uri: &str) -> Option<Result<Vec<(String, i64)>, StorageError>> {
        Some(self.inner.table_statistics(uri).map_err(map_err))
    }

    fn collection_count_at_most(
        &self,
        db: &str,
        coll: &str,
        cap: usize,
    ) -> Result<Option<usize>, StorageError> {
        self.inner
            .collection_count_at_most(db, coll, cap)
            .map_err(map_err)
    }

    fn collection_at_most(
        &self,
        db: &str,
        coll: &str,
        cap: usize,
    ) -> Result<Option<Vec<(RecordId, Vec<u8>)>>, StorageError> {
        self.inner
            .collection_at_most(db, coll, cap)
            .map(|rows| {
                rows.map(|rows| {
                    let mut view = self.sql_view(db, coll);
                    rows.into_iter().map(|(r, d)| (r, view(d))).collect()
                })
            })
            .map_err(map_err)
    }

    fn sort_permutation(
        &self,
        blobs: &[&[u8]],
        sort: &Document,
        collation: Option<&Collation>,
    ) -> Result<(Vec<usize>, Vec<bool>), StorageError> {
        self.inner
            .sort_permutation(blobs, sort, collation)
            .map_err(map_err)
    }

    fn planner_indexes(
        &self,
        db: &str,
        coll: &str,
    ) -> Result<Option<Vec<(Document, Vec<Vec<String>>)>>, StorageError> {
        self.inner
            .planner_indexes(db, coll)
            .map(Some)
            .map_err(map_err)
    }

    fn index_multikey_paths(
        &self,
        db: &str,
        coll: &str,
        name: &str,
    ) -> Result<Vec<Vec<String>>, StorageError> {
        self.inner
            .index_multikey_paths(db, coll, name)
            .map_err(map_err)
    }

    fn with_candidate_order(&self, order: Vec<RecordId>, f: &mut dyn FnMut()) {
        secantus_storage::with_candidate_order(order, f)
    }

    fn with_matched_rows(&self, rows: Vec<(RecordId, Vec<u8>)>, f: &mut dyn FnMut()) {
        secantus_storage::with_matched_rows(rows, f)
    }

    fn matched_as(&self, recordid: &RecordId) -> Option<Vec<u8>> {
        secantus_storage::matched_as(recordid)
    }

    fn with_candidate_source(
        &self,
        source: &mut dyn FnMut(usize, usize, Pull) -> secantus_commands::storage::Pulled,
        f: &mut dyn FnMut(),
    ) {
        let mut source = |want: usize, max_bytes: usize, pull: Pull| {
            let pulled = source(want, max_bytes, pull);
            secantus_storage::Pulled {
                rows: pulled.rows,
                yields: pulled.yields,
                exhausted: pulled.exhausted,
                stopped: pulled.stopped,
            }
        };
        secantus_storage::with_candidate_source(&mut source, f)
    }

    fn begin_operation_counts(&self) -> Option<Box<dyn std::any::Any>> {
        Some(Box::new(secantus_storage::operation_scope()))
    }

    fn begin_operation_counts_apart(&self) -> Option<Box<dyn std::any::Any>> {
        Some(Box::new(secantus_storage::operation_scope_apart()))
    }

    fn take_transaction_counts(&self) -> Option<secantus_commands::storage::OperationCounts> {
        let e = secantus_storage::take_transaction_statistics()?;
        Some(secantus_commands::storage::OperationCounts {
            bytes_read: e.bytes_read,
            bytes_written: e.bytes_written,
            read_micros: e.read_micros,
            write_micros: e.write_micros,
            cache_wait_micros: e.cache_wait_micros,
            cache_interruptible_micros: e.cache_interruptible_micros,
            cache_mandatory_micros: e.cache_mandatory_micros,
            schema_lock_wait_micros: e.schema_lock_wait_micros,
            handle_lock_wait_micros: e.handle_lock_wait_micros,
            txn_bytes_dirty: e.txn_bytes_dirty,
            txn_updates: e.txn_updates,
            ..Default::default()
        })
    }

    fn operation_counts(&self) -> Option<secantus_commands::storage::OperationCounts> {
        let c = secantus_storage::operation_counts()?;
        Some(secantus_commands::storage::OperationCounts {
            bytes_read: c.engine.bytes_read,
            bytes_written: c.engine.bytes_written,
            read_micros: c.engine.read_micros,
            write_micros: c.engine.write_micros,
            cache_wait_micros: c.engine.cache_wait_micros,
            cache_interruptible_micros: c.engine.cache_interruptible_micros,
            cache_mandatory_micros: c.engine.cache_mandatory_micros,
            schema_lock_wait_micros: c.engine.schema_lock_wait_micros,
            handle_lock_wait_micros: c.engine.handle_lock_wait_micros,
            txn_bytes_dirty: c.engine.txn_bytes_dirty,
            txn_updates: c.engine.txn_updates,
            keys_inserted: c.keys_inserted,
            keys_deleted: c.keys_deleted,
            oplog_slot_micros: c.oplog_slot_micros,
        })
    }

    fn with_reversed_delete_batches(&self, f: &mut dyn FnMut()) {
        secantus_storage::with_reversed_delete_batches(f)
    }

    fn query_implies_partial(&self, query: &Document, partial: &Document) -> bool {
        secantus_storage::query_implies_partial(query, partial)
    }

    fn explain_plan(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        sort: Option<&Document>,
        hint: Option<RawHint<'_>>,
    ) -> Result<Document, StorageError> {
        let resolved = hint.map(to_hint);
        let plan = self
            .inner
            .explain_plan_with(db, coll, filter, sort, resolved.as_ref())
            .map_err(map_err)?;
        let mut d = Document::new();
        match plan {
            ExplainPlan::CollScan => {
                d.insert("kind", "COLLSCAN");
            }
            ExplainPlan::Or { branches } => {
                d.insert("kind", "OR");
                let branches: Vec<Bson> = branches
                    .into_iter()
                    .map(|(name, key_pattern)| {
                        let multikey = self.inner.index_is_multikey(db, coll, &name);
                        Bson::Document(bson::doc! {
                            "indexName": name,
                            "keyPattern": key_pattern,
                            "multikey": multikey,
                            "direction": "forward",
                        })
                    })
                    .collect();
                d.insert("branches", branches);
            }
            ExplainPlan::IxScan {
                index_name,
                key_pattern,
                direction,
                sorted_by_index,
            } => {
                d.insert("kind", "IXSCAN");
                d.insert("sortedByIndex", sorted_by_index);
                d.insert(
                    "multikey",
                    self.inner.index_is_multikey(db, coll, &index_name),
                );
                d.insert("indexName", index_name);
                d.insert("keyPattern", Bson::Document(key_pattern));
                d.insert("direction", direction);
            }
        }
        Ok(d)
    }

    fn set_collection_options(
        &self,
        db: &str,
        coll: &str,
        opts: &Document,
    ) -> Result<(), StorageError> {
        self.inner
            .set_collection_options(db, coll, opts)
            .map_err(map_err)
    }

    fn coll_mod(&self, db: &str, coll: &str, opts: &Document) -> Result<(), StorageError> {
        let change = self.inner.catalog_change(&[(db, coll)]);
        self.inner.coll_mod(db, coll, opts).map_err(map_err)?;
        change.committed();
        Ok(())
    }

    fn drop_collection(&self, db: &str, coll: &str) -> Result<bool, StorageError> {
        let change = self.inner.catalog_change(&[(db, coll)]);
        let dropped = self.inner.drop_collection(db, coll).map_err(map_err)?;
        if dropped {
            change.committed();
        }
        self.indexes_gone(|d, c, _| (d, c) == (db, coll));
        Ok(dropped)
    }

    fn list_indexes(&self, db: &str, coll: &str) -> Result<Vec<Document>, StorageError> {
        self.inner.list_indexes(db, coll).map_err(map_err)
    }

    fn collection_exists(&self, db: &str, coll: &str) -> Result<bool, StorageError> {
        self.inner.collection_exists(db, coll).map_err(map_err)
    }

    fn collection_uuid_now(&self, db: &str, coll: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.collection_uuid_now(db, coll).map_err(map_err)
    }

    fn check_not_dropped(
        &self,
        db: &str,
        coll: &str,
        began: &Option<Vec<u8>>,
    ) -> Result<(), StorageError> {
        self.inner
            .check_not_dropped(db, coll, began)
            .map_err(map_err)
    }

    fn get_profile(&self, db: &str) -> Result<Document, StorageError> {
        self.inner.get_profile(db).map_err(map_err)
    }

    fn set_profile(
        &self,
        db: &str,
        level: i32,
        slowms: i32,
        sample_rate: f64,
    ) -> Result<(), StorageError> {
        self.inner
            .set_profile(db, level, slowms, sample_rate)
            .map_err(map_err)
    }

    fn create_index(
        &self,
        db: &str,
        coll: &str,
        name: &str,
        key: &Document,
        options: &Document,
    ) -> Result<bool, StorageError> {
        let change = self.inner.catalog_change(&[(db, coll)]);
        let created = self
            .inner
            .create_index(db, coll, name, key, options)
            .map_err(map_err)?;
        if created {
            change.committed();
            self.index_created(db, coll, name);
        }
        Ok(created)
    }

    fn search_indexes(&self, db: &str, coll: &str) -> Result<Vec<SearchIndex>, StorageError> {
        let all = self.inner.search_indexes(db, coll).map_err(map_err)?;
        let version = |v: wt_search::SearchVersion| SearchIndexVersion {
            built: v.built(),
            number: v.number,
            created: v.created,
            definition: v.definition,
        };
        Ok(all
            .into_iter()
            .map(|i| SearchIndex {
                id: i.id,
                name: i.name,
                kind: i.kind,
                versions: i.versions.into_iter().map(version).collect(),
            })
            .collect())
    }

    fn create_search_indexes(
        &self,
        db: &str,
        coll: &str,
        new: &[NewSearchIndex],
    ) -> Result<Option<String>, StorageError> {
        let new: Vec<_> = new
            .iter()
            .map(|n| wt_search::NewSearchIndex {
                id: n.id.clone(),
                name: n.name.clone(),
                kind: n.kind.clone(),
                definition: n.definition.clone(),
                graphs: search_graphs(&n.fields),
            })
            .collect();
        self.inner
            .create_search_indexes(db, coll, &new)
            .map_err(map_err)
    }

    fn update_search_index(
        &self,
        db: &str,
        coll: &str,
        id: &str,
        definition: &Document,
        fields: &[VectorField],
    ) -> Result<bool, StorageError> {
        self.inner
            .update_search_index(db, coll, id, definition, &search_graphs(fields))
            .map_err(map_err)
    }

    fn drop_search_index(&self, db: &str, coll: &str, id: &str) -> Result<bool, StorageError> {
        self.inner.drop_search_index(db, coll, id).map_err(map_err)
    }

    fn note_startup(&self, id: &str) -> Result<(), StorageError> {
        self.inner.note_startup(id).map_err(map_err)
    }

    fn build_search_indexes(
        &self,
        id: Option<&str>,
        stop: &Arc<AtomicBool>,
    ) -> Result<(), StorageError> {
        self.inner.build_search_graphs(id, stop).map_err(map_err)
    }

    fn tend_search_indexes(&self, first: bool, stop: &Arc<AtomicBool>) -> Result<(), StorageError> {
        if self.inner.search_graphs_wait() {
            self.inner
                .build_search_graphs(None, stop)
                .map_err(map_err)?;
        }
        self.inner
            .vacuum_search_graphs(first, stop)
            .map_err(map_err)
    }

    fn search_vectors(
        &self,
        db: &str,
        coll: &str,
        query: &VectorQuery,
    ) -> Result<Vec<(Vec<u8>, f64)>, StorageError> {
        let Some((element, vector)) = secantus_storage::vector_index::element_bytes(query.vector)
        else {
            return Ok(Vec::new());
        };
        let query = wt_search::VectorQuery {
            index: query.index,
            field: &search_field(query.field),
            element,
            vector: &vector,
            candidates: query.candidates,
            limit: query.limit,
            filter: query.filter,
        };
        self.inner.search_vectors(db, coll, &query).map_err(map_err)
    }

    fn drop_index(&self, db: &str, coll: &str, name: &str) -> Result<bool, StorageError> {
        let change = self.inner.catalog_change(&[(db, coll)]);
        let dropped = self.inner.drop_index(db, coll, name).map_err(map_err)?;
        if dropped {
            change.committed();
        }
        self.indexes_gone(|d, c, n| (d, c, n) == (db, coll, name));
        Ok(dropped)
    }

    fn drop_all_indexes(&self, db: &str, coll: &str) -> Result<usize, StorageError> {
        let change = self.inner.catalog_change(&[(db, coll)]);
        let dropped = self.inner.drop_all_indexes(db, coll).map_err(map_err)?;
        if dropped > 0 {
            change.committed();
        }
        self.indexes_gone(|d, c, n| (d, c) == (db, coll) && n != "_id_");
        Ok(dropped)
    }

    fn supports_index_builds(&self) -> bool {
        true
    }

    fn begin_index_build(
        &self,
        db: &str,
        coll: &str,
        uuid: [u8; 16],
        specs: &[(String, Document, Document)],
        member: &str,
    ) -> Result<(), StorageError> {
        let specs: Vec<secantus_storage::IndexBuildSpec> = specs
            .iter()
            .map(|(name, key, options)| secantus_storage::IndexBuildSpec {
                name: name.clone(),
                key: key.clone(),
                options: options.clone(),
            })
            .collect();
        // The unfinished index enters the catalog now: mongod 8.2.11 fails
        // an older transaction's write there from this point, not only once
        // the build commits.
        let change = self.inner.catalog_change(&[(db, coll)]);
        self.inner
            .begin_index_build(db, coll, uuid, &specs, member)
            .map_err(map_err)?;
        change.committed();
        // mongod counts an index's use from when its build began, and the
        // commit does not restart it (measured 8.2.11, RM-321).
        for s in &specs {
            self.index_created(db, coll, &s.name);
        }
        Ok(())
    }

    fn run_index_build(&self, uuid: &[u8; 16], memory_limit: usize) -> Result<(), StorageError> {
        self.inner
            .run_index_build(uuid, memory_limit)
            .map_err(map_err)
    }

    fn index_build_ready(&self, uuid: &[u8; 16], member: &str) -> Result<(), StorageError> {
        self.inner.index_build_ready(uuid, member).map_err(map_err)
    }

    fn commit_index_build(&self, uuid: &[u8; 16]) -> Result<(), StorageError> {
        let info = self
            .inner
            .index_builds(None, None)
            .into_iter()
            .find(|b| &b.uuid == uuid);
        let change = info.as_ref().map(|b| {
            self.inner
                .catalog_change(&[(b.db.as_str(), b.coll.as_str())])
        });
        self.inner.commit_index_build(uuid).map_err(map_err)?;
        if let Some(change) = change {
            change.committed();
        }
        // Counted since the build began; a build restarted at open has no
        // count yet, and starts one now.
        if let Some(b) = info {
            let mut uses = self.index_use_map();
            for spec in &b.indexes {
                if let Ok(name) = spec.get_str("name") {
                    uses.entry((b.db.clone(), b.coll.clone(), name.to_string()))
                        .or_insert(IndexUse {
                            ops: 0,
                            since: Some(bson::DateTime::now()),
                            features: None,
                        });
                }
            }
        }
        Ok(())
    }

    fn abort_index_build(
        &self,
        uuid: &[u8; 16],
        cause: &secantus_commands::storage::IndexBuildAbort,
    ) -> Result<(), StorageError> {
        // The unfinished index leaves the catalog.
        let change = self
            .inner
            .index_builds(None, None)
            .into_iter()
            .find(|b| &b.uuid == uuid)
            .map(|b| {
                self.inner
                    .catalog_change(&[(b.db.as_str(), b.coll.as_str())])
            });
        self.inner
            .abort_index_build(uuid, &wt_abort(cause))
            .map_err(map_err)?;
        if let Some(change) = change {
            change.committed();
        }
        Ok(())
    }

    fn request_index_build_abort(
        &self,
        db: &str,
        coll: Option<&str>,
        uuid: Option<&[u8; 16]>,
        cause: &secantus_commands::storage::IndexBuildAbort,
    ) -> Vec<[u8; 16]> {
        self.inner
            .request_index_build_abort(db, coll, uuid, &wt_abort(cause))
    }

    fn wait_index_builds_gone(&self, uuids: &[[u8; 16]]) {
        self.inner.wait_index_builds_gone(uuids)
    }

    fn index_build_abort_cause(
        &self,
        uuid: &[u8; 16],
    ) -> Option<secantus_commands::storage::IndexBuildAbort> {
        self.inner.index_build_abort_cause(uuid).map(|a| {
            secantus_commands::storage::IndexBuildAbort {
                code: a.code,
                code_name: a.code_name,
                errmsg: a.errmsg,
                extra: a.extra,
            }
        })
    }

    fn index_builds(
        &self,
        db: Option<&str>,
        coll: Option<&str>,
    ) -> Vec<secantus_commands::storage::IndexBuildInfo> {
        self.inner
            .index_builds(db, coll)
            .into_iter()
            .map(|b| secantus_commands::storage::IndexBuildInfo {
                uuid: b.uuid,
                db: b.db,
                coll: b.coll,
                indexes: b.indexes,
                phase: b.phase,
                phase_str: b.phase_str.to_string(),
                aborting: b.aborting,
            })
            .collect()
    }

    fn set_index_options(
        &self,
        db: &str,
        coll: &str,
        name: &str,
        opts: &Document,
    ) -> Result<bool, StorageError> {
        let change = self.inner.catalog_change(&[(db, coll)]);
        let changed = self
            .inner
            .set_index_options(db, coll, name, opts)
            .map_err(map_err)?;
        if changed {
            change.committed();
            // Its count starts again, as on mongod.
            self.index_created(db, coll, name);
        }
        Ok(changed)
    }

    fn rebuild_secondary_indexes(&self, db: &str, coll: &str) -> Result<(), StorageError> {
        let change = self.inner.catalog_change(&[(db, coll)]);
        self.inner
            .rebuild_secondary_indexes(db, coll)
            .map_err(map_err)?;
        change.committed();
        Ok(())
    }

    fn find_index_duplicates(
        &self,
        db: &str,
        coll: &str,
        name: &str,
    ) -> Result<Vec<Vec<Bson>>, StorageError> {
        self.inner
            .find_index_duplicates(db, coll, name)
            .map_err(map_err)
    }

    fn drop_database(&self, db: &str) -> Result<(), StorageError> {
        let change = self.inner.catalog_change(&[(db, "")]);
        self.inner.drop_database(db).map_err(map_err)?;
        change.committed();
        self.indexes_gone(|d, _, _| d == db);
        Ok(())
    }

    fn user_writes_blocked(&self) -> Option<String> {
        self.inner.user_writes_blocked()
    }

    fn set_user_write_block(&self, reason: Option<&str>) -> Result<(), StorageError> {
        match reason {
            Some(r) => self.inner.block_user_writes(r),
            None => self.inner.unblock_user_writes(),
        }
        .map_err(map_err)
    }

    fn user_write_block_for(&self, db: &str) -> Option<String> {
        self.inner.user_write_block_for(db)
    }

    fn bypass_user_write_block(&self) -> Option<Box<dyn std::any::Any>> {
        Some(Box::new(secantus_storage::bypass_user_write_block()))
    }

    fn create_archive(&self, output_path: &str) -> Result<(String, u64), StorageError> {
        self.outside_the_store("backupArchive", "outputPath", output_path)?;
        self.inner
            .create_archive(output_path)
            .map(|info| (info.path, info.size_bytes))
            .map_err(map_err)
    }

    fn archive_base_snapshot(&self, archive_dir: &str) -> Result<(String, u64), StorageError> {
        self.outside_the_store("archiveBaseSnapshot", "archiveDir", archive_dir)?;
        self.inner
            .archive_base_snapshot(archive_dir)
            .map(|info| (info.path, info.size_bytes))
            .map_err(map_err)
    }

    fn prune_oplog(&self) -> Result<usize, StorageError> {
        self.inner.prune_oplog(None).map_err(map_err)
    }

    fn append_command_entry(
        &self,
        ns: &str,
        o: bson::Document,
    ) -> Result<bson::Timestamp, StorageError> {
        let seq = self.inner.append_command_entry(ns, o).map_err(map_err)?;
        // An oplog entry's position is its timestamp (store format 10).
        Ok(bson::Timestamp {
            time: (seq as u64 >> 32) as u32,
            increment: seq as u32,
        })
    }

    fn current_term(&self) -> i64 {
        self.inner.current_term()
    }

    fn step_up(&self) -> Result<i64, StorageError> {
        self.inner.step_up().map_err(map_err)
    }

    fn append_oplog_note(&self, data: bson::Document) -> Result<(), StorageError> {
        self.inner
            .append_oplog_note(data)
            .map(|_| ())
            .map_err(map_err)
    }

    fn set_oplog_max_bytes(&self, bytes: i64) -> Result<(), StorageError> {
        self.inner.set_oplog_max_bytes(bytes).map_err(map_err)
    }

    fn oplog_max_bytes(&self) -> Option<i64> {
        Some(self.inner.oplog_max_bytes())
    }

    fn set_pre_image_expire_after_seconds(&self, secs: Option<i64>) {
        self.inner.set_pre_image_expire_after_seconds(secs);
    }

    fn set_op_observer(
        &self,
        db: &str,
        coll: &str,
        report: secantus_commands::storage::OpObserverFn,
    ) -> bool {
        use secantus_commands::storage::ObservedOp as Reported;
        use secantus_storage::ObservedOp;
        self.inner.set_op_observer(
            db,
            coll,
            Box::new(move |op| {
                report(match op {
                    ObservedOp::Put(doc) => Reported::Put(doc),
                    ObservedOp::Delete(doc) => Reported::Delete(doc),
                    ObservedOp::Drop => Reported::Drop,
                })
            }),
        )
    }

    fn set_op_check(&self, check: secantus_commands::storage::OpCheckFn) -> bool {
        self.inner.set_op_check(check)
    }

    fn set_oplog_min_retention_seconds(&self, secs: i64) -> Result<(), StorageError> {
        self.inner.set_oplog_min_retention_seconds(secs);
        Ok(())
    }

    fn ttl_monitor(&self) -> Option<(i64, bool, u64, u64)> {
        let m = self.inner.ttl_monitor();
        Some((m.sleep_secs, m.enabled, m.passes, m.deleted))
    }

    fn index_bulk_builder(&self) -> Option<Document> {
        let s = self.inner.bulk_builder();
        Some(bson::doc! {
            "count": s.count,
            // A build cut short by a restart starts again from its scan.
            "resumed": 0_i64,
            "filesOpenedForExternalSort": s.files_opened,
            "filesClosedForExternalSort": s.files_closed,
            "spilledRanges": s.spilled_ranges,
            "bytesSpilledUncompressed": s.bytes_spilled,
            "bytesSpilled": s.bytes_spilled,
            "numSorted": s.num_sorted,
            "bytesSorted": s.bytes_sorted,
            "memUsage": s.mem_usage,
        })
    }

    fn batched_deletes(&self) -> Option<[i64; 5]> {
        let s = self.inner.batched_deletes();
        Some([
            s.batches,
            s.docs,
            s.staged_size_bytes,
            s.time_in_batch_millis,
            s.refetches_due_to_yield,
        ])
    }

    fn batched_delete_targets(&self) -> secantus_commands::storage::BatchedDeleteTargets {
        let t = self.inner.batched_delete_targets();
        secantus_commands::storage::BatchedDeleteTargets {
            batch_time_ms: t.batch_time_ms,
            batch_docs: t.batch_docs,
            staged_doc_bytes: t.staged_doc_bytes,
            user_multi_deletes: t.user_multi_deletes,
        }
    }

    fn batches_deletes(&self, db: &str, coll: &str) -> Result<bool, StorageError> {
        self.inner.batches_deletes(db, coll).map_err(map_err)
    }

    fn records_pre_images(&self, db: &str, coll: &str) -> Result<bool, StorageError> {
        self.inner
            .pre_post_images_enabled(db, coll)
            .map_err(map_err)
    }

    fn set_batched_delete_targets(&self, t: secantus_commands::storage::BatchedDeleteTargets) {
        self.inner
            .set_batched_delete_targets(secantus_storage::BatchedDeleteTargets {
                batch_time_ms: t.batch_time_ms,
                batch_docs: t.batch_docs,
                staged_doc_bytes: t.staged_doc_bytes,
                user_multi_deletes: t.user_multi_deletes,
            });
    }

    fn set_transaction_too_large_for_cache_threshold(&self, threshold: f64) {
        secantus_storage::set_transaction_too_large_for_cache_threshold(threshold);
    }

    fn insert_reached(&self) -> Option<usize> {
        Some(secantus_storage::insert_reached())
    }

    fn spill_engine_status(
        &self,
    ) -> Option<Result<(i64, String, Vec<(String, i64)>), StorageError>> {
        Some(self.spill.status().map_err(map_err))
    }

    fn engine_statistics(&self) -> Option<Result<(String, Vec<(String, i64)>), StorageError>> {
        Some(self.inner.wt_statistics().map_err(map_err))
    }

    fn compact(
        &self,
        target: secantus_commands::storage::CompactTarget<'_>,
        dry_run: bool,
        free_space_target_mb: Option<i64>,
    ) -> Option<Result<secantus_commands::storage::CompactReply, StorageError>> {
        use secantus_commands::storage::{CompactReply, CompactTarget as Cmd};
        use secantus_storage::compact::{CompactOutcome, CompactTarget};
        let target = match target {
            Cmd::Collection(db, coll) => CompactTarget::Collection(db, coll),
            Cmd::Oplog => CompactTarget::Oplog,
            Cmd::Catalog => CompactTarget::Catalog,
        };
        Some(
            self.inner
                .compact(target, dry_run, free_space_target_mb)
                .map(|outcome| match outcome {
                    CompactOutcome::Freed(n) => CompactReply::Freed(n),
                    CompactOutcome::AlreadyRunning => CompactReply::AlreadyRunning,
                    CompactOutcome::Busy(table) => CompactReply::Busy(table),
                })
                .map_err(map_err),
        )
    }

    fn auto_compact(
        &self,
        enable: bool,
        run_once: bool,
        free_space_target_mb: Option<i64>,
    ) -> Option<Result<secantus_commands::storage::AutoCompactReply, StorageError>> {
        use secantus_commands::storage::AutoCompactReply;
        use secantus_storage::compact::AutoCompactOutcome;
        Some(
            self.inner
                .auto_compact(enable, run_once, free_space_target_mb)
                .map(|outcome| match outcome {
                    AutoCompactOutcome::Done => AutoCompactReply::Done,
                    AutoCompactOutcome::AlreadyRunning => AutoCompactReply::AlreadyRunning,
                    AutoCompactOutcome::InMemory => AutoCompactReply::InMemory,
                    AutoCompactOutcome::Busy(text) => AutoCompactReply::Busy(text),
                })
                .map_err(map_err),
        )
    }

    fn set_ttl_monitor(&self, sleep_secs: Option<i64>, enabled: Option<bool>) {
        self.inner.set_ttl_monitor(sleep_secs, enabled);
    }

    fn prune_ttl_all(&self) -> Result<usize, StorageError> {
        self.inner
            .prune_ttl_all_collections(bson::DateTime::now())
            .map_err(map_err)
    }

    fn restore_archive(
        &self,
        archive_path: &str,
        target_dir: &str,
        allow_existing: bool,
    ) -> Result<(String, String, u64), StorageError> {
        // Never into the directory this server is running on: with
        // `allowExisting` the archive's files replaced the open store's,
        // the server died at its next checkpoint and the store would not
        // open again (measured 2026-12-21, `WT_ERROR -31802`).
        self.outside_the_store("restoreArchive", "targetDir", target_dir)?;
        // Free function on the storage crate — no live handle needed; it rebuilds
        // a fresh on-disk directory the operator points a new server at.
        secantus_storage::extract_backup_archive_ex(archive_path, target_dir, allow_existing)
            .map_err(map_err)
    }

    fn rename_collection(
        &self,
        src_db: &str,
        src_coll: &str,
        dst_db: &str,
        dst_coll: &str,
        drop_target: bool,
    ) -> Result<(bool, Option<String>), StorageError> {
        // The target's catalog entry changes only when the rename replaces
        // a collection there; a new name is a collection made, which an
        // older transaction meets as its create's conflict (mongod 8.2.11).
        let replaces = self
            .inner
            .collection_exists(dst_db, dst_coll)
            .map_err(map_err)?;
        let mut colls = vec![(src_db, src_coll)];
        if replaces {
            colls.push((dst_db, dst_coll));
        }
        let change = self.inner.catalog_change(&colls);
        let renamed = self
            .inner
            .rename_collection(src_db, src_coll, dst_db, dst_coll, drop_target)
            .map_err(map_err)?;
        if renamed.0 {
            change.committed();
        }
        // The collection keeps its indexes, and they their counts.
        let mut uses = self.index_use_map();
        uses.retain(|(d, c, _), _| (d.as_str(), c.as_str()) != (dst_db, dst_coll));
        let moved: Vec<_> = uses
            .keys()
            .filter(|(d, c, _)| (d.as_str(), c.as_str()) == (src_db, src_coll))
            .cloned()
            .collect();
        for key in moved {
            if let Some(entry) = uses.remove(&key) {
                uses.insert((dst_db.to_string(), dst_coll.to_string(), key.2), entry);
            }
        }
        Ok(renamed)
    }

    fn collection_is_capped(&self, db: &str, coll: &str) -> Result<bool, StorageError> {
        self.inner.collection_is_capped(db, coll).map_err(map_err)
    }

    fn collection_uuid(&self, db: &str, coll: &str) -> Result<Vec<u8>, StorageError> {
        self.inner.collection_uuid(db, coll).map_err(map_err)
    }

    fn scan_docs_after_id_key(
        &self,
        db: &str,
        coll: &str,
        after: Option<&[u8]>,
    ) -> Result<IdKeyRows, StorageError> {
        self.inner
            .scan_docs_after_id_key(db, coll, after)
            .map(|rows| {
                let mut view = self.sql_view(db, coll);
                rows.into_iter().map(|(k, d)| (k, view(d))).collect()
            })
            .map_err(map_err)
    }

    fn collection_min_id_key(&self, db: &str, coll: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.collection_min_id_key(db, coll).map_err(map_err)
    }

    fn scan_docs_after_recordid(
        &self,
        db: &str,
        coll: &str,
        after: Option<i64>,
    ) -> Result<Vec<(i64, Vec<u8>)>, StorageError> {
        self.inner
            .scan_docs_after_recordid(db, coll, after)
            .map(|rows| {
                let mut view = self.sql_view(db, coll);
                rows.into_iter().map(|(r, d)| (r, view(d))).collect()
            })
            .map_err(map_err)
    }

    fn can_stream(&self, db: &str, coll: &str) -> Result<bool, StorageError> {
        self.inner.can_stream(db, coll).map_err(map_err)
    }

    fn cluster_key(
        &self,
        db: &str,
        coll: &str,
        id: &Bson,
    ) -> Result<Option<RecordId>, StorageError> {
        self.inner.cluster_key(db, coll, id).map_err(map_err)
    }

    fn records_after(
        &self,
        db: &str,
        coll: &str,
        after: Option<RecordId>,
        max: usize,
        backward: bool,
    ) -> Result<Option<secantus_commands::storage::Records>, StorageError> {
        let rows = self
            .inner
            .records_after(db, coll, after, max, backward)
            .map_err(map_err)?;
        let mut view = self.sql_view(db, coll);
        Ok(Some(rows.into_iter().map(|(r, d)| (r, view(d))).collect()))
    }

    fn records_by_id(
        &self,
        db: &str,
        coll: &str,
        recordids: &[RecordId],
    ) -> Result<Option<Vec<Option<Vec<u8>>>>, StorageError> {
        let rows = self
            .inner
            .records_by_id(db, coll, recordids)
            .map_err(map_err)?;
        let mut view = self.sql_view(db, coll);
        Ok(Some(rows.into_iter().map(|d| d.map(&mut view)).collect()))
    }

    #[allow(clippy::too_many_arguments)]
    fn index_entries_from(
        &self,
        db: &str,
        coll: &str,
        name: &str,
        from: secantus_commands::storage::IndexFrom<'_>,
        after: Option<RecordId>,
        max: usize,
        backward: bool,
    ) -> Result<Option<secantus_commands::storage::IndexEntries>, StorageError> {
        use secantus_commands::storage::IndexFrom;
        let pos = match from {
            IndexFrom::Edge => secantus_storage::IndexPos::Edge,
            IndexFrom::Values(v) => secantus_storage::IndexPos::Values(v),
            IndexFrom::Resume(k) => secantus_storage::IndexPos::Resume(k),
        };
        self.inner
            .index_entries_from(db, coll, name, pos, after, max, backward)
            .map(|rows| {
                Some(
                    rows.into_iter()
                        .map(|r| secantus_commands::storage::IndexEntry {
                            raw: r.raw,
                            rid: r.rid,
                            resume: r.resume,
                        })
                        .collect(),
                )
            })
            .map_err(map_err)
    }

    fn index_keys_page(
        &self,
        db: &str,
        coll: &str,
        name: &str,
        from: &[u8],
        past: bool,
        max: usize,
    ) -> Result<Option<secantus_commands::storage::IndexKeysPage>, StorageError> {
        use secantus_commands::storage::{IndexKeyRow, IndexKeysPage};
        let page = self
            .inner
            .index_keys_page(db, coll, name, from, past, max)
            .map_err(map_err)?;
        Ok(page.map(|p| IndexKeysPage {
            table: p.table,
            keys: p
                .keys
                .into_iter()
                .map(|k| IndexKeyRow {
                    key: k.key,
                    values: k.values,
                    rid: k.rid,
                    entry: k.entry,
                })
                .collect(),
        }))
    }

    fn record_gives_index_key(
        &self,
        db: &str,
        coll: &str,
        name: &str,
        rid: &RecordId,
        blob: &[u8],
        entry: &[u8],
    ) -> Result<Option<bool>, StorageError> {
        self.inner
            .record_gives_index_key(db, coll, name, rid, blob, entry)
            .map_err(map_err)
    }

    fn collection_min_recordid(&self, db: &str, coll: &str) -> Result<Option<i64>, StorageError> {
        self.inner
            .collection_min_recordid(db, coll)
            .map_err(map_err)
    }

    fn collection_max_recordid(&self, db: &str, coll: &str) -> Result<Option<i64>, StorageError> {
        self.inner
            .collection_max_recordid(db, coll)
            .map_err(map_err)
    }

    fn record_ids_of(
        &self,
        db: &str,
        coll: &str,
        docs: &[&[u8]],
    ) -> Result<Option<Vec<Option<RecordId>>>, StorageError> {
        self.inner
            .record_ids_of(db, coll, docs)
            .map(Some)
            .map_err(map_err)
    }

    fn collection_data_size(&self, db: &str, coll: &str) -> Result<i64, StorageError> {
        self.inner.collection_data_size(db, coll).map_err(map_err)
    }

    fn index_sizes(&self, db: &str, coll: &str) -> Result<Document, StorageError> {
        self.inner.index_sizes(db, coll).map_err(map_err)
    }

    fn collection_sizes(
        &self,
        db: &str,
        coll: &str,
    ) -> Result<secantus_commands::CollectionSizes, StorageError> {
        let kept = self.inner.collection_sizes(db, coll).map_err(map_err)?;
        // The shape `index_sizes` answers: `_id_` first when it holds
        // anything, then the other indexes by name.
        let mut index_sizes = Document::new();
        if kept.id_index_size > 0 {
            index_sizes.insert("_id_", kept.id_index_size);
        }
        for (name, bytes) in kept.index_sizes {
            let prev = index_sizes.get_i64(&name).unwrap_or(0);
            index_sizes.insert(name, prev + bytes);
        }
        Ok(secantus_commands::CollectionSizes {
            records: kept.records,
            data_size: kept.data_size,
            index_sizes,
        })
    }

    fn collection_ident(&self, db: &str, coll: &str) -> Option<String> {
        if (db, coll) == ("local", "oplog.rs") {
            return self.inner.oplog_table_name().ok()?;
        }
        Some(match self.stored_as(db, coll)? {
            Stored::Catalog => secantus_storage::CATALOG_TABLE.to_string(),
            Stored::Collection(name) => self.inner.collection_table_name(db, &name).ok()??,
        })
    }

    fn index_ident(&self, db: &str, coll: &str, name: &str) -> Option<String> {
        if (db, coll) == ("local", "oplog.rs") {
            // The oplog has no `_id_` index of its own (`autoIndexId: false`).
            return None;
        }
        Some(match self.stored_as(db, coll)? {
            Stored::Catalog => secantus_storage::CATALOG_TABLE.to_string(),
            Stored::Collection(coll) => self.inner.index_table_name(db, &coll, name).ok()??,
        })
    }

    fn catalog_entries(&self) -> Result<Vec<Document>, StorageError> {
        self.inner.catalog_entries().map_err(map_err)
    }

    fn record_index_use(&self, db: &str, coll: &str, names: &[String]) {
        if names.is_empty() {
            return;
        }
        let mut unknown = Vec::new();
        {
            let mut uses = self.index_use_map();
            for name in names {
                let entry = uses
                    .entry((db.to_string(), coll.to_string(), name.clone()))
                    .or_insert(IndexUse {
                        ops: 0,
                        since: None,
                        features: None,
                    });
                entry.ops += 1;
                match entry.features {
                    Some(features) => self.features_used(features),
                    None => unknown.push(name),
                }
            }
        }
        if unknown.is_empty() {
            return;
        }
        // An index dropped since the plan read it is of no kind.
        for name in unknown {
            let found = secantus_commands::catalog_stats::features_of(self, db, coll, name);
            let Some(features) = found else {
                continue;
            };
            self.features_used(features);
            let key = (db.to_string(), coll.to_string(), name.clone());
            if let Some(entry) = self.index_use_map().get_mut(&key) {
                entry.features = Some(features);
            }
        }
    }

    fn catalog_generation(&self) -> Option<u64> {
        secantus_storage::planner_generation()
    }

    fn index_feature_uses(&self) -> [i64; INDEX_FEATURES] {
        std::array::from_fn(|at| self.feature_use[at].load(Ordering::Relaxed))
    }

    fn index_use(&self, db: &str, coll: &str, name: &str) -> Option<(i64, Option<bson::DateTime>)> {
        self.index_use_map()
            .get(&(db.to_string(), coll.to_string(), name.to_string()))
            .map(|u| (u.ops, u.since))
    }

    fn check_collection(&self, db: &str, coll: &str) -> Result<Option<Document>, StorageError> {
        self.inner
            .check_collection(db, coll)
            .map(Some)
            .map_err(map_err)
    }

    fn check_collection_at_checkpoint(
        &self,
        db: &str,
        coll: &str,
    ) -> Result<Option<Option<Document>>, StorageError> {
        if self.inner.in_memory() {
            return Ok(None);
        }
        self.inner
            .check_collection_at_checkpoint(db, coll)
            .map(Some)
            .map_err(map_err)
    }

    fn flush_journal(&self) -> Result<(), StorageError> {
        self.inner.flush_journal().map_err(map_err)
    }

    fn flush_journal_for(&self, last_op_seq: i64) -> Result<(), StorageError> {
        self.inner.flush_journal_for(last_op_seq).map_err(map_err)
    }

    fn syncs_every_commit(&self) -> bool {
        self.inner.syncs_every_commit()
    }

    fn latest_oplog_point(&self) -> u64 {
        self.inner.latest_oplog_point()
    }

    fn latest_oplog_entry(&self) -> u64 {
        self.inner.latest_oplog_entry()
    }

    fn oplog_majority_reached(&self, point: u64) -> bool {
        self.inner.oplog_majority_reached(point)
    }

    fn pause_journal_flusher(&self, paused: bool) {
        self.inner.pause_journal_flusher(paused)
    }

    fn checkpoint_now(&self) -> Result<bool, StorageError> {
        if self.inner.in_memory() {
            return Ok(false);
        }
        self.inner.checkpoint_now().map(|()| true).map_err(map_err)
    }

    fn add_user(
        &self,
        db: &str,
        username: &str,
        record: &[u8],
        replace: bool,
    ) -> Result<bool, StorageError> {
        self.inner
            .add_user(db, username, record, replace)
            .map_err(map_err)
    }

    fn get_user(&self, db: &str, username: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.get_user(db, username).map_err(map_err)
    }

    fn drop_user(&self, db: &str, username: &str) -> Result<bool, StorageError> {
        self.inner.drop_user(db, username).map_err(map_err)
    }

    fn list_users(
        &self,
        db: Option<&str>,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, StorageError> {
        self.inner.list_users(db, skip, limit).map_err(map_err)
    }

    fn add_role(
        &self,
        db: &str,
        name: &str,
        record: &[u8],
        replace: bool,
    ) -> Result<bool, StorageError> {
        self.inner
            .add_role(db, name, record, replace)
            .map_err(map_err)
    }

    fn get_role(&self, db: &str, name: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.get_role(db, name).map_err(map_err)
    }

    fn drop_role(&self, db: &str, name: &str) -> Result<bool, StorageError> {
        self.inner.drop_role(db, name).map_err(map_err)
    }

    fn list_roles(
        &self,
        db: Option<&str>,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, StorageError> {
        self.inner.list_roles(db, skip, limit).map_err(map_err)
    }
}

/// Encode a projected change event into the batch.
fn push_event(events: &mut Vec<Vec<u8>>, ev: &Document) -> Result<(), StorageError> {
    let mut buf = Vec::new();
    secantus_commands::bsondoc::write(ev, &mut buf)
        .map_err(|e| StorageError::Internal(format!("event encode: {e}")))?;
    events.push(buf);
    Ok(())
}

/// Translate the WT-free command-layer scope into the storage projector's
/// `Scope`. Identity-shaped; the split exists only to keep `secantus-commands`
/// free of the WiredTiger-linked `secantus-storage` crate.
fn to_wt_scope(scope: &ChangeStreamScope) -> WtScope {
    match scope {
        ChangeStreamScope::Cluster => WtScope::Cluster,
        ChangeStreamScope::Db(db) => WtScope::Db(db.clone()),
        ChangeStreamScope::Coll { db, coll } => WtScope::Coll {
            db: db.clone(),
            coll: coll.clone(),
        },
    }
}

/// Convert a raw `hint` value into the storage `Hint`. A string is an index
/// name (or `"_id_"`) -- NOT `"$natural"`, which mongod takes only as
/// `{$natural: ±1}`; a document is a key spec. Anything else
/// falls through to an empty name, which `resolve_hint` rejects as `BadHint`
/// (→ `BadValue` at the command layer), matching mongod.
fn to_hint(b: RawHint<'_>) -> Hint {
    match b {
        Bson::String(s) => Hint::Name(s.clone()),
        Bson::Document(d) => Hint::KeySpec(d.clone()),
        _ => Hint::Name(String::new()),
    }
}

/// Translate a storage error into the command layer's pre-classified error.
/// The command layer's abort cause, as the storage records it.
fn wt_abort(
    cause: &secantus_commands::storage::IndexBuildAbort,
) -> secantus_storage::IndexBuildAbort {
    secantus_storage::IndexBuildAbort {
        code: cause.code,
        code_name: cause.code_name.clone(),
        errmsg: cause.errmsg.clone(),
        extra: cause.extra.clone(),
    }
}

fn search_field(f: &VectorField) -> wt_search::VectorField {
    wt_search::VectorField {
        path: f.path.clone(),
        similarity: match f.similarity {
            VectorSimilarity::Cosine => wt_search::Similarity::Cosine,
            VectorSimilarity::DotProduct => wt_search::Similarity::DotProduct,
            VectorSimilarity::Euclidean => wt_search::Similarity::Euclidean,
        },
        dimensions: f.dimensions,
        graph: f.graph,
    }
}

fn search_graphs(fields: &[VectorField]) -> Vec<secantus_storage::vector_index::VectorIndex> {
    fields
        .iter()
        .flat_map(|f| search_field(f).graphs())
        .collect()
}

fn map_err(e: WtError) -> StorageError {
    match e {
        // mongod's message, with the key rendered as the shell does (the Rust
        // `Debug` form, `Document({"a": Int32(1)})`, reached clients from the
        // update / upsert / findAndModify / index-build paths -- measured
        // against 8.2.11, 2026-10-01). Every path that reaches here is applying
        // a write to a stored document, hence `exec`.
        WtError::DuplicateKey(conflict) => StorageError::DuplicateKey(Box::new(DuplicateKey {
            errmsg: conflict.errmsg(),
            exec: true,
            extra: conflict.extra(),
            key_value: Some(conflict.reply_key_value()),
            key_pattern: Some(conflict.key_pattern),
        })),
        WtError::DuplicateId => StorageError::WriteError {
            code: 11000,
            errmsg: "E11000 duplicate key error".to_string(),
            exec: false,
        },
        // A spent `maxTimeMS` budget → mongod's MaxTimeMSExpired (50). Carried
        // as a WriteError so it travels the existing per-operation path;
        // `code_name_for(50)` renders the name, which without its table entry
        // would be the generic `Location50`.
        // Values mirror `secantus_core::deadline::MaxTimeMsExpired`, which this
        // crate does not depend on; `max_time_expired_matches_core` in
        // secantus-commands pins them together.
        WtError::MaxTimeExpired => StorageError::WriteError {
            code: 50,
            errmsg: "operation exceeded time limit".to_string(),
            exec: false,
        },
        // A lost WT_ROLLBACK race → mongod's WriteConflict (112). Routed
        // command-level by the write handlers so the txn envelope labels it.
        WtError::WriteConflict => StorageError::WriteConflict,
        // An oversized multi-document transaction → mongod's
        // TransactionTooLargeForCache, which is code 388. This said 313 --
        // `ResumableRangeDeleterDisabled` on mongod 8.2.11 (measured
        // 2026-09-30) -- so a driver checking the code read the wrong error.
        // Deliberately NOT in the transient-label set: retrying the same
        // transaction hits the same wall (mongod labels 388 with nothing).
        WtError::TransactionTooLargeForCache => StorageError::WriteError {
            code: 388,
            errmsg: "transaction is too large and will not fit in the storage engine cache"
                .to_string(),
            exec: false,
        },
        // An over-limit document → mongod's BSONObjectTooLarge (10334).
        WtError::DocumentTooLarge(size) => StorageError::WriteError {
            code: 10334,
            errmsg: format!(
                "object to insert too large. size in bytes: {size}, max size: 16777216"
            ),
            exec: false,
        },
        // Post-apply validator failure → mongod's DocumentValidationFailure
        // (121), carrying the failing document for the `errInfo`.
        WtError::DocumentValidationFailure(doc) => StorageError::ValidationFailure(doc),
        // An update that would change `_id` → mongod's ImmutableField (66).
        WtError::ImmutableField => StorageError::WriteError {
            code: 66,
            errmsg: "Performing an update on the path '_id' would modify the immutable field '_id'"
                .to_string(),
            exec: true,
        },
        // Bad hint / unsupported query construct → BadValue (2), the same code
        // the Python server surfaces for these at the command layer.
        WtError::BadHint(m) => StorageError::WriteError {
            code: 2,
            errmsg: m,
            exec: false,
        },
        // A named refusal (non-numeric $inc/$mul) → mongod's TypeMismatch (14),
        // not the generic BadValue the plain defer would produce.
        WtError::UpdateTypeMismatch(m, exec) => StorageError::WriteError {
            code: 14,
            errmsg: m,
            exec,
        },
        // Overlapping operator paths → mongod's ConflictingUpdateOperators (40).
        WtError::UpdatePathConflict(m) => StorageError::WriteError {
            code: 40,
            errmsg: m,
            exec: false,
        },
        // Creating a field under a non-document → mongod's PathNotViable (28).
        WtError::UpdatePathNotViable(m) => StorageError::WriteError {
            code: 28,
            errmsg: m,
            exec: true,
        },
        WtError::QueryUnsupported => StorageError::WriteError {
            code: 2,
            errmsg: "query uses a construct the Rust server does not support".to_string(),
            exec: false,
        },
        // The engine named mongod's error; pass it through rather than
        // reporting an unsupported construct.
        WtError::QueryError { code, errmsg, exec } => {
            StorageError::WriteError { code, errmsg, exec }
        }
        WtError::UnsupportedId => StorageError::WriteError {
            code: 2,
            errmsg: "_id is of a type the Rust server does not support".to_string(),
            exec: false,
        },
        WtError::UnsupportedValue => StorageError::WriteError {
            code: 2,
            errmsg: "an indexed value is of a type the Rust server does not support".to_string(),
            exec: false,
        },
        // Index-create / change-stream faults don't arise on the CRUD path, but
        // map them to a command-level internal error if they ever surface here.
        // Index re-create conflicts → mongod's IndexOptionsConflict (85) /
        // IndexKeySpecsConflict (86); an unsupported index type (text/hashed) →
        // CannotCreateIndex (67). These reach the command layer via createIndexes.
        WtError::IndexOptionsConflict(m) => StorageError::WriteError {
            code: 85,
            errmsg: m,
            exec: false,
        },
        WtError::IndexKeySpecsConflict(m) => StorageError::WriteError {
            code: 86,
            errmsg: m,
            exec: false,
        },
        WtError::CreateIndexUnsupported(m) => StorageError::WriteError {
            code: 67,
            errmsg: m,
            exec: false,
        },
        // Change-stream faults don't arise on the CRUD path; map to internal.
        // Two-phase commit is a PostgreSQL-server concept; the MongoDB-facing
        // adapter never prepares a transaction, so these can only arrive as an
        // internal inconsistency. Carry the message rather than losing it.
        WtError::PreparedTransactionExists(gid) => StorageError::Internal(format!(
            "transaction identifier \"{gid}\" is already in use"
        )),
        WtError::PreparedTransactionNotFound(gid) => StorageError::Internal(format!(
            "prepared transaction with identifier \"{gid}\" does not exist"
        )),
        WtError::ChangeStreamFatal(m) | WtError::Internal(m) => StorageError::Internal(m),
        WtError::Wt(err) => StorageError::Internal(format!("WiredTiger error: {err:?}")),
        WtError::Bson(m) => StorageError::Internal(format!("BSON error: {m}")),
    }
}

#[cfg(test)]
mod sql_field_tests {
    use super::*;

    #[test]
    fn only_a_top_level_field_name_counts() {
        let bytes = |d: Document| bson::to_vec(&d).unwrap();
        assert!(may_hold_sql_system_fields(&bytes(
            bson::doc! {"a": 1, "__sys_ctid": 2}
        )));
        assert!(!may_hold_sql_system_fields(&bytes(
            bson::doc! {"a": "__sys_x"}
        )));
        assert!(!may_hold_sql_system_fields(&bytes(
            bson::doc! {"a": {"__sys_x": 1}}
        )));
        assert!(may_hold_sql_system_fields(b"not bson"));
    }
}
