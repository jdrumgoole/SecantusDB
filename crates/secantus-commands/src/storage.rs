//! The storage seam for command handlers.
//!
//! `secantus-commands` stays **WiredTiger-free** (so it builds in the WT-less
//! `rust` CI job and links into the standalone server without pulling the C
//! library) by talking to storage through this trait rather than depending on
//! the `secantus-storage` crate directly. The real `secantus-storage::Storage`
//! satisfies it via a thin adapter in the server crate (R4), which also
//! translates `secantus_storage::StorageError` into the [`StorageError`] here.
//!
//! Signatures mirror `secantus-storage`'s CRUD methods so the adapter is a
//! near-identity. The trait grows one method per command family as they land;
//! this slice covers the write/count surface (`insert` / `update_matching` /
//! `delete_matching` / `count_matching`).

use bson::{Bson, Document};
pub use secantus_core::deadline::Pull;
pub use secantus_core::recordid::RecordId;
pub use secantus_core::spill_table::SpillTables;
use secantus_core::vars::Vars;
// Re-exported so trait implementors (the WT adapter) can name the collation type
// without a direct `secantus-core` dependency.
pub use secantus_core::collation::Collation;

/// A query hint at the command seam: the raw `hint` value (a string index name,
/// a key-spec document, or the `"_id_"` sentinel; `$natural` only as
/// `{$natural: ±1}`, never the bare string). The adapter
/// converts it to `secantus_storage::Hint`; keeping it as `Bson` lets
/// `secantus-commands` stay decoupled from the storage crate's `Hint` type.
pub type RawHint<'a> = &'a Bson;

/// What a batched delete's staged document takes beyond its BSON, as
/// mongod's working set member does (`secantus_storage`'s constant of the
/// same name, which says how it was measured).
pub const STAGED_DOC_OVERHEAD_BYTES: usize = 136;

/// What ends a batch of a batched delete, each 0 for no limit: the server
/// parameters `batchedDeletesTargetBatchTimeMS`,
/// `batchedDeletesTargetBatchDocs` and `batchedDeletesTargetStagedDocBytes`;
/// and whether a deleteMany is batched at all, `batchUserMultiDeletes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchedDeleteTargets {
    pub batch_time_ms: i64,
    pub batch_docs: i64,
    pub staged_doc_bytes: i64,
    pub user_multi_deletes: bool,
}

/// mongod 8.2.11's defaults.
impl Default for BatchedDeleteTargets {
    fn default() -> Self {
        Self {
            batch_time_ms: 5,
            batch_docs: 10,
            staged_doc_bytes: 2 * 1024 * 1024,
            user_multi_deletes: true,
        }
    }
}

/// One pull from a write's candidate source
/// ([`Storage::with_candidate_source`]).
pub struct Pulled {
    /// The rows the read matched, in its order, each with the bytes it
    /// matched it as.
    pub rows: Vec<(RecordId, Vec<u8>)>,
    /// The statement's yields (`secantus_core::deadline::yields`) when each
    /// row was read, beside `rows`.
    pub yields: Vec<i64>,
    /// The read is at its end: no rows follow these.
    pub exhausted: bool,
    /// The read stopped part-way (an interrupt, a filter that failed on a
    /// document): `rows` are the ones it matched before. The source holds
    /// the error.
    pub stopped: bool,
}

/// A search of a text index ([`Storage::text_rows`]).
pub struct TextAsk<'a> {
    /// The index's name.
    pub index: &'a str,
    /// The values of the key fields ahead of the text's.
    pub prefix: &'a [Bson],
    /// The terms looked up, in the order they are.
    pub terms: &'a [String],
    /// What a document found must match besides.
    pub filter: &'a Document,
    pub vars: &'a Vars,
    pub collation: Option<&'a Collation>,
    /// Stop at this many documents; a score is then the first term's alone.
    pub max: Option<usize>,
}

/// A document a text search found.
pub struct TextRow {
    pub rid: RecordId,
    pub score: f64,
    pub blob: Vec<u8>,
}

/// What a text search read.
#[derive(Default)]
pub struct TextRows {
    pub rows: Vec<TextRow>,
    /// The index entries it read, and the documents it fetched for them.
    pub keys: i64,
    pub docs: i64,
}

/// The documents a query matches, for a caller that orders them itself
/// (`Storage::matching_rows`).
#[derive(Debug, Default)]
pub struct MatchedRows {
    /// `(RecordId, document)`.
    pub rows: Vec<(RecordId, Vec<u8>)>,
    /// The one index whose entries gave the rows their order; `None` when
    /// they are in insertion order.
    pub via: Option<String>,
}

/// What a `compact` compacts (see `secantus_storage::compact`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactTarget<'a> {
    /// A collection: the tables its documents and indexes are kept in.
    Collection(&'a str, &'a str),
    /// The oplog, `local.oplog.rs`.
    Oplog,
    /// The catalog that holds a database's view definitions
    /// (`system.views`).
    Catalog,
}

/// How a `compact` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactReply {
    /// The bytes given back (for a dry run, the estimate).
    Freed(i64),
    /// Another `compact` of the same target is running.
    AlreadyRunning,
    /// The engine was too busy to compact this table.
    Busy(String),
}

/// How an `autoCompact` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoCompactReply {
    /// On or off, as asked.
    Done,
    /// On already, with another configuration.
    AlreadyRunning,
    /// A store held in memory, which has nothing to compact.
    InMemory,
    /// The previous change has not been taken up yet; carries the
    /// platform's text for `EBUSY`.
    Busy(String),
}

/// `(id_key, bson)` document rows, as returned by the collection scans the
/// tailable-find producer polls (`scan_docs_after_id_key`).
pub type IdKeyRows = Vec<(Vec<u8>, Vec<u8>)>;

/// Where an index read starts or resumes ([`Storage::index_entries_from`]).
#[derive(Clone, Copy, Debug)]
pub enum IndexFrom<'a> {
    /// The first entry (the last, reading backward).
    Edge,
    /// The entries holding these leading key values, whatever follows them:
    /// forward, from the first of them; backward, from the last of those
    /// that hold exactly these values (a bare prefix is before every entry
    /// that extends it).
    Values(&'a [Bson]),
    /// Just past (before, reading backward) the entry whose
    /// [`IndexEntry::resume`] this is.
    Resume(&'a [u8]),
}

/// An index entry: its key's per-field `sortkey` encodings joined by
/// `COMPOUND_SEP` (`raw`), its RecordId, and where a read resumes after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    pub raw: Vec<u8>,
    pub rid: RecordId,
    pub resume: Vec<u8>,
}

/// One entry as an index's table holds it ([`Storage::index_keys_page`]).
#[derive(Clone, Debug, PartialEq)]
pub struct IndexKeyRow {
    /// The index key of the entry's values with its end byte, no RecordId.
    pub key: Vec<u8>,
    /// The values as mongod reads them back, which for one number is another
    /// one ([`secantus_core::index_key::misread`]); a collated index's strings
    /// are the collation's sort keys.
    pub values: Vec<Bson>,
    pub rid: RecordId,
    /// The whole table key: where a read goes on from.
    pub entry: Vec<u8>,
}

/// A page of an index's entries and the table they were read from, which
/// tells an index from a later one of its name.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexKeysPage {
    pub table: String,
    pub keys: Vec<IndexKeyRow>,
}

/// An index's entries, in the index's order.
pub type IndexEntries = Vec<IndexEntry>;

/// A collection's documents as `(RecordId, BSON)`, in RecordId order.
pub type Records = Vec<(RecordId, Vec<u8>)>;

/// A collection's record count and sizes as mongod keeps them in its size
/// storer, current with every write (uncommitted ones included) rather than
/// counted when asked: what `count` with no query, `collStats`, `dbStats`
/// and an estimated `dataSize` answer from (`Storage::collection_sizes`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CollectionSizes {
    /// How many documents (mongod's `numRecords`).
    pub records: i64,
    /// Their BSON bytes (mongod's `dataSize`).
    pub data_size: i64,
    /// Per-index bytes, `{index_name: size}`, as [`Storage::index_sizes`]
    /// gives them.
    pub index_sizes: Document,
}

/// The outcome of an `update` operation (mirrors
/// `secantus_storage::UpdateOutcome`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpdateOutcome {
    /// Documents that matched the filter (whether or not they changed).
    pub matched: usize,
    /// Documents actually rewritten (matched *and* the update changed them).
    pub modified: usize,
    /// The `_id` an `upsert` inserted when nothing matched, else `None`.
    pub upserted_id: Option<Bson>,
    /// The post-image of a single-doc (`multi == false`) update / upsert,
    /// captured inside the storage write. `findAndModify {new: true}` must
    /// return this rather than re-`find`ing — the re-read races concurrent
    /// writers and can hand two clients the same "new" document. Captured
    /// only when the caller passes `want_post_image` — a plain `update`
    /// never reads it, so it skips the per-doc clone.
    pub post_image: Option<Document>,
}

/// An E11000 duplicate-key conflict's payload (boxed in [`StorageError`] to keep
/// the error variant small).
#[derive(Debug, Clone, Default)]
pub struct DuplicateKey {
    pub errmsg: String,
    /// Raised while applying an update to a stored document, so mongod reports
    /// it under `Plan executor error during <command> :: caused by ::` -- see
    /// `StorageError::WriteError::exec`. An insert's duplicate key is bare.
    pub exec: bool,
    pub key_pattern: Option<Document>,
    pub key_value: Option<Document>,
    /// Fields that follow `keyValue` in the reply: `hexEncoded` and
    /// `collation`, for a conflict on an index with a collation.
    pub extra: Option<Document>,
}

/// Why an index build was aborted, as `abortIndexBuild`'s `cause` records it
/// (`extra`: a duplicate key's `keyPattern` / `keyValue`).
#[derive(Debug, Clone, PartialEq)]
pub struct IndexBuildAbort {
    pub code: i32,
    pub code_name: String,
    pub errmsg: String,
    pub extra: Document,
}

impl IndexBuildAbort {
    pub fn new(code: i32, code_name: &str, errmsg: impl Into<String>) -> Self {
        IndexBuildAbort {
            code,
            code_name: code_name.to_string(),
            errmsg: errmsg.into(),
            extra: Document::new(),
        }
    }
}

/// An index build in progress.
#[derive(Debug, Clone)]
pub struct IndexBuildInfo {
    pub uuid: [u8; 16],
    pub db: String,
    pub coll: String,
    /// Each index's spec, `{v, key, name, <options>}`.
    pub indexes: Vec<Document>,
    /// mongod's phase number and name.
    pub phase: i32,
    pub phase_str: String,
    pub aborting: bool,
}

/// A storage failure, pre-classified by the adapter into the shape command
/// handlers need to build mongod-faithful replies. The adapter maps the real
/// `secantus_storage::StorageError` variants onto these.
#[derive(Debug, Clone)]
pub enum StorageError {
    /// An E11000 duplicate-key conflict — becomes a per-op `writeError` with
    /// `code: 11000` plus `keyPattern` / `keyValue` when known.
    DuplicateKey(Box<DuplicateKey>),
    /// A per-operation failure the adapter has already mapped to a mongod error
    /// `code` (e.g. a bad filter → `2`, an immutable `_id` → `66`). Becomes a
    /// per-op `writeError`; the batch continues (unordered) or stops (ordered).
    WriteError {
        code: i32,
        errmsg: String,
        /// Whether mongod reports this one under its update-executor wrapper,
        /// `Plan executor error during <command> :: caused by ::`. True for the
        /// errors discoverable only while applying an update to a particular
        /// stored document (a `$push` onto a non-array, an `$inc` overflow, an
        /// `_id` change); false for parse errors readable from the update spec
        /// alone (an unknown modifier, a path conflict). Probed 8.2.11
        /// (2026-09-06) for both `update` and `findAndModify`. The command
        /// handlers apply the wrapper because only they know the command name.
        exec: bool,
    },
    /// The query failed as mongod chose its plan, before the command's
    /// executor ran: no wrapper of the executor's goes on it, and a write
    /// wrote nothing. `errmsg` is the whole message (RM-937).
    Planner { code: i32, errmsg: String },
    /// A write left a document failing the collection validator: mongod's
    /// `DocumentValidationFailure` (121). It is raised by the update executor,
    /// so an update or findAndModify reports it under `Plan executor error
    /// during <command> :: caused by ::` (measured 8.2.11, 2026-10-06), with an
    /// `errInfo` the handler builds from this document and the validator.
    ValidationFailure(Box<Document>),
    /// An unexpected internal failure — surfaces as a command-level
    /// `InternalError` (`code: 1`), not a per-op write error.
    Internal(String),
    /// A write lost a `WT_ROLLBACK` race — mongod's `WriteConflict` (112). The
    /// command layer surfaces it as a command-level error (so the dispatch
    /// transaction envelope attaches the `TransientTransactionError` label).
    WriteConflict,
}

/// A change-stream watch scope (mirrors `secantus_storage::changestreams::Scope`;
/// the WiredTiger-backed adapter translates). WT-free so the command crate
/// stays WT-free — the `$changeStream` handler builds it from the pipeline.
#[derive(Debug, Clone, PartialEq)]
pub enum ChangeStreamScope {
    /// Whole-cluster change stream (`watch()` on the client).
    Cluster,
    /// A single database (`db.watch()`).
    Db(String),
    /// A single collection (`coll.watch()`).
    Coll { db: String, coll: String },
}

/// Full-document / pre-image projection modes for a change-stream watch, passed
/// through to `secantus_storage::changestreams::project`. Plain strings keep the
/// seam WT-free.
#[derive(Debug, Clone, Default)]
pub struct ChangeStreamOptions {
    /// `"default"` / `"updateLookup"` / `"whenAvailable"` / `"required"`.
    pub full_document: String,
    /// `"off"` / `"whenAvailable"` / `"required"`.
    pub full_document_before_change: String,
    /// `showExpandedEvents: true` surfaces DDL events (create / modify / …).
    pub show_expanded_events: bool,
    /// `startAtOperationTime`: an entry before it is not an event.
    pub start_ts: Option<bson::Timestamp>,
    /// Resuming from the token of an event inside an `applyOps` entry:
    /// `(position of the entry, place of that event in it)`. The entry's
    /// events before that place were delivered already.
    pub resume_skip: Option<(i64, i64)>,
}

/// An oplog position (a row's RecordId, `secs << 32 | inc`) from its time.
pub fn ts_position(t: bson::Timestamp) -> i64 {
    (((t.time as u64) << 32) | t.increment as u64).min(i64::MAX as u64) as i64
}

/// The time of an oplog position.
pub fn position_ts(position: i64) -> bson::Timestamp {
    bson::Timestamp {
        time: (position as u64 >> 32) as u32,
        increment: position as u32,
    }
}

/// One poll of the oplog tail for a change-stream cursor: the projected event
/// documents (as `bson::encode` bytes), the new oplog position consumed (the
/// seq of the last entry read), and whether an invalidating event
/// (drop / rename / dropDatabase on the watched scope) was produced.
#[derive(Debug, Clone, Default)]
pub struct ChangeStreamBatch {
    pub events: Vec<Vec<u8>>,
    pub new_position: i64,
    pub invalidated: bool,
    /// A fatal projection error (e.g. `fullDocument: required` with
    /// changeStreamPreAndPostImages disabled) — `(code, errmsg)`. The producer
    /// surfaces it as a getMore-time `ok: 0` reply that ends the stream.
    pub fatal: Option<(i32, String)>,
}

/// What the store counted for one operation (RM-023): WiredTiger's
/// per-session statistics for every session it used -- bytes and
/// microseconds -- and the index keys its writes inserted and deleted, as
/// mongod counts them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OperationCounts {
    pub bytes_read: i64,
    pub bytes_written: i64,
    pub read_micros: i64,
    pub write_micros: i64,
    pub cache_wait_micros: i64,
    /// WiredTiger's counters of its optional and its mandatory eviction waits.
    pub cache_interruptible_micros: i64,
    pub cache_mandatory_micros: i64,
    pub schema_lock_wait_micros: i64,
    pub handle_lock_wait_micros: i64,
    /// What a transaction still running has added to the cache.
    pub txn_bytes_dirty: i64,
    /// The new updates a transaction still running has made.
    pub txn_updates: i64,
    /// `None` when the operation inserted no index key: mongod prints the
    /// count only for an operation that inserted documents or keys.
    pub keys_inserted: Option<i64>,
    pub keys_deleted: Option<i64>,
    /// How long the operation held oplog slots open before the writes that
    /// minted them committed, in microseconds: mongod's
    /// `totalOplogSlotDurationMicros` (RM-361).
    pub oplog_slot_micros: i64,
}

impl OperationCounts {
    /// These counts with the engine's statistics of `o` added.
    pub fn plus_engine(mut self, o: &OperationCounts) -> Self {
        self.bytes_read += o.bytes_read;
        self.bytes_written += o.bytes_written;
        self.read_micros += o.read_micros;
        self.write_micros += o.write_micros;
        self.cache_wait_micros += o.cache_wait_micros;
        self.cache_interruptible_micros += o.cache_interruptible_micros;
        self.cache_mandatory_micros += o.cache_mandatory_micros;
        self.schema_lock_wait_micros += o.schema_lock_wait_micros;
        self.handle_lock_wait_micros += o.handle_lock_wait_micros;
        self.txn_bytes_dirty += o.txn_bytes_dirty;
        self.txn_updates += o.txn_updates;
        self
    }
}

/// What opening the store did, for the lines mongod writes on
/// `initandlisten` as it starts: the lock file (`Detected unclean shutdown`),
/// `Opening WiredTiger` with its configuration, `WiredTiger opened` with how
/// long that took, and the timings `mongod startup complete` sums up.
#[derive(Debug, Clone)]
pub struct StoreOpening {
    /// When the open began.
    pub started: std::time::Instant,
    /// The lock file's path, whether it said the last shutdown was unclean,
    /// and how long taking it took; `None` when no lock file was taken.
    pub lock_file: Option<(String, bool, std::time::Duration)>,
    /// The home held no store before (mongod writes new metadata).
    pub new_store: bool,
    /// The configuration `wiredtiger_open` was given.
    pub wt_config: String,
    /// How long `wiredtiger_open` took.
    pub wt_open: std::time::Duration,
    /// The messages WiredTiger wrote while it opened, in order, as it
    /// formatted them: JSON objects under `json_output=(message)`.
    pub wt_messages: Vec<String>,
    /// WiredTiger's recovery timestamp right after the open, 0 when none.
    pub recovery_timestamp: u64,
    /// How long the whole open took after the lock file.
    pub open: std::time::Duration,
}

/// What opening the spill engine at startup did (RM-305): the
/// configuration `wiredtiger_open` was given, the messages WiredTiger wrote
/// while it opened, and how long it took.
#[derive(Debug, Clone)]
pub struct SpillOpening {
    pub config: String,
    pub messages: Vec<String>,
    pub open: std::time::Duration,
    /// How many tables an earlier run left in the engine, dropped as it
    /// opened (`Dropping spill idents`, 10682200).
    pub dropped_idents: i64,
}

/// One committed write to the collection [`Storage::set_op_observer`] names.
pub enum ObservedOp<'a> {
    /// A document was inserted or updated: its bytes now.
    Put(&'a [u8]),
    /// A document was deleted: the bytes it had.
    Delete(&'a [u8]),
    /// The collection was dropped, or replaced by a rename.
    Drop,
}

/// What [`Storage::set_op_observer`] reports to.
pub type OpObserverFn = Box<dyn Fn(ObservedOp<'_>) + Send + Sync>;

/// What [`Storage::set_op_check`] checks each document put with, before its
/// statement commits: `Err((code, errmsg))` refuses the write.
pub type OpCheckFn = Box<dyn Fn(&[u8]) -> Result<(), (i32, String)> + Send + Sync>;

/// How a search index compares the vectors of a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorSimilarity {
    Cosine,
    DotProduct,
    Euclidean,
}

/// A field of vectors a search index's definition names.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorField {
    pub path: String,
    pub similarity: VectorSimilarity,
    pub dimensions: usize,
    /// The graph's `maxEdges` and `numEdgeCandidates`; `None` for a field
    /// whose `indexingMethod` is `flat`.
    pub graph: Option<(usize, usize)>,
}

/// A search index to create.
#[derive(Debug, Clone, PartialEq)]
pub struct NewSearchIndex {
    pub id: String,
    pub name: String,
    /// Its `type`.
    pub kind: String,
    pub definition: Document,
    pub fields: Vec<VectorField>,
}

/// A search index, as the storage keeps it.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchIndex {
    pub id: String,
    pub name: String,
    pub kind: String,
    /// Its definitions, oldest first: one, and while an update is built the
    /// one it replaces before it.
    pub versions: Vec<SearchIndexVersion>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchIndexVersion {
    pub number: i64,
    pub created: bson::DateTime,
    pub definition: Document,
    /// Searches can use it.
    pub built: bool,
}

impl SearchIndex {
    /// The definition searches use: the newest that is built.
    pub fn serving(&self) -> Option<&SearchIndexVersion> {
        self.versions.iter().rev().find(|v| v.built)
    }
}

/// A search for the documents nearest to a vector.
pub struct VectorQuery<'a> {
    /// The search index's id.
    pub index: &'a str,
    pub field: &'a VectorField,
    /// The query vector, as the payload of a BSON binary vector.
    pub vector: &'a [u8],
    /// The candidates to consider; `None` for an exact search.
    pub candidates: Option<usize>,
    pub limit: usize,
    pub filter: &'a Document,
}

fn no_search_indexes() -> StorageError {
    StorageError::Internal("this storage has no search indexes".into())
}

/// The storage operations the command handlers depend on. Bytes at the seam:
/// documents go in/out as `bson::encode` bytes, as they come off the WT cursor.
pub trait Storage: Send + Sync {
    /// The spill engine aggregation stages spill to, as mongod 8.2's
    /// (`<dbpath>/_tmp/spilldb`, RM-325). `None` (the default, for test
    /// fakes): a stage keeps its own file.
    fn spill_tables(&self) -> Option<std::sync::Arc<dyn SpillTables>> {
        None
    }

    /// Open the spill engine now, as mongod 8.2 does at startup ("Opening
    /// spill WiredTiger"), and say what the open did. `Ok(None)` (the
    /// default, for test fakes) when there is none or it is already open.
    fn open_spill_engine(&self) -> Result<Option<SpillOpening>, String> {
        Ok(None)
    }

    /// True when the store is non-persistent (WiredTiger `in_memory=true`).
    ///
    /// Read by `serverStatus.storageEngine.persistent`. Defaults to `false`
    /// (i.e. persistent) so test fakes, which are not the thing whose
    /// durability anyone is asking about, need not implement it; the
    /// WiredTiger-backed adapter forwards to the real flag.
    fn in_memory(&self) -> bool {
        false
    }

    /// What opening the store did, for the startup lines. Default `None`
    /// (test fakes open nothing); the WiredTiger-backed adapter forwards
    /// the record the store kept.
    fn opening(&self) -> Option<StoreOpening> {
        None
    }

    /// The directory the store lives in (mongod's `dbpath`), whose
    /// filesystem `dbStats` reports as `fsUsedSize` / `fsTotalSize`.
    /// Default `None` (test fakes keep no files); the WiredTiger-backed
    /// adapter forwards the WiredTiger home.
    fn data_path(&self) -> Option<String> {
        None
    }

    /// The current cluster time WITHOUT advancing it — for reply gossip
    /// (`$clusterTime` / `operationTime` attached to every reply). The default
    /// returns a zero timestamp (test fakes don't track cluster time); the
    /// WiredTiger-backed adapter forwards to `Storage::peek_cluster_time`.
    fn peek_cluster_time(&self) -> bson::Timestamp {
        bson::Timestamp {
            time: 0,
            increment: 0,
        }
    }

    /// Snapshot reads at a timestamp (RM-210): the newest timestamp at or
    /// below which every write has committed, and the oldest one history is
    /// kept back to -- or `None` for a store that keeps no history (its data
    /// tables are logged, and WiredTiger keeps no timestamps for those).
    fn snapshot_clock(&self) -> Option<(bson::Timestamp, bson::Timestamp)> {
        None
    }

    /// Run `f` with every read it makes at `at`. The default just runs it.
    fn read_at(&self, _at: bson::Timestamp, f: &mut dyn FnMut()) -> Result<(), StorageError> {
        f();
        Ok(())
    }

    /// Run `f`, inside [`Self::read_at`], outside its timestamp: it reads
    /// the latest data, and what it writes is written. The default just runs
    /// it.
    fn outside_read_at(&self, f: &mut dyn FnMut()) {
        f();
    }

    /// The majority-commit point: every write at or below it survives a
    /// crash. `None` for a store that has none apart from its newest write
    /// (a standalone's, one held in memory, a test double).
    fn majority_point(&self) -> Result<Option<bson::Timestamp>, StorageError> {
        Ok(None)
    }

    /// Wait at most `timeout` for the majority-commit point to reach `at`,
    /// and say whether it has.
    fn wait_for_majority(
        &self,
        _at: bson::Timestamp,
        _timeout: std::time::Duration,
    ) -> Result<bool, StorageError> {
        Ok(true)
    }

    /// The newest oplog entry the majority-commit point covers, as a
    /// position: mongod's last committed optime.
    fn majority_tail_seq(&self) -> i64 {
        self.oplog_tail_seq()
    }

    /// [`Self::wait_for_oplog`] for majority-committed entries.
    fn wait_for_majority_oplog(&self, after_seq: i64, timeout_ms: u64) -> i64 {
        self.wait_for_oplog(after_seq, timeout_ms)
    }

    /// The oplog position the last stable checkpoint holds the data up to,
    /// 0 when there is none.
    fn stable_checkpoint_seq(&self) -> i64 {
        0
    }

    /// The next monotonic cluster time, ADVANCING and persisting it — for
    /// `hello`'s `lastWrite.opTime.ts` (mirrors `Storage.current_cluster_time`).
    /// Minting (rather than peeking) keeps the advertised opTime strictly greater
    /// than the last write, which is what `startAtOperationTime` resumes rely on.
    /// The default forwards to `peek_cluster_time` (fakes don't track time).
    fn current_cluster_time(&self) -> bson::Timestamp {
        self.peek_cluster_time()
    }

    // --- change streams (R3b) ----------------------------------------------
    //
    // The command crate stays WiredTiger-free, but the change-stream projector
    // (`changestreams::project`) needs the concrete `secantus_storage::Storage`
    // for `updateLookup` find / pre-image reads. So the tailable getMore loop
    // drives these trait methods; the adapter implements them by tailing the
    // oplog and projecting. Defaults make test fakes (which don't tail) compile.

    /// An event over the document limit as the fragments
    /// `$changeStreamSplitLargeEvent` sends, or as it is when it is under it.
    fn split_change_event(&self, event: Document) -> Result<Vec<Document>, StorageError> {
        Ok(vec![event])
    }

    /// Read up to `limit` majority-committed entries of the oplog from
    /// `after_seq` (exclusive), fewer where they are large, and project the change events that match
    /// `scope`. Returns the event bytes, the
    /// new position consumed, and whether an invalidating event was produced.
    /// Default: an empty batch at the same position (no oplog to tail).
    fn change_stream_poll(
        &self,
        _scope: &ChangeStreamScope,
        _opts: &ChangeStreamOptions,
        after_seq: i64,
        _limit: usize,
    ) -> Result<ChangeStreamBatch, StorageError> {
        Ok(ChangeStreamBatch {
            events: Vec::new(),
            new_position: after_seq,
            invalidated: false,
            fatal: None,
        })
    }

    /// Block until the oplog advances past `after_seq` or `timeout_ms` elapses;
    /// return the current tail seq. Used for `awaitData`. Default: `after_seq`.
    fn wait_for_oplog(&self, after_seq: i64, _timeout_ms: u64) -> i64 {
        after_seq
    }

    /// Wake any blocked `wait_for_oplog` waiters without advancing the oplog
    /// (`killCursors` uses this to unblock a tailing getMore). Default: no-op.
    fn notify_oplog_waiters(&self) {}

    /// Wait for the writes in flight, so that a scan of `local.oplog.rs`
    /// that starts now reads every entry acknowledged before it. A scan
    /// calls it once, as it starts. Default: no-op.
    fn wait_for_oplog_visibility(&self) {}

    /// The current oplog tail seq (`next_seq - 1`) — a fresh watch starts here
    /// (it sees events strictly after it). Default: 0.
    fn oplog_tail_seq(&self) -> i64 {
        0
    }

    /// The smallest oplog seq still retained (retention floor); 0 if empty.
    /// A resume token older than this has fallen off the oplog. Default: 0.
    fn oplog_floor_seq(&self) -> i64 {
        0
    }

    /// [`Self::coll_mod`], with `given` (what the command said) recorded for
    /// change streams. Default: `coll_mod` with `opts`.
    fn coll_mod_recording(
        &self,
        db: &str,
        coll: &str,
        opts: &Document,
        _given: &Document,
    ) -> Result<(), StorageError> {
        self.coll_mod(db, coll, opts)
    }

    /// Name the transaction the writes on this thread belong to, so its
    /// oplog entries carry the session, or `None` for none. Default: nothing.
    fn set_oplog_session(&self, _session: Option<(Vec<u8>, i64)>) {}

    /// Mark the writes on this thread as a retryable write's (encoded
    /// `lsid`, `txnNumber`, the statement id of each statement position),
    /// so its oplog entries carry the session; `None` clears.
    fn set_retryable_session(&self, _session: Option<(Vec<u8>, i64, Vec<i32>)>) {}

    /// Replace the statement ids of this thread's retryable write.
    fn remap_retryable_statements(&self, _ids: Vec<i32>) {}

    /// The statement position the next update or delete runs.
    fn set_statement_position(&self, _position: Option<usize>) {}

    /// The statement positions of the measurements the next write of a
    /// time-series bucket takes in; none for any other write.
    fn set_bucket_positions(&self, _positions: Vec<usize>) {}

    /// The statement position of each document the next insert is handed.
    fn set_insert_positions(&self, _positions: Option<Vec<usize>>) {}

    /// Mark this thread's retryable write as a `findAndModify` returning the
    /// post-image (`Some(true)`) or the pre-image; `None` clears.
    fn set_retry_image(&self, _post: Option<bool>) {}

    /// The `ts` of the last retryable write's oplog entry this thread wrote.
    fn take_last_retryable_ts(&self) -> Option<bson::Timestamp> {
        None
    }

    /// The time of the first entry the transaction this thread last
    /// committed logged, once; `None` when it logged none.
    fn take_last_commit_ts(&self) -> Option<bson::Timestamp> {
        None
    }

    /// The seq of the latest oplog entry the writes on this thread logged
    /// and committed since the last call, once; `None` when they logged
    /// none (mongod's client last op, RM-360).
    fn take_last_logged_seq(&self) -> Option<i64> {
        None
    }

    /// Finish creating time-series collection `db.coll`, once its buckets
    /// and their default index exist: write its `system.views` document,
    /// logged as mongod 8.2.11 logs it, last (RM-740). Default: nothing.
    fn finish_time_series_create(&self, _db: &str, _coll: &str) -> Result<(), StorageError> {
        Ok(())
    }

    /// Write this thread's writes without oplog entries while the returned
    /// guard lives: what mongod keeps beside the oplog rather than in it (a
    /// `findAndModify`'s retry image, a session's `config.transactions`
    /// row).
    fn unreplicated(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }

    /// Run this thread's writes, while the returned guard lives, as one
    /// operation: as mongod runs a write and what it keeps beside it (a
    /// retryable write's `config.transactions` row and retry image, a
    /// transaction's row) in one unit of work at the timestamp of its oplog
    /// entry, a write of the operation that logs no entry of its own commits
    /// at the timestamp of the operation's entry before it, held above the
    /// stable timestamp until the guard drops (RM-746).
    fn op_scope(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }

    /// A high-water-mark resume token at the oplog position `seq` (a
    /// timestamp), encoded as `bson::encode({_data: "<hex>"})`. Returned as
    /// the `postBatchResumeToken` of a change-stream batch that ended on no
    /// event, so the client can resume past a quiet stretch: a stream resumed
    /// from it reads the entries at or after that time. Built via the same
    /// encoder as event tokens. Default: empty (no token).
    fn high_water_mark_token(&self, _seq: i64) -> Vec<u8> {
        Vec::new()
    }

    /// Insert a batch of already-encoded documents. Returns
    /// `(inserted_count, write_errors)` where each write-error document is the
    /// mongod shape `{index, code, errmsg, keyPattern?, keyValue?}` and `index`
    /// refers to a position in `docs`. `ordered` stops at the first error.
    fn insert(
        &self,
        db: &str,
        coll: &str,
        docs: Vec<Vec<u8>>,
        ordered: bool,
    ) -> Result<(usize, Vec<Document>), StorageError>;

    /// [`Self::insert`] as oplog application (`applyOps`) inserts: mongod
    /// applies a document past the 16 MiB a client insert may write, up to
    /// its internal limit of 16 MiB plus 16 KiB.
    fn insert_from_oplog_application(
        &self,
        db: &str,
        coll: &str,
        docs: Vec<Vec<u8>>,
        ordered: bool,
    ) -> Result<(usize, Vec<Document>), StorageError> {
        self.insert(db, coll, docs, ordered)
    }

    /// Apply one update spec. `update` is the document-form update (operators or
    /// a replacement); pipeline-form updates are a later slice.
    fn update_matching(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        update: &Document,
        multi: bool,
        upsert: bool,
    ) -> Result<UpdateOutcome, StorageError>;

    /// Operator-form update with positional operators (`$` / `$[]` / `$[ident]`)
    /// resolved via `array_filters` and the query filter, plus `let_vars` (command
    /// `let`) visible to `$expr` in the filter. The default forwards to
    /// `update_matching` (ignoring `array_filters` / `let_vars`) so fakes / the
    /// no-positional path are unaffected; the WiredTiger adapter routes to the
    /// option-aware `Storage::update_matching`.
    #[allow(clippy::too_many_arguments)]
    fn update_matching_array_filters(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        update: &Document,
        multi: bool,
        upsert: bool,
        _array_filters: &[Document],
        _let_vars: &Vars,
        _collation: Option<&Collation>,
        _validator: Option<&Document>,
        // `validationLevel: "moderate"` — exempt docs that ALREADY failed the
        // validator from update-time validation (inserts stay validated).
        _validator_moderate: bool,
        _want_post_image: bool,
    ) -> Result<UpdateOutcome, StorageError> {
        self.update_matching(db, coll, filter, update, multi, upsert)
    }

    /// Pipeline-form update (`u: [ {$set: …}, … ]`): each matched doc is rewritten
    /// by running the aggregation pipeline over it, diff-style in the oplog;
    /// `let_vars` (command `let`) are visible to `$expr` in the filter and to the
    /// pipeline expressions. The default rejects it as a `BadValue` write error
    /// (test fakes don't implement pipeline updates); the WiredTiger adapter
    /// forwards to `Storage::update_matching_pipeline`.
    #[allow(clippy::too_many_arguments)]
    fn update_matching_pipeline(
        &self,
        _db: &str,
        _coll: &str,
        _filter: &Document,
        _pipeline: &[Bson],
        _multi: bool,
        _upsert: bool,
        _let_vars: &Vars,
        _collation: Option<&Collation>,
        _validator: Option<&Document>,
        // `validationLevel: "moderate"` — exempt docs that ALREADY failed the
        // validator from update-time validation (inserts stay validated).
        _validator_moderate: bool,
        _want_post_image: bool,
    ) -> Result<UpdateOutcome, StorageError> {
        Err(StorageError::WriteError {
            code: 2,
            errmsg: "pipeline-form updates are not supported by this storage backend".into(),
            exec: false,
        })
    }

    /// [`Self::update_matching_pipeline`] with `upsertSupplied`: an upsert
    /// that matches nothing inserts `supplied` as it stands, in the same
    /// statement as the match. The default rejects it like a pipeline update.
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
        if supplied.is_some() {
            return Err(StorageError::WriteError {
                code: 2,
                errmsg: "upsertSupplied is not supported by this storage backend".into(),
                exec: false,
            });
        }
        self.update_matching_pipeline(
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
    }

    /// Delete up to `limit` documents matching `filter` (`0` ⇒ all).
    fn delete_matching(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        limit: usize,
    ) -> Result<usize, StorageError>;

    /// Delete with `let_vars` (command `let`) visible to `$expr` in the filter.
    /// The default forwards to `delete_matching` (ignoring `let_vars`) so fakes
    /// are unaffected; the WiredTiger adapter routes to the let-aware
    /// `Storage::delete_matching`.
    #[allow(clippy::too_many_arguments)]
    fn delete_matching_with_let(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        limit: usize,
        _let_vars: &Vars,
        _collation: Option<&Collation>,
    ) -> Result<usize, StorageError> {
        self.delete_matching(db, coll, filter, limit)
    }

    /// `delete_matching_with_let` reading the documents the way `hint` says,
    /// which decides the document a `limit: 1` delete removes. The default
    /// ignores the hint so fakes are unaffected.
    #[allow(clippy::too_many_arguments)]
    fn delete_matching_hinted(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        limit: usize,
        let_vars: &Vars,
        collation: Option<&Collation>,
        _hint: Option<RawHint<'_>>,
    ) -> Result<usize, StorageError> {
        self.delete_matching_with_let(db, coll, filter, limit, let_vars, collation)
    }

    /// Count documents matching `filter`.
    fn count_matching(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
    ) -> Result<usize, StorageError>;

    /// Count with a `collation` applied to string comparison. The default
    /// forwards to `count_matching` (ignoring collation) so fakes are unaffected;
    /// the WiredTiger adapter routes to the collation-aware storage path
    /// (forcing a COLLSCAN). `None` collation = the default path.
    fn count_collated(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        _collation: Option<&Collation>,
    ) -> Result<usize, StorageError> {
        self.count_matching(db, coll, filter)
    }

    /// All documents matching `filter`, in `sort` order (or natural order when
    /// `sort` is `None`), optionally index-`hint`ed. Mirrors
    /// `secantus_storage::find_matching_with`; **skip / limit / projection are
    /// applied by the `find` handler**, not here (the storage method returns the
    /// full ordered match set). A bad hint or filter surfaces as
    /// `StorageError::WriteError { code: 2, .. }` (BadValue).
    fn find(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        sort: Option<&Document>,
        hint: Option<RawHint<'_>>,
    ) -> Result<Vec<Vec<u8>>, StorageError>;

    /// `find` with a `collation` applied to filter comparison + sort order, plus
    /// `let_vars` (command `let`) visible to `$expr` in the filter. The default
    /// forwards to `find` (ignoring both) so fakes are unaffected; the WiredTiger
    /// adapter routes to the collation-/let-aware storage path (collation forces a
    /// COLLSCAN + collation-folded in-memory sort). `None` collation = default.
    #[allow(clippy::too_many_arguments)]
    fn find_collated(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        sort: Option<&Document>,
        hint: Option<RawHint<'_>>,
        _collation: Option<&Collation>,
        _let_vars: &Vars,
    ) -> Result<Vec<Vec<u8>>, StorageError> {
        self.find(db, coll, filter, sort, hint)
    }

    /// The plan THIS server's index router would use for these args, without
    /// executing. `explain` no longer reports it (it reports the plan mongod
    /// runs, see `crate::explain`); this stays as the router's own account of
    /// itself, for diagnostics. Returns `{kind: "COLLSCAN"}` or
    /// `{kind: "IXSCAN", indexName, keyPattern, direction, multikey}`. Default COLLSCAN; the
    /// WT adapter mirrors the storage index router.
    fn explain_plan(
        &self,
        _db: &str,
        _coll: &str,
        _filter: &Document,
        _sort: Option<&Document>,
        _hint: Option<RawHint<'_>>,
    ) -> Result<Document, StorageError> {
        let mut d = Document::new();
        d.insert("kind", "COLLSCAN");
        Ok(d)
    }

    /// Whether some document gives the index an array to index.
    fn index_is_multikey(&self, _db: &str, _coll: &str, _name: &str) -> bool {
        false
    }

    /// The documents matching `filter`, each with its RecordId, in insertion
    /// order: the matched set, for a caller that orders it itself
    /// (`crate::order`). `None` when the store does not offer it or the
    /// collection reads in an order of its own; the caller then reads through
    /// `find_collated`.
    fn matching_rows(
        &self,
        _db: &str,
        _coll: &str,
        _filter: &Document,
        _hint: Option<RawHint<'_>>,
        _collation: Option<&Collation>,
        _let_vars: &Vars,
    ) -> Result<Option<MatchedRows>, StorageError> {
        Ok(None)
    }

    /// The documents a search of a text index finds, on one snapshot: each
    /// term's entries in turn, highest score first, a document where it is
    /// first met. `None` when the store cannot read this way.
    fn text_rows(
        &self,
        _db: &str,
        _coll: &str,
        _ask: &TextAsk,
    ) -> Result<Option<TextRows>, StorageError> {
        Ok(None)
    }

    /// WiredTiger's check of `config` as the arguments of `method`
    /// (`"WT_SESSION.create"`): `Err` is its error code and message. `Ok`
    /// (the default, for test fakes) when there is no engine to ask.
    fn validate_wt_config(&self, _method: &str, _config: &str) -> Result<(), (i32, String)> {
        Ok(())
    }

    /// A table's creation configuration with its defaults filled in
    /// (`collStats`' `creationString`), for the `table:<ident>` a
    /// [`Storage::collection_ident`] or [`Storage::index_ident`] names, and
    /// the engine's version string.
    fn table_creation_string(&self, _uri: &str) -> Option<(String, String)> {
        None
    }

    /// The engine's statistics of one table, `(description, value)` in its
    /// order, for the same `table:<ident>`. Default: `None`, a backend that
    /// is not WiredTiger.
    #[allow(clippy::type_complexity)]
    fn table_statistics(&self, _uri: &str) -> Option<Result<Vec<(String, i64)>, StorageError>> {
        None
    }

    /// How many documents the collection holds, when no more than `cap`.
    fn collection_count_at_most(
        &self,
        _db: &str,
        _coll: &str,
        _cap: usize,
    ) -> Result<Option<usize>, StorageError> {
        Ok(None)
    }

    /// Every document of the collection with its RecordId, in insertion
    /// order, when it holds no more than `cap`; `None` when it holds more or the store cannot say.
    #[allow(clippy::type_complexity)]
    fn collection_at_most(
        &self,
        _db: &str,
        _coll: &str,
        _cap: usize,
    ) -> Result<Option<Vec<(RecordId, Vec<u8>)>>, StorageError> {
        Ok(None)
    }

    /// The order `sort` puts `blobs` in, as indexes into it, and for each
    /// place in it whether the document compares equal to the one before;
    /// equal documents stay in the order given.
    fn sort_permutation(
        &self,
        blobs: &[&[u8]],
        _sort: &Document,
        _collation: Option<&Collation>,
    ) -> Result<(Vec<usize>, Vec<bool>), StorageError> {
        Ok(((0..blobs.len()).collect(), vec![true; blobs.len()]))
    }

    /// Every index as `list_indexes` gives it, each with its multikey paths,
    /// from one read of the catalog. `None`: the store does not offer it.
    #[allow(clippy::type_complexity)]
    fn planner_indexes(
        &self,
        _db: &str,
        _coll: &str,
    ) -> Result<Option<Vec<(Document, Vec<Vec<String>>)>>, StorageError> {
        Ok(None)
    }

    /// Per key field of an index, the path components that hold an array in
    /// some document (mongod's `multiKeyPaths`).
    fn index_multikey_paths(
        &self,
        _db: &str,
        _coll: &str,
        _name: &str,
    ) -> Result<Vec<Vec<String>>, StorageError> {
        Ok(Vec::new())
    }

    /// Run `f` with the write it makes testing the rows `order` names, in
    /// that order, in place of the candidates the store would pick.
    fn with_candidate_order(&self, _order: Vec<RecordId>, f: &mut dyn FnMut()) {
        f()
    }

    /// Run `f` with the write it makes knowing that each of `rows` matched
    /// its filter as the bytes given, so a candidate it reads as those
    /// bytes is not tested again: mongod tests a write's filter once per
    /// document (RM-391). Default: every candidate is tested.
    fn with_matched_rows(&self, _rows: Vec<(RecordId, Vec<u8>)>, f: &mut dyn FnMut()) {
        f()
    }

    /// Asked inside [`Self::with_matched_rows`], after the write: the row
    /// `recordid` as the write read it, newer than the bytes given when
    /// another writer had changed it and it still matched.
    fn matched_as(&self, _recordid: &RecordId) -> Option<Vec<u8>> {
        None
    }

    /// Run `f` with the write it makes drawing its candidates from
    /// `source` as it writes them ([`Pulled`]): `source(want, max_bytes,
    /// pull)`, `pull` saying where the read yields. Default: every
    /// row the source matches first, as [`Self::with_candidate_order`]
    /// takes them.
    fn with_candidate_source(
        &self,
        source: &mut dyn FnMut(usize, usize, Pull) -> Pulled,
        f: &mut dyn FnMut(),
    ) {
        let mut order = Vec::new();
        loop {
            let pulled = source(0, usize::MAX, Pull::Rows);
            // A read that stopped writes nothing here: the caller answers
            // its error.
            if pulled.stopped {
                return;
            }
            let ended = pulled.exhausted || pulled.rows.is_empty();
            order.extend(pulled.rows.into_iter().map(|(rid, _)| rid));
            if ended {
                break;
            }
        }
        self.with_candidate_order(order, f)
    }

    /// Run `f` with an unbounded delete outside a transaction removing its
    /// matches in batches, each in reverse, as mongod's batched
    /// multi-delete does. Default: in the order they were read.
    fn with_reversed_delete_batches(&self, f: &mut dyn FnMut()) {
        f()
    }

    /// Whether every document `query` matches also matches `partial`, as far
    /// as the index router can prove it (it answers `false` when unsure).
    fn query_implies_partial(&self, _query: &Document, _partial: &Document) -> bool {
        false
    }

    // --- DDL / introspection ------------------------------------------------
    //
    // These carry default no-op/empty implementations so test fakes that don't
    // exercise them keep compiling; the real adapter (`secantus-storage-adapter`)
    // overrides every one. A handler that needs a backend the fake didn't
    // override sees the default, which is fine for unrelated unit tests.

    /// Collection names in `db`.
    fn list_collections(&self, _db: &str) -> Result<Vec<String>, StorageError> {
        Ok(Vec::new())
    }

    /// Names of all databases that hold at least one collection (for
    /// `listDatabases`). Default empty; the WT adapter forwards.
    fn list_databases(&self) -> Result<Vec<String>, StorageError> {
        Ok(Vec::new())
    }

    /// Create a collection. `true` if newly created, `false` if it already existed.
    fn create_collection(&self, _db: &str, _coll: &str) -> Result<bool, StorageError> {
        Ok(true)
    }

    /// Create a collection, persisting `options` (`capped` / `validator` / …) AND
    /// carrying them in the `create` oplog entry so PITR replay reconstructs them.
    /// Default: create then a plain (oplog-silent) option write; the WT adapter
    /// forwards to `Storage::create_collection_with_options`.
    fn create_collection_with_options(
        &self,
        db: &str,
        coll: &str,
        options: &Document,
    ) -> Result<bool, StorageError> {
        let created = self.create_collection(db, coll)?;
        if created && !options.is_empty() {
            self.set_collection_options(db, coll, options)?;
        }
        Ok(created)
    }

    /// The collection's stored options blob (`validator` / `validationAction` /
    /// `changeStreamPreAndPostImages` / `capped` / …), empty when none/unknown.
    /// Default empty (fakes don't track options); the WT adapter forwards.
    fn get_collection_options(&self, _db: &str, _coll: &str) -> Result<Document, StorageError> {
        Ok(Document::new())
    }

    /// Merge `opts` into the collection's stored options (creating it if needed) —
    /// for `create` with options. Default no-op; WT adapter forwards.
    fn set_collection_options(
        &self,
        _db: &str,
        _coll: &str,
        _opts: &Document,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// `collMod`: like [`Storage::set_collection_options`], but also emits a DDL
    /// `op: "c"` `collMod` oplog entry so a `showExpandedEvents` change stream
    /// surfaces a `modify` event. Default falls back to the silent option write.
    fn coll_mod(&self, db: &str, coll: &str, opts: &Document) -> Result<(), StorageError> {
        self.set_collection_options(db, coll, opts)
    }

    /// Drop a collection. `true` if it existed.
    fn drop_collection(&self, _db: &str, _coll: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    /// Index definition documents for a collection (mongod's `listIndexes` shape).
    fn list_indexes(&self, _db: &str, _coll: &str) -> Result<Vec<Document>, StorageError> {
        Ok(Vec::new())
    }

    /// Whether `(db, coll)` exists. Default `false` (test fakes track no
    /// collections); the WiredTiger adapter forwards to the registry.
    fn collection_exists(&self, _db: &str, _coll: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    /// The collection's UUID as it is now, `None` when it does not exist (or
    /// the store keeps none).
    fn collection_uuid_now(&self, _db: &str, _coll: &str) -> Result<Option<Vec<u8>>, StorageError> {
        Ok(None)
    }

    /// A write that let its locks go at a yield finds, as it takes them
    /// back, that the collection it `began` on was dropped or renamed:
    /// mongod's 175, `collection dropped. UUID ...` (RM-843).
    fn check_not_dropped(
        &self,
        _db: &str,
        _coll: &str,
        _began: &Option<Vec<u8>>,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// Per-database profiling state `{level, slowms, sampleRate}` (mongod's
    /// `profile` shape). Default: profiling off.
    fn get_profile(&self, _db: &str) -> Result<Document, StorageError> {
        Ok(bson::doc! { "level": 0i32, "slowms": 100i32, "sampleRate": 1.0 })
    }

    /// Set per-database profiling state. Default no-op (fakes don't persist it).
    fn set_profile(
        &self,
        _db: &str,
        _level: i32,
        _slowms: i32,
        _sample_rate: f64,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// Create an index. `true` if newly created (`false` e.g. for `_id_`).
    fn create_index(
        &self,
        _db: &str,
        _coll: &str,
        _name: &str,
        _key: &Document,
        _options: &Document,
    ) -> Result<bool, StorageError> {
        Ok(true)
    }

    /// Drop a named index. `true` if it existed.
    fn drop_index(&self, _db: &str, _coll: &str, _name: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    /// Drop every non-`_id` index; returns how many were dropped.
    fn drop_all_indexes(&self, _db: &str, _coll: &str) -> Result<usize, StorageError> {
        Ok(0)
    }

    // --- two-phase index builds (RM-187) ---
    //
    // A build over documents runs as mongod's does: set up (the indexes
    // recorded, `startIndexBuild` logged, the collection's writes recorded
    // for it from then on), scanned and drained with the collection taking
    // writes, then committed (`commitIndexBuild`) or aborted
    // (`abortIndexBuild`). A storage without them (the test fakes) answers
    // `false` here and the handler creates each index in one step.

    /// Whether this storage runs two-phase builds.
    fn supports_index_builds(&self) -> bool {
        false
    }

    /// Set up a build of `specs` (`(name, key, options)`) over `(db, coll)`
    /// under `uuid`.
    fn begin_index_build(
        &self,
        _db: &str,
        _coll: &str,
        _uuid: [u8; 16],
        _specs: &[(String, Document, Document)],
        _member: &str,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "index builds are not supported".into(),
        ))
    }

    /// Scan the collection into the build and drain the writes made
    /// meanwhile; `memory_limit` bytes bound its sorters.
    fn run_index_build(&self, _uuid: &[u8; 16], _memory_limit: usize) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "index builds are not supported".into(),
        ))
    }

    /// Record that the build is ready to commit (`commitReadyMembers`).
    fn index_build_ready(&self, _uuid: &[u8; 16], _member: &str) -> Result<(), StorageError> {
        Ok(())
    }

    /// Commit the build; an error leaves it to be aborted.
    fn commit_index_build(&self, _uuid: &[u8; 16]) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "index builds are not supported".into(),
        ))
    }

    /// Abort the build for `cause`.
    fn abort_index_build(
        &self,
        _uuid: &[u8; 16],
        _cause: &IndexBuildAbort,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// Ask the builds over `db` (one collection, one build) to abort.
    fn request_index_build_abort(
        &self,
        _db: &str,
        _coll: Option<&str>,
        _uuid: Option<&[u8; 16]>,
        _cause: &IndexBuildAbort,
    ) -> Vec<[u8; 16]> {
        Vec::new()
    }

    /// Wait until none of `uuids` is running.
    fn wait_index_builds_gone(&self, _uuids: &[[u8; 16]]) {}

    /// The cause an abort of a running build was asked with.
    fn index_build_abort_cause(&self, _uuid: &[u8; 16]) -> Option<IndexBuildAbort> {
        None
    }

    /// The builds running over `db` / `(db, coll)` / everything.
    fn index_builds(&self, _db: Option<&str>, _coll: Option<&str>) -> Vec<IndexBuildInfo> {
        Vec::new()
    }

    /// Merge `opts` into an existing index's stored options (e.g. `prepareUnique`
    /// / `unique`). Backs `collMod {index: {keyPattern|name, ...}}`. `true` if the
    /// index existed. Default no-op for test fakes; the WT adapter forwards to
    /// `Storage::set_index_options`.
    fn set_index_options(
        &self,
        _db: &str,
        _coll: &str,
        _name: &str,
        _opts: &Document,
    ) -> Result<bool, StorageError> {
        Ok(false)
    }

    /// `reIndex`: drop every index but `_id` and build it again from its
    /// options. Default no-op for test fakes; the WT adapter forwards to
    /// `Storage::rebuild_secondary_indexes`.
    fn rebuild_secondary_indexes(&self, _db: &str, _coll: &str) -> Result<(), StorageError> {
        Ok(())
    }

    /// Group the `_id`s of docs sharing a key on index `name` (groups of >= 2).
    /// A non-empty result blocks a `collMod {index: {unique: true}}` conversion
    /// (code 359 + `violations`). Default empty; the WT adapter forwards to
    /// `Storage::find_index_duplicates`.
    fn find_index_duplicates(
        &self,
        _db: &str,
        _coll: &str,
        _name: &str,
    ) -> Result<Vec<Vec<Bson>>, StorageError> {
        Ok(Vec::new())
    }

    /// Note the `_id` of the record this server made of its start in
    /// `local.startup_log`, which tells its starts from a mongod's.
    fn note_startup(&self, _id: &str) -> Result<(), StorageError> {
        Ok(())
    }

    /// The search indexes of a collection, in the order they were made.
    fn search_indexes(&self, _db: &str, _coll: &str) -> Result<Vec<SearchIndex>, StorageError> {
        Ok(Vec::new())
    }

    /// Create search indexes, all or none. `Some`: the name that is taken.
    fn create_search_indexes(
        &self,
        _db: &str,
        _coll: &str,
        _new: &[NewSearchIndex],
    ) -> Result<Option<String>, StorageError> {
        Err(no_search_indexes())
    }

    /// Give the search index `id` a new definition; `false` when there is
    /// no such index.
    fn update_search_index(
        &self,
        _db: &str,
        _coll: &str,
        _id: &str,
        _definition: &Document,
        _fields: &[VectorField],
    ) -> Result<bool, StorageError> {
        Err(no_search_indexes())
    }

    /// Drop the search index `id`; `false` when there is none.
    fn drop_search_index(&self, _db: &str, _coll: &str, _id: &str) -> Result<bool, StorageError> {
        Err(no_search_indexes())
    }

    /// Build the search index `id`, or every one that waits to be, unless
    /// `stop` is set first.
    fn build_search_indexes(
        &self,
        _id: Option<&str>,
        _stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// What the search indexes need now and then: the builds that wait and
    /// the vacuums that are due. `first`: nothing has been done since the
    /// store opened.
    fn tend_search_indexes(
        &self,
        _first: bool,
        _stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// The documents nearest to a vector, nearest first, each with its
    /// score.
    fn search_vectors(
        &self,
        _db: &str,
        _coll: &str,
        _query: &VectorQuery,
    ) -> Result<Vec<(Vec<u8>, f64)>, StorageError> {
        Err(no_search_indexes())
    }

    /// Drop an entire database (all its collections + indexes).
    fn drop_database(&self, _db: &str) -> Result<(), StorageError> {
        Ok(())
    }

    /// The reason user writes are blocked (`setUserWriteBlockMode`), or
    /// `None`. Default: never blocked.
    fn user_writes_blocked(&self) -> Option<String> {
        None
    }

    /// Block user writes for `reason`, or lift the block with `None`.
    fn set_user_write_block(&self, _reason: Option<&str>) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "setUserWriteBlockMode: this storage backend cannot block writes".into(),
        ))
    }

    /// The reason a write to `db` by this thread would be refused now, or
    /// `None` (not blocked, an internal database, or the thread bypasses).
    fn user_write_block_for(&self, _db: &str) -> Option<String> {
        None
    }

    /// Let this thread's writes pass a user write block while the returned
    /// guard lives (`bypassWriteBlockingMode`).
    fn bypass_user_write_block(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }

    /// Force a checkpoint and write a backup `.tar.gz` of the WiredTiger home to
    /// `output_path`, returning `(path, size_bytes)`. Backs `secantusAdmin.backupArchive`
    /// (PITR). Default: unsupported (test fakes have no on-disk state); the WT
    /// adapter forwards to `Storage::create_archive`.
    fn create_archive(&self, _output_path: &str) -> Result<(String, u64), StorageError> {
        Err(StorageError::Internal(
            "backupArchive: this storage backend has no on-disk state to archive".into(),
        ))
    }

    /// Take a PITR v2 base snapshot into `archive_dir` (`base-<head>.tar.gz`),
    /// returning `(path, size_bytes)`. Backs `secantusAdmin.archiveBaseSnapshot`.
    /// Default: unsupported; the WT adapter forwards to
    /// `Storage::archive_base_snapshot`.
    fn archive_base_snapshot(&self, _archive_dir: &str) -> Result<(String, u64), StorageError> {
        Err(StorageError::Internal(
            "archiveBaseSnapshot: this storage backend has no on-disk state to archive".into(),
        ))
    }

    /// Drop oplog rows past the retention window, returning the number pruned.
    /// Backs `secantusAdmin.pruneOplog` — an operator-driven immediate sweep
    /// (the WT backend also prunes opportunistically on every emit). Default:
    /// unsupported; the WT adapter forwards to `Storage::prune_oplog`.
    fn prune_oplog(&self) -> Result<usize, StorageError> {
        Err(StorageError::Internal(
            "pruneOplog: this storage backend has no oplog to prune".into(),
        ))
    }

    /// Append `appendOplogNote`'s no-op oplog entry carrying `data`.
    /// Default: unsupported, a backend with no oplog.
    /// Append a command entry `{op: "c", ns, o}` that changes no data
    /// (`dbCheck`'s), and return its `ts`. Default: nowhere to write it.
    fn append_command_entry(
        &self,
        _ns: &str,
        _o: Document,
    ) -> Result<bson::Timestamp, StorageError> {
        Err(StorageError::Internal(
            "this storage backend has no oplog".into(),
        ))
    }

    /// The replica set's election term, every oplog entry's `t`. Default:
    /// 1, a backend that holds no election.
    fn current_term(&self) -> i64 {
        1
    }

    /// The member's election as it starts (mongod raises the term at every
    /// start of a one-member set after its initiation). Returns the term.
    /// Default: no election, the term stays.
    fn step_up(&self) -> Result<i64, StorageError> {
        Ok(self.current_term())
    }

    fn append_oplog_note(&self, _data: Document) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "appendOplogNote: this storage backend has no oplog".into(),
        ))
    }

    /// The oplog's configured size in bytes, `None` for a backend with no
    /// oplog.
    fn oplog_max_bytes(&self) -> Option<i64> {
        None
    }

    /// Hold the oplog to `bytes` (`replSetResizeOplog`). Default:
    /// unsupported, a backend with no oplog.
    fn set_oplog_max_bytes(&self, _bytes: i64) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "replSetResizeOplog: this storage backend has no oplog".into(),
        ))
    }

    /// Expire change stream pre-images recorded more than `secs` ago as
    /// well as with the oplog: `changeStreamOptions.preAndPostImages.
    /// expireAfterSeconds` (`None`: `"off"`). Default: a backend that
    /// records none.
    fn set_pre_image_expire_after_seconds(&self, _secs: Option<i64>) {}

    /// Report every committed write to `db.coll` to `report`, in the order
    /// they committed: mongod's op observer. `report` runs under the
    /// collection's lock, so it must not read or write the store. `false`
    /// when nothing will be reported. Default: a backend that has none.
    fn set_op_observer(&self, _db: &str, _coll: &str, _report: OpObserverFn) -> bool {
        false
    }

    /// Check each document a statement puts in the observed collection with
    /// `check` before the statement commits (mongod's op observer refuses an
    /// invalid `config.clusterParameters` write). `false` when nothing will
    /// be checked. Default: a backend that has no observer.
    fn set_op_check(&self, _check: OpCheckFn) -> bool {
        false
    }

    /// Keep every oplog entry younger than `secs` (`replSetResizeOplog`'s
    /// `minRetentionHours`). Default: unsupported, a backend with no oplog.
    fn set_oplog_min_retention_seconds(&self, _secs: i64) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "replSetResizeOplog: this storage backend has no oplog".into(),
        ))
    }

    /// The TTL monitor as `(ttlMonitorSleepSecs, enabled, passes, deleted)`;
    /// the sleep is 0 until a client sets it. Default: `None`, a backend with
    /// no monitor.
    fn ttl_monitor(&self) -> Option<(i64, bool, u64, u64)> {
        None
    }

    /// Set `ttlMonitorSleepSecs` and / or `ttlMonitorEnabled`; `None` leaves
    /// a setting alone. Default: nothing to set.
    fn set_ttl_monitor(&self, _sleep_secs: Option<i64>, _enabled: Option<bool>) {}

    /// `compact`: compact the tables `target` is kept in. Default: `None`,
    /// a backend with nothing to compact (answered as freeing nothing).
    fn compact(
        &self,
        _target: CompactTarget<'_>,
        _dry_run: bool,
        _free_space_target_mb: Option<i64>,
    ) -> Option<Result<CompactReply, StorageError>> {
        None
    }

    /// `autoCompact`: background compaction on or off. Default: `None`, a
    /// backend with no storage engine to compact.
    fn auto_compact(
        &self,
        _enable: bool,
        _run_once: bool,
        _free_space_target_mb: Option<i64>,
    ) -> Option<Result<AutoCompactReply, StorageError>> {
        None
    }

    /// The storage engine's own statistics, `(description, value)` in its
    /// order, and its version string: what `serverStatus.wiredTiger` reports.
    /// Default: `None`, a backend that is not WiredTiger.
    #[allow(clippy::type_complexity)]
    fn engine_statistics(&self) -> Option<Result<(String, Vec<(String, i64)>), StorageError>> {
        None
    }

    /// `serverStatus.batchedDeletes`, `(batches, docs, stagedSizeBytes,
    /// timeInBatchMillis, refetchesDueToYield)`: what the batched deleteMany
    /// has done since the server started. Default: `None`, a backend with
    /// no batched delete.
    fn batched_deletes(&self) -> Option<[i64; 5]> {
        None
    }

    /// `serverStatus.indexBulkBuilder`: what sorting the keys of the index
    /// builds has done since the server started, in mongod's order. Default:
    /// `None`, a backend that builds no index over documents.
    fn index_bulk_builder(&self) -> Option<Document> {
        None
    }

    /// What ends a batch of a batched delete. Default: mongod's defaults.
    fn batched_delete_targets(&self) -> BatchedDeleteTargets {
        BatchedDeleteTargets::default()
    }

    /// Whether a delete of many from `db.coll` is batched, as mongod decides
    /// it: `batchUserMultiDeletes` is on, the collection records no
    /// pre-images, and it is in no transaction. Default: by the parameter.
    fn batches_deletes(&self, _db: &str, _coll: &str) -> Result<bool, StorageError> {
        Ok(self.batched_delete_targets().user_multi_deletes)
    }

    /// Whether a write to `db.coll` stores each document's pre-image in
    /// `config.system.preimages` (`changeStreamPreAndPostImages` on).
    /// Default: no pre-images.
    fn records_pre_images(&self, _db: &str, _coll: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    /// Change what ends a batch of the batched deletes that start from now.
    /// Default: nothing to set, a backend with no batched delete.
    fn set_batched_delete_targets(&self, _targets: BatchedDeleteTargets) {}

    /// Change mongod's `transactionTooLargeForCacheThreshold`: the share of
    /// the cache's dirty bytes a transaction rolled back under cache
    /// pressure must hold to be `TransactionTooLargeForCache`. Default:
    /// nothing to set, a backend with no such rollback.
    fn set_transaction_too_large_for_cache_threshold(&self, _threshold: f64) {}

    /// The index in its batch of the document this thread's last `insert`
    /// began to write, where one that failed mid-statement stopped. Default:
    /// unknown.
    fn insert_reached(&self) -> Option<usize> {
        None
    }

    /// The spill engine's `serverStatus.spillWiredTiger` numbers: the bytes
    /// its tables hold on disk, its version and its statistics,
    /// `(description, value)` in its order. Default: `None`, a backend with
    /// no spill engine.
    #[allow(clippy::type_complexity)]
    fn spill_engine_status(
        &self,
    ) -> Option<Result<(i64, String, Vec<(String, i64)>), StorageError>> {
        None
    }

    /// Run TTL pruning across every collection, returning the number of docs
    /// deleted. Backs `secantusAdmin.pruneTtl` — an immediate pass (the WT
    /// backend also sweeps on a background cadence). Default: unsupported; the
    /// WT adapter forwards to `Storage::prune_ttl_all_collections`.
    fn prune_ttl_all(&self) -> Result<usize, StorageError> {
        Err(StorageError::Internal(
            "pruneTtl: this storage backend has no TTL indexes to prune".into(),
        ))
    }

    /// Extract a backup archive (from `create_archive`) into `target_dir`,
    /// returning `(abs_target, abs_archive, file_count)`. Backs
    /// `secantusAdmin.restoreArchive` — a side-channel restore into a fresh
    /// directory the operator then points a new server at; the running server's
    /// storage is untouched. Rejects a non-empty target unless `allow_existing`,
    /// and rejects an archive with no `WiredTiger` metadata. Default:
    /// unsupported; the WT adapter forwards to
    /// `secantus_storage::extract_backup_archive_ex`.
    fn restore_archive(
        &self,
        _archive_path: &str,
        _target_dir: &str,
        _allow_existing: bool,
    ) -> Result<(String, String, u64), StorageError> {
        Err(StorageError::Internal(
            "restoreArchive: this storage backend has no on-disk archive support".into(),
        ))
    }

    /// Rename a collection. Returns `(succeeded, error_message)`; `succeeded ==
    /// false` carries a reason (source missing / target exists).
    fn rename_collection(
        &self,
        _src_db: &str,
        _src_coll: &str,
        _dst_db: &str,
        _dst_coll: &str,
        _drop_target: bool,
    ) -> Result<(bool, Option<String>), StorageError> {
        Ok((true, None))
    }

    /// Whether the collection is capped.
    fn collection_is_capped(&self, _db: &str, _coll: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    /// The collection's 16-byte UUID (mongod's collection identity, surfaced as
    /// `info.uuid` BinData(4) in `listCollections` and `ui` in the oplog).
    fn collection_uuid(&self, _db: &str, _coll: &str) -> Result<Vec<u8>, StorageError> {
        Ok(Vec::new())
    }

    /// The time-series buckets the server holds in memory, one for the
    /// server. `None` (the default) gives each insert one of its own, which
    /// reopens every bucket from what is stored.
    fn open_buckets(&self) -> Option<&crate::OpenBuckets> {
        None
    }

    /// The storage engine's configured cache size, in bytes: what
    /// `mongod` derives the time-series bucket size limit from.
    fn storage_cache_bytes(&self) -> u64 {
        4 * 1024 * 1024 * 1024
    }

    /// Documents whose `id_key` sorts strictly after `after` (all of them when
    /// `after` is `None`), as `(id_key, bson)` pairs — the tailable-find producer
    /// polls this for docs inserted since it last returned.
    fn scan_docs_after_id_key(
        &self,
        _db: &str,
        _coll: &str,
        _after: Option<&[u8]>,
    ) -> Result<IdKeyRows, StorageError> {
        Ok(Vec::new())
    }

    /// The smallest `id_key` currently in the collection (`None` if empty) — a
    /// tailable cursor uses it to detect capped rollover (`CappedPositionLost`).
    fn collection_min_id_key(
        &self,
        _db: &str,
        _coll: &str,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        Ok(None)
    }

    /// Documents whose **RecordId** is strictly greater than `after` (all when
    /// `None`), as `(recordid, bson)` pairs in insertion order — the tailable-find
    /// producer polls this. RecordId order is mongod's tailable (insertion) order,
    /// unlike `scan_docs_after_id_key`, which only matches it for monotonic `_id`s.
    fn scan_docs_after_recordid(
        &self,
        _db: &str,
        _coll: &str,
        _after: Option<i64>,
    ) -> Result<Vec<(i64, Vec<u8>)>, StorageError> {
        Ok(Vec::new())
    }

    /// Whether a read of `db.coll` can stream through [`Self::records_after`]
    /// and [`Self::index_entries_from`]. `false` when the store cannot.
    fn can_stream(&self, _db: &str, _coll: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    /// Start counting what the store does for the operation running on
    /// this thread ([`OperationCounts`]), until the returned guard drops.
    /// `None`: this store counts nothing (RM-023).
    fn begin_operation_counts(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }

    /// [`Self::begin_operation_counts`] for an operation of its own run
    /// inside the current one (an index build, which mongod runs on a
    /// thread of its own): its counts do not go on into the current one's.
    fn begin_operation_counts_apart(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }

    /// What the store has counted so far for the operation running on
    /// this thread; `None` outside [`Self::begin_operation_counts`].
    fn operation_counts(&self) -> Option<OperationCounts> {
        None
    }

    /// What the transaction running on this thread has counted in the
    /// engine since its counts were last taken, taken from the operation's:
    /// the share a transaction's update or delete statement reports as its
    /// own, leaving its command none, as mongod's statement takes its
    /// recovery unit's statistics since the last call (RM-385). `None`
    /// outside a transaction, or when the store counts nothing.
    fn take_transaction_counts(&self) -> Option<OperationCounts> {
        None
    }

    /// The RecordId a clustered collection keys the document with this
    /// `_id` by (its index key, as on mongod): where a
    /// `CLUSTERED_IXSCAN` between two `_id`s starts and stops. `None` when
    /// the collection is not clustered, or the store cannot say.
    fn cluster_key(
        &self,
        _db: &str,
        _coll: &str,
        _id: &Bson,
    ) -> Result<Option<RecordId>, StorageError> {
        Ok(None)
    }

    /// Up to `max` documents after RecordId `after` (from the start when
    /// `None`), in RecordId order, with their RecordIds, on this call's
    /// snapshot: a collection scan a streaming cursor resumes batch by batch.
    /// `backward`: descending, before `after` (from the end when `None`).
    /// `None` when the store cannot read this way.
    fn records_after(
        &self,
        _db: &str,
        _coll: &str,
        _after: Option<RecordId>,
        _max: usize,
        _backward: bool,
    ) -> Result<Option<Records>, StorageError> {
        Ok(None)
    }

    /// The documents with these RecordIds as they are now (`None` for one no
    /// longer there): a streaming FETCH. `None` when the store cannot read
    /// this way.
    fn records_by_id(
        &self,
        _db: &str,
        _coll: &str,
        _recordids: &[RecordId],
    ) -> Result<Option<Vec<Option<Vec<u8>>>>, StorageError> {
        Ok(None)
    }

    /// Up to `max` entries of index `name` from `from` on (strictly after
    /// the entry a resume names), in the index's order: an index scan a
    /// streaming cursor resumes. `backward`: descending, from the last entry
    /// no greater than `from` (strictly before a resume's entry). The `_id`
    /// index is read as any other: one entry per document.
    /// `None` when the store cannot read this way.
    #[allow(clippy::too_many_arguments)]
    fn index_entries_from(
        &self,
        _db: &str,
        _coll: &str,
        _name: &str,
        _from: IndexFrom<'_>,
        _after: Option<RecordId>,
        _max: usize,
        _backward: bool,
    ) -> Result<Option<IndexEntries>, StorageError> {
        Ok(None)
    }

    /// Up to `max` entries of index `name` as its table holds them, from
    /// the first at or after (after, when `past`) the table key `from`.
    /// `None` when there is no such index.
    fn index_keys_page(
        &self,
        _db: &str,
        _coll: &str,
        _name: &str,
        _from: &[u8],
        _past: bool,
        _max: usize,
    ) -> Result<Option<IndexKeysPage>, StorageError> {
        Err(StorageError::Internal(
            "this storage backend cannot read an index's keys".into(),
        ))
    }

    /// Whether the document `blob` at `rid` gives index `name` the table
    /// key `entry`, as a write would make it; `None` when there is no such
    /// index.
    fn record_gives_index_key(
        &self,
        _db: &str,
        _coll: &str,
        _name: &str,
        _rid: &RecordId,
        _blob: &[u8],
        _entry: &[u8],
    ) -> Result<Option<bool>, StorageError> {
        Err(StorageError::Internal(
            "this storage backend cannot make an index's keys".into(),
        ))
    }

    /// The smallest **RecordId** currently in the collection (`None` if empty) —
    /// the tailable cursor uses it to detect capped rollover (`CappedPositionLost`),
    /// aligned with the FIFO (RecordId-order) eviction.
    fn collection_min_recordid(&self, _db: &str, _coll: &str) -> Result<Option<i64>, StorageError> {
        Ok(None)
    }

    /// The largest **RecordId** in the collection (`None` if empty) — the
    /// tailable cursor seeds its watermark with this (position at end of the
    /// initial scan, mongod's tailable start point).
    fn collection_max_recordid(&self, _db: &str, _coll: &str) -> Result<Option<i64>, StorageError> {
        Ok(None)
    }

    /// The RecordId of each of `docs` (documents of the collection, found by
    /// `_id`), `None` for one the store does not hold under it; `None` when
    /// the store cannot say. `showRecordId` / `{$meta: "recordId"}`.
    fn record_ids_of(
        &self,
        _db: &str,
        _coll: &str,
        _docs: &[&[u8]],
    ) -> Result<Option<Vec<Option<RecordId>>>, StorageError> {
        Ok(None)
    }

    /// Total size in bytes of the collection's documents.
    fn collection_data_size(&self, _db: &str, _coll: &str) -> Result<i64, StorageError> {
        Ok(0)
    }

    /// A check of the collection against its indexes, for `validate`:
    /// `{records, undecodable, indexes: [{name, keys, missing, extra}]}`.
    /// `None` from a store that cannot check itself.
    fn check_collection(&self, _db: &str, _coll: &str) -> Result<Option<Document>, StorageError> {
        Ok(None)
    }

    /// [`Self::check_collection`] as of the last checkpoint, for a
    /// `validate` with `background: true`. The check also carries `listed`
    /// (the checkpoint's indexes in `listIndexes`' shape, `_id_` left out),
    /// `options` (its catalog options) and, when known, `readTimestamp`.
    /// `Some(None)` when the checkpoint does not hold the collection; `None`
    /// from a store that keeps no checkpoints (one held in memory, a test
    /// double).
    fn check_collection_at_checkpoint(
        &self,
        _db: &str,
        _coll: &str,
    ) -> Result<Option<Option<Document>>, StorageError> {
        Ok(None)
    }

    /// Sync the journal through every commit so far, before a journaled
    /// write is acknowledged. A store with no durable journal has nothing to
    /// do.
    fn flush_journal(&self) -> Result<(), StorageError> {
        Ok(())
    }

    /// [`Self::flush_journal`] for a write whose connection's last op is
    /// `last_op_seq`: it waits only for the entries minted before it.
    fn flush_journal_for(&self, last_op_seq: i64) -> Result<(), StorageError> {
        let _ = last_op_seq;
        self.flush_journal()
    }

    /// The position of the newest oplog entry written, which a timestamp
    /// minted without one leaves: mongod's last applied optime, as its
    /// noop writer compares it (RM-700). 0 with no oplog.
    fn latest_oplog_entry(&self) -> u64 {
        0
    }

    /// The newest oplog position minted: where an index build stands when
    /// its interceptors are set (mongod's `getLatestOplogOpTime`; RM-1104).
    fn latest_oplog_point(&self) -> u64 {
        0
    }

    /// Whether the majority commit point has reached `point`
    /// ([`Self::latest_oplog_point`]); a build whose point it has not
    /// reached waits for it.
    fn oplog_majority_reached(&self, point: u64) -> bool {
        let _ = point;
        true
    }

    /// Whether every commit syncs the journal (`--sync-on-commit`), so that
    /// every acknowledged write must be journaled, its wait included.
    fn syncs_every_commit(&self) -> bool {
        false
    }

    /// mongod's `pauseJournalFlusherBeforeFlush` failpoint, on a store that
    /// has a journal flusher.
    fn pause_journal_flusher(&self, _paused: bool) {}

    /// Take a checkpoint now, as `fsync` does. `false` from a store that
    /// keeps no checkpoints.
    fn checkpoint_now(&self) -> Result<bool, StorageError> {
        Ok(false)
    }

    /// Per-index sizes in bytes (`{index_name: size}`), for `collStats` /
    /// `dbStats`.
    fn index_sizes(&self, _db: &str, _coll: &str) -> Result<Document, StorageError> {
        Ok(Document::new())
    }

    /// The collection's record count and sizes as its size storer keeps
    /// them, read without reading a document ([`CollectionSizes`]). A store
    /// that keeps none answers by counting.
    fn collection_sizes(&self, db: &str, coll: &str) -> Result<CollectionSizes, StorageError> {
        Ok(CollectionSizes {
            records: self.count_matching(db, coll, &Document::new())? as i64,
            data_size: self.collection_data_size(db, coll)?,
            index_sizes: self.index_sizes(db, coll)?,
        })
    }

    /// The WiredTiger table (`table:<ident>`) that holds the collection's
    /// documents, for `collStats`. `None` from a store that has no such table.
    fn collection_ident(&self, _db: &str, _coll: &str) -> Option<String> {
        None
    }

    /// The WiredTiger table (`table:<ident>`) that holds index `name`'s
    /// entries, for `collStats`.
    fn index_ident(&self, _db: &str, _coll: &str, _name: &str) -> Option<String> {
        None
    }

    /// Every row of the durable catalog (`{md, idxIdent, ident, ns}`), in
    /// creation order, for `$listCatalog`. None from a store that keeps no
    /// such catalog.
    fn catalog_entries(&self) -> Result<Vec<Document>, StorageError> {
        Ok(Vec::new())
    }

    /// A number that moves whenever the catalog (its collections, their
    /// options and indexes) changes, or `None` while a change is being made
    /// or where none is kept.
    fn catalog_generation(&self) -> Option<u64> {
        None
    }

    /// How many times plans have read an index of each kind
    /// (`serverStatus`'s `indexStats`) since this process began, those of
    /// indexes since dropped included.
    fn index_feature_uses(&self) -> [i64; crate::catalog_stats::INDEX_FEATURES] {
        Default::default()
    }

    /// Count one use of each of `names`, the indexes a plan just read
    /// (`$indexStats`' `accesses.ops`).
    fn record_index_use(&self, _db: &str, _coll: &str, _names: &[String]) {}

    /// How many times index `name` has been used, and since when: the
    /// moment it was created, or (`None`) since this process began. `None`
    /// altogether when nothing is known of it.
    fn index_use(
        &self,
        _db: &str,
        _coll: &str,
        _name: &str,
    ) -> Option<(i64, Option<bson::DateTime>)> {
        None
    }

    // --- users (R5 auth) ----------------------------------------------------

    /// Store a user record (opaque BSON). Returns `false` if the user already
    /// exists and `replace` is false.
    fn add_user(
        &self,
        _db: &str,
        _username: &str,
        _record: &[u8],
        _replace: bool,
    ) -> Result<bool, StorageError> {
        Ok(true)
    }

    /// The stored user record bytes for `(db, username)`, or `None`.
    fn get_user(&self, _db: &str, _username: &str) -> Result<Option<Vec<u8>>, StorageError> {
        Ok(None)
    }

    /// Drop a user. `true` if it existed.
    fn drop_user(&self, _db: &str, _username: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    /// List user records (all dbs when `db` is `None`), paginated.
    fn list_users(
        &self,
        _db: Option<&str>,
        _skip: usize,
        _limit: usize,
    ) -> Result<Vec<Vec<u8>>, StorageError> {
        Ok(Vec::new())
    }

    // --- custom roles (R5b-3) -----------------------------------------------

    /// Store a custom-role record (opaque BSON). Returns `false` if the role
    /// already exists and `replace` is false.
    fn add_role(
        &self,
        _db: &str,
        _name: &str,
        _record: &[u8],
        _replace: bool,
    ) -> Result<bool, StorageError> {
        Ok(true)
    }

    /// The stored custom-role record bytes for `(db, name)`, or `None`.
    fn get_role(&self, _db: &str, _name: &str) -> Result<Option<Vec<u8>>, StorageError> {
        Ok(None)
    }

    /// Drop a custom role. `true` if it existed.
    fn drop_role(&self, _db: &str, _name: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    /// List custom-role records (all dbs when `db` is `None`), paginated.
    fn list_roles(
        &self,
        _db: Option<&str>,
        _skip: usize,
        _limit: usize,
    ) -> Result<Vec<Vec<u8>>, StorageError> {
        Ok(Vec::new())
    }

    // --- multi-document transactions (T2) ----------------------------------
    //
    // The opaque handle is the storage `UserTransactionHandle`, boxed as
    // `dyn Any + Send` so the command crate (and its test fakes) stay WT-free.
    // The WiredTiger adapter downcasts it. Defaults make the registry's state
    // machine run WITHOUT real isolation (writes apply immediately; abort can't
    // roll back) — enough for the lifecycle / error-label tests; the adapter
    // override adds real WT isolation.

    /// Open a new multi-document transaction, returning an opaque handle. Default
    /// returns a unit handle (no real WT transaction).
    fn begin_user_transaction(&self) -> Result<Box<dyn std::any::Any + Send>, StorageError> {
        Ok(Box::new(()))
    }

    /// Run one in-transaction statement `f` with `handle`'s WT session installed,
    /// so the statement's reads/writes execute inside the transaction. Default
    /// just runs `f` (no installation). Returns the statement's reply document.
    fn run_in_user_transaction(
        &self,
        _handle: &mut (dyn std::any::Any + Send),
        f: &mut dyn FnMut() -> Document,
    ) -> Result<Document, StorageError> {
        Ok(f())
    }

    /// Run `f`, the catalog checks of a transaction's statement, on the
    /// transaction's own session once it has begun, so WiredTiger can roll
    /// the transaction back there under a stuck cache; that rollback is the
    /// `Err`. Default: just `f`.
    fn check_in_user_transaction(
        &self,
        _handle: &mut (dyn std::any::Any + Send),
        f: &mut dyn FnMut(),
    ) -> Result<(), StorageError> {
        f();
        Ok(())
    }

    /// What this thread's last write conflict conflicted in, as mongod names
    /// it in a 112's cause (`WiredTigerIdIndex::_insert: index: _id_; uri:
    /// table:<ident>`), taken so it is reported once. Default: unknown.
    fn take_write_conflict_cause(&self) -> Option<String> {
        None
    }

    /// Has the catalog entry of `db.coll` (its indexes, its options, its
    /// existence) changed since `handle`'s snapshot was taken? mongod refuses
    /// such a transaction's write there (112). Default: never.
    fn catalog_changed_since_snapshot(
        &self,
        _handle: &(dyn std::any::Any + Send),
        _db: &str,
        _coll: &str,
    ) -> bool {
        false
    }

    /// Commit the transaction's WT session. Default no-op.
    fn commit_user_transaction(
        &self,
        _handle: &mut (dyn std::any::Any + Send),
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// Roll back the transaction's WT session. Default no-op.
    fn rollback_user_transaction(
        &self,
        _handle: &mut (dyn std::any::Any + Send),
    ) -> Result<(), StorageError> {
        Ok(())
    }
}
