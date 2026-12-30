//! `mongod`'s time-series bucket catalog: which bucket each measurement goes
//! to, kept in memory across the whole server.
//!
//! A transcription of `mongod` 8.2.11's
//! `src/mongo/db/timeseries/bucket_catalog/` (`bucket_catalog.cpp`,
//! `bucket_catalog_internal.cpp`, `bucket.cpp`, `measurement_map.cpp`,
//! `rollover.cpp`, `reopening.cpp`, `execution_stats.cpp`) and of the write
//! path that turns its batches into bucket documents
//! (`write_ops/timeseries_write_ops_utils_internal.cpp`). The order of every
//! decision is `mongod`'s:
//!
//! - an insert batch is split by meta value and each part sorted by time;
//! - a measurement goes to an open bucket of its series: soft-closed buckets
//!   (time forward) and archived ones (time backward) whose window holds it
//!   first, the fewer measurements the sooner, then the one open bucket;
//! - failing that, a bucket is reopened: an archived one from memory, or --
//!   only while every rollover this measurement met was for time running
//!   backwards, and only with an index on the meta and time -- the first
//!   stored bucket the reopening query finds; otherwise a new bucket;
//! - a bucket rolls over for time forward, time backward, count (1000), size
//!   (the cache-derived limit below) or a schema change, in that order.
//!
//! Size is `mongod`'s accounting, not a document size: the meta value once,
//! each new field's name and two copies of its first value, and after each
//! commit the compressed columns' bytes; before a commit only values over
//! 32 bytes count, at their uncompressed size. A reopened bucket starts from
//! its document's size. The limit is
//! `getCacheDerivedBucketMaxSize(storage cache, active buckets)`: 128000
//! bytes, less when the server holds so many buckets that the cache cannot
//! keep two per bucket of that size; a bucket of fewer than 10 measurements
//! may grow to 12 MB.
//!
//! The catalog's memory (`serverStatus`'s `bucketCatalog.memoryUsage`) is
//! the bytes `mongod`'s tracking allocators charge for its structures,
//! kept by `bucket_memory` as the exemplar (Linux x86-64) lays them out.
//! When that memory passes `timeseriesIdleBucketExpiryMemoryUsageThreshold`
//! a bucket opened in a stripe first expires the stripe's idle buckets
//! (`expireIdleBuckets`): the oldest idle ones are archived, then archived
//! ones closed, at most `timeseriesIdleBucketExpiryMaxCountPerAttempt` + 1
//! of them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use bson::oid::ObjectId;
use bson::spec::BinarySubtype;
use bson::{doc, Binary, Bson, Document};
use secantus_core::bsoncolumn::{ColumnBuilder, Element};

use crate::bucket_memory::{metadata_bytes, stripe_of, BucketMem, BucketView, MemState};
use crate::open_buckets::{ArchivedBuckets, Indexed, OpenBuckets};
use crate::storage::Storage;
use crate::ts_buckets::{fold, Layout, Schema};
use crate::CommandError;

/// `timeseriesBucketMaxCount`.
pub(crate) const MAX_COUNT: u64 = 1000;
/// `timeseriesBucketMaxSize`.
const MAX_SIZE: i32 = 128_000;
/// `timeseriesBucketMinSize`.
const MIN_SIZE: i32 = 5120;
/// `timeseriesBucketMinCount`.
const MIN_COUNT: u64 = 10;
/// `timeseriesLargeMeasurementThreshold`.
const LARGE_MEASUREMENT_THRESHOLD: i32 = 32;
/// `Bucket::kLargeMeasurementsMaxBucketSize`: 16 MB less 4 MB.
const LARGE_MEASUREMENTS_MAX_SIZE: i32 = 16 * 1024 * 1024 - 4 * 1024 * 1024;
/// `BSON("" << BSONObj()).objsize()`.
const EMPTY_OBJ_SIZE: i32 = 12;
/// `kTimeseriesControlCompressedSortedVersion`.
pub(crate) const SORTED_VERSION: i32 = 2;
/// `kTimeseriesControlCompressedUnsortedVersion`.
pub(crate) const UNSORTED_VERSION: i32 = 3;

/// `RolloverReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    None,
    TimeForward,
    TimeBackward,
    Count,
    SchemaChange,
    CachePressure,
    Size,
}

/// `RolloverAction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    None,
    Archive,
    SoftClose,
    HardClose,
}

fn action(reason: Reason) -> Action {
    match reason {
        Reason::Count | Reason::SchemaChange | Reason::CachePressure | Reason::Size => {
            Action::HardClose
        }
        Reason::TimeForward => Action::SoftClose,
        Reason::TimeBackward => Action::Archive,
        Reason::None => Action::None,
    }
}

/// `ExecutionStats`: one counter per field, in the order
/// `appendExecutionStatsToBuilder` writes them.
// Every counter mongod reports is listed, those this server never moves
// (memory thresholds, eras, waits) included: they are reported as 0.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Stat {
    ActiveBuckets,
    BucketInserts,
    BucketUpdates,
    OpenedDueToMetadata,
    ClosedDueToCount,
    ClosedDueToSchemaChange,
    ClosedDueToSize,
    ClosedDueToTimeForward,
    ClosedDueToMemoryThreshold,
    Commits,
    Waits,
    MeasurementsCommitted,
    ClosedDueToReopening,
    ArchivedDueToMemoryThreshold,
    ArchivedDueToTimeBackward,
    Reopened,
    KeptOpenDueToLargeMeasurements,
    ClosedDueToCachePressure,
    Frozen,
    ConvertedToUnsorted,
    Fetched,
    Queried,
    FetchesFailed,
    QueriesFailed,
    ReopenFailedEraMismatch,
    ReopenFailedMalformedId,
    ReopenFailedHashCollision,
    ReopenFailedMarkedFrozen,
    ReopenFailedValidator,
    ReopenFailedMarkedClosed,
    ReopenFailedMinMax,
    ReopenFailedSchema,
    ReopenFailedUncompressedTime,
    ReopenFailedCompression,
    ReopenFailedWriteConflict,
    DuplicateReopened,
    TooLargeInsert,
    TooLargeUpdate,
}

const STAT_NAMES: [&str; 38] = [
    "numActiveBuckets",
    "numBucketInserts",
    "numBucketUpdates",
    "numBucketsOpenedDueToMetadata",
    "numBucketsClosedDueToCount",
    "numBucketsClosedDueToSchemaChange",
    "numBucketsClosedDueToSize",
    "numBucketsClosedDueToTimeForward",
    "numBucketsClosedDueToMemoryThreshold",
    "numCommits",
    "numWaits",
    "numMeasurementsCommitted",
    "numBucketsClosedDueToReopening",
    "numBucketsArchivedDueToMemoryThreshold",
    "numBucketsArchivedDueToTimeBackward",
    "numBucketsReopened",
    "numBucketsKeptOpenDueToLargeMeasurements",
    "numBucketsClosedDueToCachePressure",
    "numBucketsFrozen",
    "numCompressedBucketsConvertedToUnsorted",
    "numBucketsFetched",
    "numBucketsQueried",
    "numBucketFetchesFailed",
    "numBucketQueriesFailed",
    "numBucketReopeningsFailedDueToEraMismatch",
    "numBucketReopeningsFailedDueToMalformedIdField",
    "numBucketReopeningsFailedDueToHashCollision",
    "numBucketReopeningsFailedDueToMarkedFrozen",
    "numBucketReopeningsFailedDueToValidator",
    "numBucketReopeningsFailedDueToMarkedClosed",
    "numBucketReopeningsFailedDueToMinMaxCalculation",
    "numBucketReopeningsFailedDueToSchemaGeneration",
    "numBucketReopeningsFailedDueToUncompressedTimeColumn",
    "numBucketReopeningsFailedDueToCompressionFailure",
    "numBucketReopeningsFailedDueToWriteConflict",
    "numDuplicateBucketsReopened",
    "numBucketDocumentsTooLargeInsert",
    "numBucketDocumentsTooLargeUpdate",
];

/// A collection's (or the server's) execution statistics.
#[derive(Debug, Clone)]
pub(crate) struct ExecutionStats([i64; 38]);

impl Default for ExecutionStats {
    fn default() -> Self {
        ExecutionStats([0; 38])
    }
}

impl ExecutionStats {
    pub(crate) fn get(&self, stat: Stat) -> i64 {
        self.0[stat as usize]
    }

    /// `appendExecutionStatsToBuilder`: `appendNumber` writes an int32
    /// below 2^30 and an int64 from there.
    pub(crate) fn append_to(&self, out: &mut Document) {
        let number = |n: i64| {
            if n.unsigned_abs() < (1 << 30) {
                Bson::Int32(n as i32)
            } else {
                Bson::Int64(n)
            }
        };
        for (i, name) in STAT_NAMES.iter().enumerate() {
            out.insert(*name, number(self.0[i]));
            if i == Stat::MeasurementsCommitted as usize {
                let commits = self.get(Stat::Commits);
                if commits > 0 {
                    out.insert(
                        "avgNumMeasurementsPerCommit",
                        number(self.get(Stat::MeasurementsCommitted) / commits),
                    );
                }
            }
        }
    }
}

/// Counts for one collection and the server, moved together
/// (`ExecutionStatsController`).
struct StatsRef<'a> {
    coll: &'a mut ExecutionStats,
    global: &'a mut ExecutionStats,
}

impl StatsRef<'_> {
    fn add(&mut self, stat: Stat, n: i64) {
        self.coll.0[stat as usize] += n;
        self.global.0[stat as usize] += n;
    }

    fn inc(&mut self, stat: Stat) {
        self.add(stat, 1);
    }
}

/// An open bucket: what `mongod`'s `Bucket` holds, with its
/// `MeasurementMap` (one column builder per data field) and `MinMax`.
#[derive(Debug, Clone)]
struct Bucket {
    id: ObjectId,
    /// The series: the meta value's bytes.
    key: Vec<u8>,
    meta: Option<Bson>,
    /// The window's start (`control.min.<time>`), in milliseconds.
    min_time: i64,
    size: i32,
    /// Measurements staged or committed.
    count: u64,
    committed: u64,
    field_names: HashSet<String>,
    uncommitted_field_names: HashSet<String>,
    schema: Schema,
    rollover: Reason,
    kept_open_for_large: bool,
    sorted: bool,
    /// A reopened bucket's `control.closed: false`, which an update leaves:
    /// whether it stands before the count.
    not_closed: Option<bool>,
    /// The data columns, in the order the bucket document holds them.
    columns: Vec<(String, ColumnBuilder)>,
    /// Each column's place in `columns`.
    column_at: HashMap<String, usize>,
    /// The columns' bytes after the last commit (`_compressedSize`).
    column_bytes: i32,
    /// Measurements in the columns.
    measurements_in_columns: u64,
    /// The time of the last committed measurement.
    last_time: Option<i64>,
    min: Document,
    max: Document,
    /// What the bucket's structures allocate (`bucket_memory`).
    mem: BucketMem,
    /// The bucket's place in its stripe's idle list, when it is on it
    /// (`idleListEntry`).
    idle_since: Option<u64>,
    /// This operation's measurements for the bucket: `(input index, doc)`.
    staged: Vec<(usize, Document)>,
    staged_estimate: i32,
    new_field_names: HashSet<String>,
    opened_due_to_metadata: bool,
    /// The registry's era when the bucket was made (`BucketState` era).
    era: u64,
}

impl Indexed for Bucket {
    fn id(&self) -> ObjectId {
        self.id
    }
    fn series(&self) -> &[u8] {
        &self.key
    }
    fn stripe(&self) -> usize {
        self.mem.stripe
    }
    fn era(&self) -> u64 {
        self.era
    }
    fn era_mut(&mut self) -> &mut u64 {
        &mut self.era
    }
    fn idle_since(&self) -> Option<u64> {
        self.idle_since
    }
    fn idle_since_mut(&mut self) -> &mut Option<u64> {
        &mut self.idle_since
    }
}

impl Bucket {
    /// Count the bucket's structures again.
    fn refresh_mem(&mut self, mem: &mut MemState) {
        let idle = self.idle_since.is_some();
        let view = BucketView {
            field_names: &self.field_names,
            uncommitted: &self.uncommitted_field_names,
            columns: self
                .columns
                .iter()
                .map(|(n, b)| (n.as_str(), b.memory_shape()))
                .collect(),
            idle,
            batch_open: !self.staged.is_empty(),
        };
        let now = self.mem.bytes(&view);
        mem.bucket_resized(&mut self.mem, now);
    }
}

/// One collection's buckets in memory.
#[derive(Default)]
struct Collection {
    open: OpenBuckets<Bucket>,
    archived: ArchivedBuckets,
    frozen: HashSet<ObjectId>,
    stats: ExecutionStats,
}

#[derive(Default)]
struct Inner {
    /// By the bucket collection's UUID: a dropped and recreated collection
    /// starts afresh, as `mongod` keys its catalog.
    collections: HashMap<Vec<u8>, Collection>,
    global: ExecutionStats,
    /// `_bucketIdGenCounter`: seeded at random, one step per bucket.
    id_counter: u64,
    /// What the catalog's structures allocate (`memoryUsage`).
    mem: MemState,
    /// The bucket state registry's `currentEra`: one step per clear.
    era: u64,
    /// `clearedSets`: the era of each clear still tracked.
    clear_ops: std::collections::BTreeSet<u64>,
    /// Open buckets of a cleared collection, or cleared by a direct write,
    /// still in their stripes until they are next touched
    /// (`clearSetOfBuckets` is lazy). Their series is [`cleared_series`].
    cleared: OpenBuckets<ClearedBucket>,
    /// How many archived buckets of cleared collections each stripe holds.
    cleared_archived: BTreeMap<usize, usize>,
}

/// An open bucket that was cleared and that the catalog still holds, in
/// memory and managed.
struct ClearedBucket {
    id: ObjectId,
    uuid: Vec<u8>,
    /// [`cleared_series`].
    series: Vec<u8>,
    mem: BucketMem,
    era: u64,
    idle_since: Option<u64>,
    /// Still counted in `numBuckets`: a bucket a direct write cleared,
    /// whose collection is still there (a drop's buckets left the count
    /// with their collection).
    active: bool,
}

/// The collection and series a cleared bucket belongs to (its
/// `openBucketsByKey` entry), as one key: a UUID's length is fixed.
fn cleared_series(uuid: &[u8], key: &[u8]) -> Vec<u8> {
    [uuid, key].concat()
}

impl ClearedBucket {
    fn new(uuid: &[u8], b: Bucket, active: bool) -> ClearedBucket {
        ClearedBucket {
            id: b.id,
            uuid: uuid.to_vec(),
            series: cleared_series(uuid, &b.key),
            mem: b.mem,
            era: b.era,
            idle_since: b.idle_since,
            active,
        }
    }
}

impl Indexed for ClearedBucket {
    fn id(&self) -> ObjectId {
        self.id
    }
    fn series(&self) -> &[u8] {
        &self.series
    }
    fn stripe(&self) -> usize {
        self.mem.stripe
    }
    fn era(&self) -> u64 {
        self.era
    }
    fn era_mut(&mut self) -> &mut u64 {
        &mut self.era
    }
    fn idle_since(&self) -> Option<u64> {
        self.idle_since
    }
    fn idle_since_mut(&mut self) -> &mut Option<u64> {
        &mut self.idle_since
    }
}

impl Inner {
    /// `cleanClearRegistry`: a clear no bucket from an earlier era can
    /// still be subject to is forgotten.
    fn clean_clear_registry(&mut self) {
        let oldest = self.eras().first().copied().unwrap_or(self.era);
        self.clear_ops = self.clear_ops.split_off(&(oldest + 1));
    }

    /// A cleared open bucket leaves the catalog.
    fn remove_cleared(&mut self, at: u64) {
        let c = self.cleared.remove(at);
        self.mem.bucket_closed(&c.mem);
        if c.active {
            if let Some(coll) = self.collections.get_mut(&c.uuid) {
                coll.stats.0[Stat::ActiveBuckets as usize] -= 1;
            }
            self.global.0[Stat::ActiveBuckets as usize] -= 1;
        }
        self.clean_clear_registry();
    }

    /// A cleared collection's archived bucket leaves `stripe`, if it holds
    /// one: whether it did.
    fn remove_cleared_archived(&mut self, stripe: usize) -> bool {
        let Some(n) = self.cleared_archived.get_mut(&stripe) else {
            return false;
        };
        *n -= 1;
        if *n == 0 {
            self.cleared_archived.remove(&stripe);
        }
        self.mem.archived_removed(stripe);
        self.clean_clear_registry();
        true
    }

    /// The eras that still hold a managed bucket (`bucketsPerEra`).
    fn eras(&self) -> std::collections::BTreeSet<u64> {
        self.collections
            .values()
            .flat_map(|c| c.open.eras().iter())
            .chain(self.cleared.eras().iter())
            .collect()
    }

    /// `memoryUsage`: the buckets' and stripes' account, and the bucket
    /// state registry's own maps. Each era beyond the first in
    /// `bucketsPerEra` is a map node (48 bytes), and each clear in
    /// `clearedSets` 96 (measured on mongod 8.2.11, Linux x86-64 and macOS
    /// arm64 alike: a second era +48, a drop's tracked clear +96).
    fn memory_usage(&self) -> i64 {
        let eras = self.eras().len().saturating_sub(1) as i64;
        self.mem.total() + 48 * eras + 96 * self.clear_ops.len() as i64
    }
}

/// The collection's entry, made (with its execution statistics) at its
/// first write (`getOrInitializeExecutionStats`).
fn coll_of<'a>(
    collections: &'a mut HashMap<Vec<u8>, Collection>,
    mem: &mut MemState,
    uuid: &[u8],
) -> &'a mut Collection {
    if !collections.contains_key(uuid) {
        mem.stats_added();
    }
    collections.entry(uuid.to_vec()).or_default()
}

/// A bucket leaves the open set.
fn close_open(coll: &mut Collection, mem: &mut MemState, at: u64) -> Bucket {
    let bucket = coll.open.remove(at);
    mem.bucket_closed(&bucket.mem);
    bucket
}

/// The server's bucket catalog (`GlobalBucketCatalog`).
pub struct BucketCatalog {
    inner: Mutex<Inner>,
    /// The bucket collections, by UUID, that have held a date a bucket `_id`
    /// cannot order ([`crate::ts_store::extended_range`]).
    extended: Mutex<HashSet<Vec<u8>>>,
}

impl Default for BucketCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl BucketCatalog {
    pub fn new() -> Self {
        let mut seed = [0u8; 8];
        seed.copy_from_slice(&secantus_core::oid::new().bytes()[4..12]);
        BucketCatalog {
            inner: Mutex::new(Inner {
                id_counter: u64::from_le_bytes(seed) ^ std::process::id() as u64,
                ..Inner::default()
            }),
            extended: Mutex::default(),
        }
    }

    pub(crate) fn is_extended(&self, uuid: &[u8]) -> bool {
        let set = self.extended.lock().unwrap_or_else(|p| p.into_inner());
        set.contains(uuid)
    }

    pub(crate) fn set_extended(&self, uuid: &[u8]) {
        let mut set = self.extended.lock().unwrap_or_else(|p| p.into_inner());
        set.insert(uuid.to_vec());
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Forget a collection's buckets (`bucket_catalog::drop` / `clear`).
    pub(crate) fn clear(&self, uuid: &[u8]) {
        let mut inner = self.lock();
        if let Some(c) = inner.collections.remove(uuid) {
            let active = c.stats.get(Stat::ActiveBuckets);
            inner.global.0[Stat::ActiveBuckets as usize] -= active;
            // `clearSetOfBuckets`: a new era, and the clear tracked. The
            // buckets stay where they are, in memory and managed, until
            // their stripe is next touched.
            inner.era += 1;
            let era = inner.era;
            inner.clear_ops.insert(era);
            for key in c.archived.series() {
                *inner
                    .cleared_archived
                    .entry(stripe_of(uuid, key))
                    .or_default() += 1;
            }
            for b in c.open.into_buckets() {
                inner.cleared.push(ClearedBucket::new(uuid, b, false));
            }
            inner.mem.stats_removed();
        }
    }

    /// Forget one bucket, written to other than through the catalog
    /// (`directWriteStart`: the bucket is cleared, and reopened from its
    /// document when it is next wanted).
    pub(crate) fn clear_bucket(&self, uuid: &[u8], id: &ObjectId) {
        let mut inner = self.lock();
        let Inner {
            collections,
            global,
            mem,
            cleared,
            era,
            ..
        } = &mut *inner;
        let Some(c) = collections.get_mut(uuid) else {
            return;
        };
        // `directWriteStart` moves the registry to a new era (tracking no
        // clear), and an open bucket stays in its stripe, in memory,
        // managed and counted, until its series is next written and the
        // write finds it cleared.
        *era += 1;
        let mut gone = 0i64;
        if let Some(at) = c.open.position(id) {
            let b = c.open.remove(at);
            cleared.push(ClearedBucket::new(uuid, b, true));
        }
        for slot in c.archived.slots_of(id) {
            c.archived.remove(uuid, &slot);
            mem.archived_removed(stripe_of(uuid, &slot.0));
            gone += 1;
        }
        c.stats.0[Stat::ActiveBuckets as usize] -= gone;
        global.0[Stat::ActiveBuckets as usize] -= gone;
    }

    /// `serverStatus`'s `bucketCatalog` section
    /// (`BucketCatalogServerStatus::generateSection`), `None` while no
    /// collection has a catalog entry, as on mongod before the first write
    /// and after the last written collection is dropped. `memoryUsage` is
    /// the account `bucket_memory` keeps of `mongod`'s tracked allocations.
    pub fn server_status(&self) -> Option<Document> {
        let inner = self.lock();
        if inner.collections.is_empty() {
            return None;
        }
        let active = inner.global.get(Stat::ActiveBuckets);
        let eras = inner.eras();
        // `numOpenBuckets` is the stripes' `openBucketsByKey` sizes: the
        // series that hold an open bucket, so a series' open bucket and
        // the one it is rolling over from count once.
        let live = |c: &Vec<u8>| {
            c.split_at_checked(16).is_some_and(|(uuid, series)| {
                inner
                    .collections
                    .get(uuid)
                    .is_some_and(|c| c.open.has_series(series))
            })
        };
        let open = (inner
            .collections
            .values()
            .map(|c| c.open.series_len())
            .sum::<usize>()
            + inner.cleared.series().filter(|s| !live(s)).count()) as i64;
        // `bucketsManaged`: every open bucket is in the state registry.
        let managed = (inner
            .collections
            .values()
            .map(|c| c.open.len())
            .sum::<usize>()
            + inner.cleared.len()) as i64;
        let number = |n: i64| {
            if n.unsigned_abs() < (1 << 30) {
                Bson::Int32(n as i32)
            } else {
                Bson::Int64(n)
            }
        };
        let mut out = Document::new();
        out.insert("numBuckets", number(active));
        out.insert("numOpenBuckets", number(open));
        // The stripes' idle lists (`markBucketIdle` after a commit,
        // `markBucketNotIdle` when a write considers the bucket).
        let idle = (inner
            .collections
            .values()
            .map(|c| c.open.idle_len())
            .sum::<usize>()
            + inner.cleared.idle_len()) as i64;
        out.insert("numIdleBuckets", number(idle));
        out.insert("numArchivedBuckets", number(active - open));
        out.insert("memoryUsage", number(inner.memory_usage()));
        inner.global.append_to(&mut out);
        // The bucket state registry (`BucketStateRegistry`).
        out.insert(
            "stateManagement",
            doc! {
                "bucketsManaged": number(managed),
                "currentEra": number(inner.era as i64),
                "erasWithRemainingBuckets": number(eras.len() as i64),
                "trackedClearOperations": number(inner.clear_ops.len() as i64),
            },
        );
        Some(out)
    }

    /// A collection's execution statistics, when it has any.
    pub(crate) fn collection_stats(&self, uuid: &[u8]) -> ExecutionStats {
        self.lock()
            .collections
            .get(uuid)
            .map(|c| c.stats.clone())
            .unwrap_or_default()
    }
}

/// A BSON value's size as an element value.
pub(crate) fn value_size(v: &Bson) -> i32 {
    crate::bsondoc::to_vec(&doc! {"": v.clone()})
        .map(|b| b.len() as i32 - 7)
        .unwrap_or(0)
}

/// `BSONElement::size()` for `name: v`.
fn element_size(name: &str, v: &Bson) -> i32 {
    2 + name.len() as i32 + value_size(v)
}

/// The `numDigits` of `bucket.cpp`: 0 for 0.
fn num_digits(mut n: u64) -> i32 {
    let mut d = 0;
    while n > 0 {
        n /= 10;
        d += 1;
    }
    d
}

/// `calculateBucketFieldsAndSizeChange`: `(verified, estimate, new field names)`.
fn size_change(bucket: &Bucket, doc: &Document, layout: &Layout) -> (i32, i32, Vec<String>) {
    let mut verified = 0;
    let mut estimate = 0;
    let mut new_fields = Vec::new();
    let digits = num_digits(bucket.count);
    for (name, v) in doc {
        if layout.meta.as_deref() == Some(name.as_str()) {
            // The meta value is kept once, at the top of the bucket.
            if bucket.size == 0 {
                verified += "meta".len() as i32 + 1 + value_size(v);
            }
            continue;
        }
        if !bucket.field_names.contains(name) {
            new_fields.push(name.clone());
            if !bucket.uncommitted_field_names.contains(name) {
                verified += EMPTY_OBJ_SIZE + name.len() as i32;
                verified += element_size(name, v) * 2;
            }
        }
        // The element under its position's name: the name's terminator
        // counts in `fieldNameSize`, not in the position.
        let size = element_size(name, v) - (name.len() as i32 + 1) + digits + 1;
        if size > LARGE_MEASUREMENT_THRESHOLD {
            estimate += size;
        }
    }
    (verified, estimate, new_fields)
}

/// `getCacheDerivedBucketMaxSize`: `(effective limit, derived limit)`.
fn cache_derived_max_size(cache_bytes: u64, active: i64) -> (i32, i32) {
    if active <= 0 {
        return (MAX_SIZE, i32::MAX);
    }
    let dynamic = cache_bytes / (2 * active as u64);
    let derived = (dynamic.min(i32::MAX as u64) as i32).max(MIN_SIZE);
    (MAX_SIZE.min(derived), derived)
}

/// Where a catalog decision reads the server's state.
struct Env<'a> {
    layout: &'a Layout,
    cache_bytes: u64,
    expiry: Expiry,
}

/// What the idle bucket expiry reads: the parameters
/// `timeseriesIdleBucketExpiryMemoryUsageThreshold` (a percentage of the
/// machine's memory up to 100, bytes above, the default when not positive)
/// and `timeseriesIdleBucketExpiryMaxCountPerAttempt`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Expiry {
    pub threshold: i64,
    pub max_count: i64,
}

impl Default for Expiry {
    fn default() -> Self {
        Expiry {
            threshold: 5,
            max_count: 3,
        }
    }
}

impl Expiry {
    /// `getTimeseriesIdleBucketExpiryMemoryUsageThresholdBytes`.
    fn bytes(&self) -> i64 {
        let value = if self.threshold <= 0 {
            5
        } else {
            self.threshold
        };
        if value <= 100 {
            // `getSystemMemSizeMB() * value * 10485`: about a percent.
            let given = secantus_core::process_memory::given();
            let given = given.map_or(i64::MAX, |bytes| (bytes >> 20) as i64);
            return crate::hostinfo::mem_size_mb().map_or(i64::MAX, |mb| {
                // Of what this process was given, if that is less.
                let mb = mb.min(given);
                mb.saturating_mul(value).saturating_mul(10485)
            });
        }
        value
    }
}

/// `determineRolloverReason`. Takes the measurement into the bucket's
/// schema when it fits, as `schemaIncompatible` does.
fn rollover_reason(
    bucket: &mut Bucket,
    doc: &Document,
    t: i64,
    sizes: (i32, i32),
    active: i64,
    env: &Env<'_>,
    stats: &mut StatsRef<'_>,
) -> Reason {
    if t - bucket.min_time >= env.layout.span_ms {
        return Reason::TimeForward;
    }
    if t < bucket.min_time {
        return Reason::TimeBackward;
    }
    if bucket.count == MAX_COUNT {
        return Reason::Count;
    }
    let (effective, derived) = cache_derived_max_size(env.cache_bytes, active);
    let absolute = LARGE_MEASUREMENTS_MAX_SIZE.min(derived);
    let total = sizes.0 + sizes.1;
    if bucket.size + total > effective {
        if bucket.count < MIN_COUNT {
            if bucket.size + total > absolute {
                return if absolute != LARGE_MEASUREMENTS_MAX_SIZE {
                    Reason::CachePressure
                } else {
                    Reason::Size
                };
            }
            if !bucket.kept_open_for_large {
                bucket.kept_open_for_large = true;
                stats.inc(Stat::KeptOpenDueToLargeMeasurements);
            }
        } else if effective == MAX_SIZE {
            return Reason::Size;
        } else {
            return Reason::CachePressure;
        }
    }
    // `schemaIncompatible`: the schema keeps what it took before a failure.
    bucket.mem.schema.update(doc, env.layout.meta.as_deref());
    let held = bucket.schema.clone();
    if !bucket.schema.take(doc, env.layout) {
        bucket.schema = held;
        return Reason::SchemaChange;
    }
    Reason::None
}

/// `updateRolloverStats`.
fn rollover_stats(stats: &mut StatsRef<'_>, reason: Reason) {
    match reason {
        Reason::TimeBackward => stats.inc(Stat::ArchivedDueToTimeBackward),
        Reason::Count => stats.inc(Stat::ClosedDueToCount),
        Reason::CachePressure => stats.inc(Stat::ClosedDueToCachePressure),
        Reason::Size => stats.inc(Stat::ClosedDueToSize),
        Reason::SchemaChange => stats.inc(Stat::ClosedDueToSchemaChange),
        Reason::TimeForward => stats.inc(Stat::ClosedDueToTimeForward),
        Reason::None => {}
    }
}

/// What one insert operation needs besides the catalog.
pub(crate) struct Target<'a> {
    pub storage: &'a dyn Storage,
    pub db: &'a str,
    /// The time-series collection's name.
    pub coll: &'a str,
    pub layout: &'a Layout,
    pub expiry: Expiry,
    /// Whether a reopened bucket is held to the bucket schema alone.
    pub lax: bool,
}

impl Target<'_> {
    fn buckets_ns(&self) -> String {
        format!("{}{}", crate::ts_buckets::BUCKETS_PREFIX, self.coll)
    }
}

/// A measurement's series key: its meta value, keys sorted, as bytes.
pub(crate) fn series_key(meta: Option<&Bson>) -> Vec<u8> {
    match meta {
        Some(m) => crate::bsondoc::to_vec(&doc! {"m": m.clone()}).unwrap_or_default(),
        None => Vec::new(),
    }
}

/// One measurement's outcome: `Err` is a write error for it.
pub(crate) type Outcome = Result<(), CommandError>;

/// One measurement to place: its index in the caller's batch, the document.
pub(crate) struct Measurement {
    pub index: usize,
    pub doc: Document,
}

/// Insert `batches` into the time-series collection: each batch is staged
/// whole (split by meta value, each part sorted by time), then its buckets
/// are written. The outcome of each measurement, by its index.
pub(crate) fn insert(
    catalog: &BucketCatalog,
    target: &Target<'_>,
    batches: Vec<Vec<Measurement>>,
) -> Result<HashMap<usize, Outcome>, CommandError> {
    let buckets_ns = target.buckets_ns();
    let uuid = target
        .storage
        .collection_uuid(target.db, &buckets_ns)
        .map_err(crate::util::command_error)?;
    let env = Env {
        layout: target.layout,
        cache_bytes: target.storage.storage_cache_bytes(),
        expiry: target.expiry,
    };
    let mut outcomes = HashMap::new();
    let rounding = env.layout.rounding_ms;
    let in_range = |m: &Measurement| {
        let start = env.layout.time_of(&m.doc).div_euclid(rounding) * (rounding / 1000);
        (0..=i64::from(i32::MAX)).contains(&start)
    };
    if !batches.iter().flatten().all(in_range) {
        catalog.set_extended(&uuid);
    }
    let mut inner = catalog.lock();
    for batch in batches {
        stage_and_commit(&mut inner, &uuid, target, &env, batch, &mut outcomes)?;
    }
    Ok(outcomes)
}

/// `buildBatchedInsertContexts`: the batch by series, in the order each
/// series first appears, each in time order.
fn by_series(batch: Vec<Measurement>, layout: &Layout) -> Vec<(Vec<u8>, Vec<Measurement>)> {
    let mut groups: Vec<(Vec<u8>, Vec<Measurement>)> = Vec::new();
    let mut group_of: HashMap<Vec<u8>, usize> = HashMap::new();
    for m in batch {
        let key = series_key(layout.meta_of(&m.doc).as_ref());
        match group_of.get(&key) {
            Some(&at) => groups[at].1.push(m),
            None => {
                group_of.insert(key.clone(), groups.len());
                groups.push((key, vec![m]));
            }
        }
    }
    for (_, g) in &mut groups {
        g.sort_by_key(|m| layout.time_of(&m.doc));
    }
    groups
}

/// The buckets one batch staged measurements in, each once, in that order.
#[derive(Default)]
struct Touched {
    in_order: Vec<ObjectId>,
    seen: HashSet<ObjectId>,
}

fn stage_and_commit(
    inner: &mut Inner,
    uuid: &[u8],
    target: &Target<'_>,
    env: &Env<'_>,
    batch: Vec<Measurement>,
    outcomes: &mut HashMap<usize, Outcome>,
) -> Result<(), CommandError> {
    let mut batch = batch;
    loop {
        let mut touched = Touched::default();
        for (key, group) in by_series(batch, target.layout) {
            stage_series(inner, uuid, target, env, &key, group, &mut touched)?;
        }
        // A bucket removed under its write (a TTL pass, a delete) is
        // aborted and its measurements staged again, into a bucket that
        // exists: mongod retries the write on its WriteConflict, and no
        // insert fails for it.
        let mut retry = Vec::new();
        for id in touched.in_order {
            commit(inner, uuid, target, env, &id, outcomes, &mut retry)?;
        }
        if retry.is_empty() {
            return Ok(());
        }
        batch = retry;
    }
}

/// `stageInsertBatch` for one series.
fn stage_series(
    inner: &mut Inner,
    uuid: &[u8],
    target: &Target<'_>,
    env: &Env<'_>,
    key: &[u8],
    group: Vec<Measurement>,
    touched: &mut Touched,
) -> Result<(), CommandError> {
    forget_changed(inner, uuid, target, key)?;
    let mut rest = group.into_iter().peekable();
    while let Some(first) = rest.peek() {
        let (at, opened_due_to_metadata) = eligible_bucket(inner, uuid, target, env, key, first)?;
        let Inner {
            collections,
            global,
            mem,
            ..
        } = inner;
        let coll = coll_of(collections, mem, uuid);
        let active = global.get(Stat::ActiveBuckets);
        let mut staged_any = false;
        while let Some(m) = rest.peek() {
            let mut stats = StatsRef {
                coll: &mut coll.stats,
                global,
            };
            let bucket = &mut coll.open[at];
            if !try_stage(bucket, m, active, env, &mut stats) {
                break;
            }
            let m = rest.next().expect("peeked");
            bucket.staged.push((m.index, m.doc));
            staged_any = true;
        }
        let bucket = &mut coll.open[at];
        bucket.opened_due_to_metadata = opened_due_to_metadata;
        if staged_any && touched.seen.insert(bucket.id) {
            touched.in_order.push(bucket.id);
        }
        bucket.refresh_mem(mem);
    }
    Ok(())
}

/// Forget the series' open buckets that are no longer stored as the
/// catalog last wrote them: deleted (a TTL pass, a delete) or written by
/// hand. mongod clears such a bucket when the write happens
/// (`directWriteStart`); a write here that does not pass through the
/// commands (the TTL monitor) is found by reading the bucket back.
fn forget_changed(
    inner: &mut Inner,
    uuid: &[u8],
    target: &Target<'_>,
    key: &[u8],
) -> Result<(), CommandError> {
    let buckets_ns = target.buckets_ns();
    let Inner {
        collections,
        global,
        mem,
        ..
    } = inner;
    let Some(coll) = collections.get_mut(uuid) else {
        return Ok(());
    };
    let ids: Vec<(ObjectId, u64)> = coll
        .open
        .of_series(key)
        .into_iter()
        .map(|at| &coll.open[at])
        .filter(|b| b.committed > 0 && b.count == b.committed)
        .map(|b| (b.id, b.committed))
        .collect();
    for (id, committed) in ids {
        let rows = target
            .storage
            .find(target.db, &buckets_ns, &doc! {"_id": id}, None, None)
            .map_err(crate::util::command_error)?;
        let stored = rows.first().and_then(|r| decode(r).ok()).and_then(|d| {
            d.get_document("control")
                .ok()
                .and_then(|c| c.get("count"))
                .and_then(crate::util::as_i64)
        });
        if stored == Some(committed as i64) {
            continue;
        }
        if let Some(at) = coll.open.position(&id) {
            close_open(coll, mem, at);
        }
        coll.stats.0[Stat::ActiveBuckets as usize] -= 1;
        global.0[Stat::ActiveBuckets as usize] -= 1;
    }
    Ok(())
}

/// `tryToInsertIntoBucketWithoutRollover`, with
/// `addMeasurementToBatchAndBucket`.
fn try_stage(
    bucket: &mut Bucket,
    m: &Measurement,
    active: i64,
    env: &Env<'_>,
    stats: &mut StatsRef<'_>,
) -> bool {
    let newly_opened = bucket.size == 0;
    let (verified, estimate, new_fields) = size_change(bucket, &m.doc, env.layout);
    let t = env.layout.time_of(&m.doc);
    if !newly_opened {
        let reason = rollover_reason(bucket, &m.doc, t, (verified, estimate), active, env, stats);
        if reason != Reason::None {
            bucket.rollover = reason;
            return false;
        }
    }
    for f in new_fields {
        bucket.new_field_names.insert(f.clone());
        bucket.uncommitted_field_names.insert(f);
    }
    bucket.count += 1;
    bucket.staged_estimate += estimate;
    bucket.size += verified + estimate;
    if newly_opened {
        bucket.schema.take(&m.doc, env.layout);
        bucket.mem.schema.update(&m.doc, env.layout.meta.as_deref());
    }
    true
}

/// `getEligibleBucket`: where the measurement goes, as an index into the
/// collection's open buckets, and whether its bucket was opened for its
/// meta value.
fn eligible_bucket(
    inner: &mut Inner,
    uuid: &[u8],
    target: &Target<'_>,
    env: &Env<'_>,
    key: &[u8],
    m: &Measurement,
) -> Result<(u64, bool), CommandError> {
    let t = env.layout.time_of(&m.doc);
    let mut allow_query = true;
    let mut opened_due_to_metadata = true;
    if let Some(at) = find_open_bucket(
        inner,
        uuid,
        env,
        key,
        m,
        t,
        &mut allow_query,
        &mut opened_due_to_metadata,
    ) {
        return Ok((at, opened_due_to_metadata));
    }
    if let Some(at) = reopen(
        inner,
        uuid,
        target,
        env,
        key,
        m,
        t,
        allow_query,
        &mut opened_due_to_metadata,
    )? {
        let Inner {
            collections,
            global,
            mem,
            ..
        } = &mut *inner;
        let coll = coll_of(collections, mem, uuid);
        let active = global.get(Stat::ActiveBuckets);
        let mut stats = StatsRef {
            coll: &mut coll.stats,
            global,
        };
        let bucket = &mut coll.open[at];
        let sizes = size_change(bucket, &m.doc, env.layout);
        let reason = rollover_reason(
            bucket,
            &m.doc,
            t,
            (sizes.0, sizes.1),
            active,
            env,
            &mut stats,
        );
        if reason == Reason::None {
            return Ok((at, opened_due_to_metadata));
        }
        bucket.rollover = reason;
    }
    let mut disallow = false;
    if let Some(at) = find_open_bucket(
        inner,
        uuid,
        env,
        key,
        m,
        t,
        &mut disallow,
        &mut opened_due_to_metadata,
    ) {
        return Ok((at, opened_due_to_metadata));
    }
    Ok((
        allocate(inner, uuid, env, key, m, t),
        opened_due_to_metadata,
    ))
}

/// `decideQueryBasedReopening`.
fn decide_query(reason: Reason, allow: &mut bool) {
    if reason != Reason::TimeBackward {
        *allow = false;
    }
}

/// `rollover`: act on a bucket's rollover reason now, if it has nothing
/// uncommitted; otherwise once its batch is written.
fn roll_over(
    coll: &mut Collection,
    global: &mut ExecutionStats,
    mem: &mut MemState,
    uuid: &[u8],
    at: u64,
    reason: Reason,
) -> bool {
    let bucket = &coll.open[at];
    if bucket.count != bucket.committed {
        coll.open[at].rollover = reason;
        return false;
    }
    let mut stats = StatsRef {
        coll: &mut coll.stats,
        global,
    };
    rollover_stats(&mut stats, reason);
    let bucket = close_open(coll, mem, at);
    if action(reason) == Action::Archive {
        let slot = (bucket.key.clone(), bucket.min_time);
        if coll.archived.insert(uuid, slot, bucket.id) {
            // Archived buckets stay active (`removeBucketWithoutStats`).
            mem.archived_added(bucket.mem.stripe);
            return true;
        }
    }
    // `closeOpenBucket`.
    coll.stats.0[Stat::ActiveBuckets as usize] -= 1;
    global.0[Stat::ActiveBuckets as usize] -= 1;
    true
}

/// `findOpenBucketForMeasurement` (with `findAndRolloverOpenBuckets`).
#[allow(clippy::too_many_arguments)]
fn find_open_bucket(
    inner: &mut Inner,
    uuid: &[u8],
    env: &Env<'_>,
    key: &[u8],
    m: &Measurement,
    t: i64,
    allow_query: &mut bool,
    opened_due_to_metadata: &mut bool,
) -> Option<u64> {
    // A bucket of this series a direct write cleared is found in
    // `openBucketsByKey` and leaves the catalog.
    for at in inner.cleared.of_series(&cleared_series(uuid, key)) {
        inner.remove_cleared(at);
    }
    let current_era = inner.era;
    let Inner {
        collections,
        global,
        mem,
        ..
    } = inner;
    let coll = coll_of(collections, mem, uuid);
    let mut none_bucket: Option<ObjectId> = None;
    let mut soft_closed: Vec<ObjectId> = Vec::new();
    let mut archived: Vec<ObjectId> = Vec::new();
    let ids: Vec<ObjectId> = coll
        .open
        .of_series(key)
        .into_iter()
        .map(|at| coll.open[at].id)
        .collect();
    for id in ids {
        *opened_due_to_metadata = false;
        let Some(at) = coll.open.position(&id) else {
            continue;
        };
        // `getBucketState`: a bucket from an earlier era no clear covers
        // moves to the current one.
        coll.open.set_era(at, current_era);
        let reason = coll.open[at].rollover;
        match action(reason) {
            Action::None => {
                none_bucket = Some(id);
                // `markBucketNotIdle`.
                coll.open.set_idle(at, None);
            }
            Action::HardClose => {
                roll_over(coll, global, mem, uuid, at, reason);
                decide_query(reason, allow_query);
            }
            Action::Archive | Action::SoftClose => {
                let min_time = coll.open[at].min_time;
                if t >= min_time && t - min_time < env.layout.span_ms {
                    if action(reason) == Action::Archive {
                        archived.push(id);
                    } else {
                        soft_closed.push(id);
                    }
                } else {
                    roll_over(coll, global, mem, uuid, at, reason);
                    decide_query(reason, allow_query);
                }
            }
        }
    }
    let count_of = |coll: &Collection, id: &ObjectId| {
        coll.open.position(id).map_or(0, |at| coll.open[at].count)
    };
    soft_closed.sort_by_key(|id| count_of(coll, id));
    archived.sort_by_key(|id| count_of(coll, id));
    let candidates = soft_closed.into_iter().chain(archived).chain(none_bucket);
    let active = global.get(Stat::ActiveBuckets);
    for id in candidates {
        let Some(at) = coll.open.position(&id) else {
            continue;
        };
        let mut stats = StatsRef {
            coll: &mut coll.stats,
            global,
        };
        let bucket = &mut coll.open[at];
        let sizes = size_change(bucket, &m.doc, env.layout);
        let reason = rollover_reason(
            bucket,
            &m.doc,
            t,
            (sizes.0, sizes.1),
            active,
            env,
            &mut stats,
        );
        bucket.refresh_mem(mem);
        if reason == Reason::None {
            return Some(at);
        }
        bucket.rollover = reason;
        decide_query(reason, allow_query);
    }
    None
}

/// `allocateBucket`.
fn allocate(
    inner: &mut Inner,
    uuid: &[u8],
    env: &Env<'_>,
    key: &[u8],
    m: &Measurement,
    t: i64,
) -> u64 {
    // `expireIdleBuckets`, before the bucket is made.
    expire_idle(inner, stripe_of(uuid, key), env.expiry);
    let era = inner.era;
    let rounding = env.layout.rounding_ms;
    let rounded = t.div_euclid(rounding) * rounding;
    inner.id_counter = inner.id_counter.wrapping_add(1);
    let mut bytes = [0u8; 12];
    bytes[..4].copy_from_slice(&(rounded.div_euclid(1000) as u32).to_be_bytes());
    bytes[4..].copy_from_slice(&inner.id_counter.to_be_bytes());
    let Inner {
        collections,
        global,
        mem,
        ..
    } = inner;
    let coll = coll_of(collections, mem, uuid);
    coll.stats.0[Stat::ActiveBuckets as usize] += 1;
    global.0[Stat::ActiveBuckets as usize] += 1;
    let meta = env.layout.meta_of(&m.doc);
    let mut bucket_mem = BucketMem::new(
        stripe_of(uuid, key),
        key.to_vec(),
        metadata_bytes(env.layout.meta.as_deref().unwrap_or(""), meta.as_ref()),
    );
    // `buildControlMinTimestampDoc`: the summary starts with the window's
    // start, under the time field.
    let mut control = Document::new();
    control.insert(
        env.layout.time.clone(),
        Bson::DateTime(bson::DateTime::from_millis(rounded)),
    );
    bucket_mem.minmax.update(&control, None);
    let at = coll.open.push(Bucket {
        id: ObjectId::from_bytes(bytes),
        key: key.to_vec(),
        meta,
        min_time: rounded,
        size: 0,
        count: 0,
        committed: 0,
        field_names: HashSet::new(),
        uncommitted_field_names: HashSet::new(),
        schema: Schema::default(),
        rollover: Reason::None,
        kept_open_for_large: false,
        sorted: true,
        columns: Vec::new(),
        column_at: HashMap::new(),
        column_bytes: 0,
        measurements_in_columns: 0,
        last_time: None,
        // The summaries take each field where the measurements first
        // have it (measured 8.2.11); `control.min.<time>` is then the
        // window's start.
        not_closed: None,
        min: Document::new(),
        max: Document::new(),
        staged: Vec::new(),
        staged_estimate: 0,
        new_field_names: HashSet::new(),
        opened_due_to_metadata: false,
        era,
        mem: bucket_mem,
        idle_since: None,
    });
    open_counted(coll, mem, at);
    at
}

/// `expireIdleBuckets`: while the catalog's memory is over the threshold and
/// fewer than `max_count + 1` buckets have expired, the stripe's oldest idle
/// bucket is archived (closed, when one with its key and window is already
/// archived), then its archived buckets closed, greatest key first.
fn expire_idle(inner: &mut Inner, stripe: usize, expiry: Expiry) {
    let limit = expiry.bytes();
    let mut expired = 0i64;
    while expired <= expiry.max_count && inner.memory_usage() > limit {
        let oldest = inner
            .collections
            .iter()
            .filter_map(|(u, c)| c.open.oldest_idle(stripe).map(|(since, at)| (since, u, at)))
            .min()
            .map(|(since, u, at)| (since, u.clone(), at));
        // A cleared collection's idle bucket is reached in the same list,
        // and leaves the catalog instead of being archived.
        if let Some((since, at)) = inner.cleared.oldest_idle(stripe) {
            if oldest.as_ref().is_none_or(|o| since < o.0) {
                inner.remove_cleared(at);
                expired += 1;
                continue;
            }
        }
        let Some((_, owner, at)) = oldest else {
            break;
        };
        let Inner {
            collections,
            global,
            mem,
            ..
        } = inner;
        let Some(coll) = collections.get_mut(&owner) else {
            break;
        };
        // `archiveBucket`: the bucket leaves the open set and stays active
        // as an archived one, or closes when its slot is taken.
        let bucket = close_open(coll, mem, at);
        let slot = (bucket.key.clone(), bucket.min_time);
        if coll.archived.insert(&owner, slot, bucket.id) {
            mem.archived_added(bucket.mem.stripe);
        } else {
            coll.stats.0[Stat::ActiveBuckets as usize] -= 1;
            global.0[Stat::ActiveBuckets as usize] -= 1;
        }
        let mut stats = StatsRef {
            coll: &mut coll.stats,
            global,
        };
        stats.inc(Stat::ArchivedDueToMemoryThreshold);
        expired += 1;
    }
    while expired <= expiry.max_count && inner.memory_usage() > limit {
        // A cleared collection's archived bucket closes first: its
        // collection's entries are gone.
        if inner.remove_cleared_archived(stripe) {
            expired += 1;
            continue;
        }
        let first = inner
            .collections
            .iter()
            .filter_map(|(u, c)| c.archived.first_to_close(stripe).map(|f| (u, f)))
            .max()
            .map(|(u, (_, slot))| (u.clone(), slot));
        let Some((owner, slot)) = first else {
            break;
        };
        let Inner {
            collections,
            global,
            mem,
            ..
        } = inner;
        let Some(coll) = collections.get_mut(&owner) else {
            break;
        };
        // `closeArchivedBucket`.
        if coll.archived.remove(&owner, &slot) {
            mem.archived_removed(stripe);
        }
        let mut stats = StatsRef {
            coll: &mut coll.stats,
            global,
        };
        stats.add(Stat::ActiveBuckets, -1);
        stats.inc(Stat::ClosedDueToMemoryThreshold);
        expired += 1;
    }
}

/// A bucket just pushed onto the open set joins the memory account.
fn open_counted(coll: &mut Collection, mem: &mut MemState, at: u64) {
    let bucket = &mut coll.open[at];
    bucket.refresh_mem(mem);
    mem.bucket_opened(&bucket.mem);
}

/// `potentiallyReopenBucket`: an archived bucket whose window holds `t`,
/// or the reopening query's first bucket. Its index among the open
/// buckets.
#[allow(clippy::too_many_arguments)]
fn reopen(
    inner: &mut Inner,
    uuid: &[u8],
    target: &Target<'_>,
    env: &Env<'_>,
    key: &[u8],
    m: &Measurement,
    t: i64,
    allow_query: bool,
    opened_due_to_metadata: &mut bool,
) -> Result<Option<u64>, CommandError> {
    let buckets_ns = target.buckets_ns();
    let span = env.layout.span_ms;
    let archived = {
        let coll = coll_of(&mut inner.collections, &mut inner.mem, uuid);
        coll.archived
            .last_before(key, t)
            .filter(|(start, _)| t - start < span)
            .map(|(_, id)| id)
    };
    let found = if let Some(id) = archived {
        let rows = target
            .storage
            .find(target.db, &buckets_ns, &doc! {"_id": id}, None, None)
            .map_err(crate::util::command_error)?;
        let doc = rows.first().map(|r| decode(r)).transpose()?;
        let Inner {
            collections,
            global,
            mem,
            ..
        } = &mut *inner;
        let coll = coll_of(collections, mem, uuid);
        let mut stats = StatsRef {
            coll: &mut coll.stats,
            global,
        };
        stats.inc(if doc.is_some() {
            Stat::Fetched
        } else {
            Stat::FetchesFailed
        });
        doc
    } else if allow_query {
        let doc = query_candidate(inner, target, env, m, t)?;
        let Inner {
            collections,
            global,
            mem,
            ..
        } = &mut *inner;
        let coll = coll_of(collections, mem, uuid);
        let mut stats = StatsRef {
            coll: &mut coll.stats,
            global,
        };
        stats.inc(if doc.is_some() {
            Stat::Queried
        } else {
            Stat::QueriesFailed
        });
        doc
    } else {
        None
    };
    let Some(found) = found else {
        return Ok(None);
    };
    *opened_due_to_metadata = false;
    check_version(&found, target)?;
    // An uncompressed bucket is first compressed where it is stored, whatever
    // becomes of it then, and mongod looks for a bucket again.
    let version = found
        .get_document("control")
        .ok()
        .and_then(|c| c.get("version"))
        .and_then(crate::util::as_i64);
    if version == Some(1) {
        let compressed = compress_bucket(&found, env.layout);
        if let (Some(doc), Some(id)) = (&compressed, found.get("_id")) {
            target
                .storage
                .update_matching(
                    target.db,
                    &buckets_ns,
                    &doc! {"_id": id.clone()},
                    doc,
                    false,
                    false,
                )
                .map_err(crate::util::command_error)?;
            return reopen(
                inner,
                uuid,
                target,
                env,
                key,
                m,
                t,
                allow_query,
                opened_due_to_metadata,
            );
        }
        let Inner {
            collections,
            global,
            mem,
            ..
        } = &mut *inner;
        let coll = coll_of(collections, mem, uuid);
        if let Some(Bson::ObjectId(id)) = found.get("_id") {
            coll.frozen.insert(*id);
        }
        StatsRef {
            coll: &mut coll.stats,
            global,
        }
        .inc(Stat::Frozen);
        return Ok(None);
    }
    let validator =
        crate::ts_buckets::validator_of(target.storage, target.lax, target.db, &buckets_ns);
    let mut bucket = {
        let Inner {
            collections,
            global,
            mem,
            ..
        } = &mut *inner;
        let coll = coll_of(collections, mem, uuid);
        let mut stats = StatsRef {
            coll: &mut coll.stats,
            global,
        };
        let Some(bucket) = rehydrate(
            &found,
            uuid,
            key,
            env.layout,
            validator.as_ref(),
            &mut coll.frozen,
            &mut stats,
        ) else {
            return Ok(None);
        };
        if coll.open.position(&bucket.id).is_some() {
            stats.inc(Stat::DuplicateReopened);
            return Ok(None);
        }
        bucket
    };
    // `loadBucketIntoCatalog` starts with `expireIdleBuckets`.
    expire_idle(inner, bucket.mem.stripe, env.expiry);
    bucket.era = inner.era;
    let Inner {
        collections,
        global,
        mem,
        ..
    } = &mut *inner;
    let coll = coll_of(collections, mem, uuid);
    let mut stats = StatsRef {
        coll: &mut coll.stats,
        global,
    };
    let slot = (key.to_vec(), bucket.min_time);
    if coll.archived.remove(uuid, &slot) {
        stats.add(Stat::ActiveBuckets, -1);
        mem.archived_removed(bucket.mem.stripe);
    }
    if let Some(at) = coll
        .open
        .of_series(key)
        .into_iter()
        .find(|at| coll.open[*at].rollover == Reason::None)
    {
        stats.inc(Stat::ClosedDueToReopening);
        if coll.open[at].count == coll.open[at].committed {
            close_open(coll, mem, at);
            coll.stats.0[Stat::ActiveBuckets as usize] -= 1;
            global.0[Stat::ActiveBuckets as usize] -= 1;
        } else {
            coll.open[at].rollover = Reason::TimeForward;
        }
    }
    let mut stats = StatsRef {
        coll: &mut coll.stats,
        global,
    };
    stats.inc(Stat::Reopened);
    stats.inc(Stat::ActiveBuckets);
    let at = coll.open.push(bucket);
    open_counted(coll, mem, at);
    Ok(Some(at))
}

fn decode(raw: &[u8]) -> Result<Document, CommandError> {
    secantus_core::bsondoc::from_bytes(raw)
        .map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))
}

/// `getIndexSupportingReopeningQuery`: a ready, non-partial index whose key
/// starts with `meta` (when there is a meta field) then
/// `control.min.<time>`.
fn reopening_index(target: &Target<'_>) -> Result<bool, CommandError> {
    let mut want: Vec<String> = Vec::new();
    if target.layout.meta.is_some() {
        want.push("meta".into());
    }
    want.push(format!("control.min.{}", target.layout.time));
    // The collection's indexes, keyed as they are on the buckets.
    let indexes = target
        .storage
        .list_indexes(target.db, target.coll)
        .map_err(crate::util::command_error)?;
    Ok(indexes.iter().any(|spec| {
        if spec
            .get_document("partialFilterExpression")
            .is_ok_and(|p| !p.is_empty())
        {
            return false;
        }
        let Ok(key) = spec.get_document("key") else {
            return false;
        };
        let key = crate::ts_buckets::bucket_key(key, target.layout);
        key.keys().take(want.len()).eq(want.iter()) && key.len() >= want.len()
    }))
}

/// `getQueryReopeningCandidate` + `reopenQueriedBucket`: the reopening
/// pipeline run with the supporting index's order.
fn query_candidate(
    inner: &mut Inner,
    target: &Target<'_>,
    env: &Env<'_>,
    m: &Measurement,
    t: i64,
) -> Result<Option<Document>, CommandError> {
    if !reopening_index(target)? {
        return Ok(None);
    }
    let layout = env.layout;
    let min_path = format!("control.min.{}", layout.time);
    let meta_filter = match layout.meta_of(&m.doc) {
        Some(meta) => doc! { "meta": meta },
        None => doc! { "meta": {"$exists": false} },
    };
    let filter = doc! { "$and": [
        { "$or": [ {"control.closed": {"$exists": false}}, {"control.closed": false} ] },
        { "$and": [
            { min_path.clone(): { "$lte": bson::DateTime::from_millis(t) } },
            { min_path.clone(): { "$gt": bson::DateTime::from_millis(t - layout.span_ms) } },
        ] },
        meta_filter,
        { format!("data.{}.{}", layout.time, MAX_COUNT - 1): { "$exists": false } },
    ] };
    let (max_size, _) =
        cache_derived_max_size(env.cache_bytes, inner.global.get(Stat::ActiveBuckets));
    let rows = target
        .storage
        .find(target.db, &target.buckets_ns(), &filter, None, None)
        .map_err(crate::util::command_error)?;
    let mut candidates: Vec<(Bson, Bson, Vec<u8>, Document)> = Vec::new();
    for raw in rows {
        if raw.len() as i64 >= i64::from(max_size) {
            continue;
        }
        let doc = decode(&raw)?;
        let min = doc
            .get_document("control")
            .ok()
            .and_then(|c| c.get_document("min").ok())
            .and_then(|c| c.get(&layout.time))
            .cloned()
            .unwrap_or(Bson::Null);
        let max = doc
            .get_document("control")
            .ok()
            .and_then(|c| c.get_document("max").ok())
            .and_then(|c| c.get(&layout.time))
            .cloned()
            .unwrap_or(Bson::Null);
        let id = match doc.get("_id") {
            Some(Bson::ObjectId(o)) => o.bytes().to_vec(),
            _ => Vec::new(),
        };
        candidates.push((min, max, id, doc));
    }
    // The index's order: the meta value is the same for all of them, then
    // the window's start, its end, and the record (the `_id`).
    candidates.sort_by(|a, b| {
        secantus_core::order::cmp(&a.0, &b.0)
            .then_with(|| secantus_core::order::cmp(&a.1, &b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    Ok(candidates.into_iter().next().map(|c| c.3))
}

/// A stored bucket's version is one there is a layout for, or the insert
/// that would reopen the bucket fails (measured 8.2.11, 2026-12-29).
fn check_version(bucket: &Document, target: &Target<'_>) -> Result<(), CommandError> {
    let version = bucket
        .get_document("control")
        .ok()
        .and_then(|c| c.get("version"));
    let known = match version {
        Some(Bson::Double(d)) => [1.0, 2.0, 3.0].contains(d),
        Some(v) => matches!(crate::util::as_i64(v), Some(1..=3)),
        None => false,
    };
    if known {
        return Ok(());
    }
    Err(CommandError::new(
        6540602,
        "Location6540602",
        format!(
            "time-series insert failed: {}.{} :: caused by :: Invalid bucket version",
            target.db, target.coll
        ),
    ))
}

/// `compressBucket`: the columns of an uncompressed bucket, its measurements
/// in the order of their times, or `None` when the columns do not line up.
fn compress_bucket(bucket: &Document, layout: &Layout) -> Option<Document> {
    let data = compress(bucket.get_document("data").ok()?, layout)?;
    let Some(Bson::Binary(times)) = data.get(&layout.time) else {
        return None;
    };
    let count = secantus_core::bsoncolumn::Values::new(&times.bytes)
        .ok()?
        .count();
    let mut control = bucket.get_document("control").ok()?.clone();
    control.insert("version", 2_i32);
    control.remove("count");
    control.insert("count", count as i32);
    let mut out = Document::new();
    for name in ["_id", "control"] {
        if let Some(v) = bucket.get(name) {
            out.insert(name, v.clone());
        }
    }
    out.insert("control", control);
    for (k, v) in bucket {
        if !matches!(k.as_str(), "_id" | "control" | "data") {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("data", data);
    Some(out)
}

/// The columns of [`compress_bucket`], the times first.
fn compress(data: &Document, layout: &Layout) -> Option<Document> {
    let rows = |v: &Bson| -> Option<Vec<(String, Bson)>> {
        match v {
            Bson::Document(d) => Some(d.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            Bson::Array(a) => Some(
                a.iter()
                    .enumerate()
                    .map(|(i, v)| (i.to_string(), v.clone()))
                    .collect(),
            ),
            _ => None,
        }
    };
    let times = rows(data.get(&layout.time)?)?;
    let mut order: Vec<usize> = (0..times.len()).collect();
    order.sort_by(|a, b| secantus_core::order::cmp(&times[*a].1, &times[*b].1));
    let mut out = Document::new();
    let columns = data
        .iter()
        .filter(|(name, _)| **name == layout.time)
        .chain(data.iter().filter(|(name, _)| **name != layout.time));
    for (name, column) in columns {
        let mut values = rows(column)?.into_iter().peekable();
        let by_row: Vec<Option<Bson>> = times
            .iter()
            .map(|(row, _)| values.next_if(|(k, _)| k == row).map(|(_, v)| v))
            .collect();
        if values.next().is_some() {
            return None;
        }
        let mut builder = ColumnBuilder::new();
        for i in &order {
            let element = by_row[*i].as_ref().map(element_bytes).transpose().ok()?;
            builder.append(
                element
                    .as_ref()
                    .map(|(ty, value)| Element { ty: *ty, value }),
            );
        }
        out.insert(
            name.clone(),
            Bson::Binary(Binary {
                subtype: BinarySubtype::Column,
                bytes: builder.finalize(),
            }),
        );
    }
    Some(out)
}

/// `rehydrateBucket`: the in-memory bucket of a stored bucket document, or
/// `None` when it cannot be reopened.
fn rehydrate(
    doc: &Document,
    uuid: &[u8],
    key: &[u8],
    layout: &Layout,
    validator: Option<&Document>,
    frozen: &mut HashSet<ObjectId>,
    stats: &mut StatsRef<'_>,
) -> Option<Bucket> {
    let Some(Bson::ObjectId(id)) = doc.get("_id") else {
        stats.inc(Stat::ReopenFailedMalformedId);
        return None;
    };
    let meta = layout.meta.as_ref().and_then(|_| doc.get("meta").cloned());
    if series_key(meta.as_ref()) != key {
        stats.inc(Stat::ReopenFailedHashCollision);
        return None;
    }
    if frozen.contains(id) {
        stats.inc(Stat::ReopenFailedMarkedFrozen);
        return None;
    }
    let bucket = rehydrate_checked(doc, *id, meta, uuid, key, layout, validator, stats);
    if bucket.is_none() {
        frozen.insert(*id);
        stats.inc(Stat::Frozen);
    }
    bucket
}

/// [`rehydrate`] past the checks that leave the bucket as it was: one that
/// fails from here on is not tried again.
#[allow(clippy::too_many_arguments)]
fn rehydrate_checked(
    doc: &Document,
    id: ObjectId,
    meta: Option<Bson>,
    uuid: &[u8],
    key: &[u8],
    layout: &Layout,
    validator: Option<&Document>,
    stats: &mut StatsRef<'_>,
) -> Option<Bucket> {
    if validator.is_some_and(|v| crate::crud::validation_failure(v, doc).is_some()) {
        stats.inc(Stat::ReopenFailedValidator);
        return None;
    }
    let control = doc.get_document("control").ok()?;
    if control.get_bool("closed").unwrap_or(false) {
        stats.inc(Stat::ReopenFailedMarkedClosed);
        return None;
    }
    let (Ok(min), Ok(max)) = (control.get_document("min"), control.get_document("max")) else {
        stats.inc(Stat::ReopenFailedMinMax);
        return None;
    };
    if min.is_empty() || max.is_empty() {
        stats.inc(Stat::ReopenFailedMinMax);
        return None;
    }
    let min_time = match min.get(&layout.time) {
        Some(Bson::DateTime(d)) => d.timestamp_millis(),
        _ => return None,
    };
    let mut schema = Schema::default();
    if !(schema.take_all(min) && schema.take_all(max)) {
        stats.inc(Stat::ReopenFailedSchema);
        return None;
    }
    let version = control.get("version").and_then(crate::util::as_i64);
    let data = doc.get_document("data").ok()?;
    let Some(Bson::Binary(time_column)) = data.get(&layout.time) else {
        stats.inc(Stat::ReopenFailedUncompressedTime);
        return None;
    };
    if time_column.subtype != BinarySubtype::Column {
        stats.inc(Stat::ReopenFailedUncompressedTime);
        return None;
    }
    let count = match secantus_core::bsoncolumn::Values::new(&time_column.bytes)
        .and_then(|mut v| v.try_fold(0u64, |n, v| v.map(|_| n + 1)))
    {
        Ok(count) if count > 0 => count,
        // A bucket of no measurements, which ends mongod's process.
        _ => {
            stats.inc(Stat::ReopenFailedCompression);
            return None;
        }
    };
    // `MeasurementMap::initBuilders`: each column's builder reopened from
    // its bytes, which is the same as appending every value again.
    let mut columns: Vec<(String, ColumnBuilder)> = Vec::new();
    let mut column_bytes = 0;
    let mut last_time = None;
    for (name, v) in data {
        let Bson::Binary(b) = v else {
            stats.inc(Stat::ReopenFailedCompression);
            return None;
        };
        if b.subtype != BinarySubtype::Column {
            stats.inc(Stat::ReopenFailedCompression);
            return None;
        }
        let mut builder = ColumnBuilder::new();
        let mut last = None;
        let mut len = 0_u64;
        let read = secantus_core::bsoncolumn::Values::new(&b.bytes).and_then(|mut values| {
            values.try_for_each(|value| {
                let value = value?;
                len += 1;
                builder.append(value.as_ref().map(|v| Element {
                    ty: v.ty,
                    value: &v.value,
                }));
                if value.is_some() {
                    last = value;
                }
                Ok(())
            })
        });
        if read.is_err() {
            stats.inc(Stat::ReopenFailedCompression);
            return None;
        }
        // mongod reopens the bucket, finds the columns do not line up when it
        // adds to them, and freezes it.
        if len != count {
            stats.inc(Stat::Reopened);
            stats.inc(Stat::ReopenFailedMarkedFrozen);
            return None;
        }
        if name == &layout.time {
            last_time = last.and_then(|v| {
                (v.ty == 0x09 && v.value.len() == 8)
                    .then(|| i64::from_le_bytes(v.value[..8].try_into().expect("8 bytes")))
            });
        }
        column_bytes += b.bytes.len() as i32;
        columns.push((name.clone(), builder));
    }
    let size = crate::bsondoc::to_vec(doc).map_or(0, |b| b.len() as i32);
    // `generateMinMaxFromBucketDoc` and `generateSchemaFromBucketDoc`: the
    // control document's min then max, the meta field not among them.
    let mut bucket_mem = BucketMem::new(
        stripe_of(uuid, key),
        key.to_vec(),
        metadata_bytes(layout.meta.as_deref().unwrap_or(""), meta.as_ref()),
    );
    bucket_mem.minmax.update(min, None);
    bucket_mem.minmax.update(max, None);
    bucket_mem.schema.update(min, None);
    bucket_mem.schema.update(max, None);
    Some(Bucket {
        id,
        key: key.to_vec(),
        meta,
        min_time,
        size,
        count,
        committed: count,
        field_names: data.keys().cloned().collect(),
        uncommitted_field_names: HashSet::new(),
        schema,
        rollover: Reason::None,
        kept_open_for_large: false,
        sorted: version != Some(i64::from(UNSORTED_VERSION)),
        column_at: columns
            .iter()
            .enumerate()
            .map(|(at, (name, _))| (name.clone(), at))
            .collect(),
        columns,
        column_bytes,
        measurements_in_columns: count,
        last_time,
        not_closed: control.contains_key("closed").then(|| {
            control.keys().position(|k| k == "closed") < control.keys().position(|k| k == "count")
        }),
        min: min.clone(),
        max: max.clone(),
        staged: Vec::new(),
        staged_estimate: 0,
        new_field_names: HashSet::new(),
        opened_due_to_metadata: false,
        era: 0,
        mem: bucket_mem,
        idle_since: None,
    })
}

/// A value as a column element.
fn element_bytes(v: &Bson) -> Result<(u8, Vec<u8>), CommandError> {
    let bytes = crate::bsondoc::to_vec(&doc! {"": v.clone()})
        .map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))?;
    Ok((bytes[4], bytes[6..bytes.len() - 1].to_vec()))
}

/// `MeasurementMap::insertOne`: each data field's value into its column
/// (a new column starts with a skip per earlier measurement), a skip into
/// the columns the measurement leaves out.
fn insert_one(bucket: &mut Bucket, doc: &Document, layout: &Layout) -> Result<(), CommandError> {
    let before = bucket.measurements_in_columns;
    let mut seen: HashSet<&str> = HashSet::new();
    for (name, v) in doc {
        if layout.meta.as_deref() == Some(name.as_str()) {
            continue;
        }
        if !seen.insert(name.as_str()) {
            return Err(CommandError::new(
                12602102,
                "Location12602102",
                "Measurements with duplicate field names cannot be stored in timeseries \
                 collections",
            ));
        }
        let (ty, value) = element_bytes(v)?;
        if ty == secantus_core::bsoncolumn::CODE_WITH_SCOPE {
            return Err(CommandError::new(
                364,
                "InvalidBSONColumn",
                secantus_core::bsoncolumn::NO_CODE_WITH_SCOPE,
            ));
        }
        let element = Some(Element { ty, value: &value });
        match bucket.column_at.get(name) {
            Some(&at) => bucket.columns[at].1.append(element),
            None => {
                let mut builder = ColumnBuilder::new();
                for _ in 0..before {
                    builder.skip();
                }
                builder.append(element);
                bucket.column_at.insert(name.clone(), bucket.columns.len());
                bucket.columns.push((name.clone(), builder));
            }
        }
    }
    for (name, builder) in &mut bucket.columns {
        if !seen.contains(name.as_str()) {
            builder.skip();
        }
    }
    bucket.measurements_in_columns += 1;
    Ok(())
}

/// `MinMax::update` for one measurement: each data field folded into the
/// running minimum and maximum, a field met for the first time going last.
fn update_min_max(bucket: &mut Bucket, doc: &Document, layout: &Layout) {
    for (name, v) in doc {
        if layout.meta.as_deref() == Some(name.as_str()) {
            continue;
        }
        for (acc, want_max) in [(&mut bucket.min, false), (&mut bucket.max, true)] {
            match acc.get_mut(name) {
                Some(slot) => {
                    let held = std::mem::replace(slot, Bson::Null);
                    *slot = fold(Some(held), v, want_max);
                }
                None => {
                    acc.insert(name.clone(), fold(None, v, want_max));
                }
            }
        }
    }
}

/// The bucket document the bucket's columns and summaries make.
fn bucket_document(bucket: &Bucket) -> Result<Document, CommandError> {
    let mut data = Document::new();
    for (name, builder) in &bucket.columns {
        data.insert(
            name.clone(),
            Bson::Binary(Binary {
                subtype: BinarySubtype::Column,
                bytes: builder.clone().finalize(),
            }),
        );
    }
    let version = if bucket.sorted {
        SORTED_VERSION
    } else {
        UNSORTED_VERSION
    };
    let mut control = doc! {
        "version": version,
        "min": bucket.min.clone(),
        "max": bucket.max.clone(),
    };
    if bucket.not_closed == Some(true) {
        control.insert("closed", false);
    }
    control.insert("count", bucket.measurements_in_columns as i32);
    if bucket.not_closed == Some(false) {
        control.insert("closed", false);
    }
    let mut doc = doc! {"_id": bucket.id, "control": control};
    if let Some(meta) = &bucket.meta {
        doc.insert("meta", meta.clone());
    }
    doc.insert("data", data);
    Ok(doc)
}

/// Write the measurements a bucket has staged: a new bucket is inserted,
/// one with measurements already stored is replaced (`mongod` sends the
/// difference; the document that results is this one). Then `finish`.
fn commit(
    inner: &mut Inner,
    uuid: &[u8],
    target: &Target<'_>,
    env: &Env<'_>,
    id: &ObjectId,
    outcomes: &mut HashMap<usize, Outcome>,
    retry: &mut Vec<Measurement>,
) -> Result<(), CommandError> {
    let layout = env.layout;
    let Inner {
        collections,
        global,
        mem,
        ..
    } = inner;
    let coll = coll_of(collections, mem, uuid);
    let Some(at) = coll.open.position(id) else {
        return Ok(());
    };
    let bucket = &mut coll.open[at];
    let staged = std::mem::take(&mut bucket.staged);
    if staged.is_empty() {
        return Ok(());
    }
    // `prepareWriteBatchForCommit`.
    let previously = bucket.committed;
    for f in std::mem::take(&mut bucket.new_field_names) {
        bucket.uncommitted_field_names.remove(&f);
        bucket.field_names.insert(f);
    }
    let mut converted_to_unsorted = false;
    if previously > 0 && bucket.sorted {
        let first = layout.time_of(&staged[0].1);
        if bucket.last_time.is_some_and(|last| first < last) {
            bucket.sorted = false;
            converted_to_unsorted = true;
        }
    }
    let mut failed: Option<CommandError> = None;
    for (_, d) in &staged {
        update_min_max(bucket, d, layout);
        bucket.mem.minmax.update(d, layout.meta.as_deref());
        if let Err(e) = insert_one(bucket, d, layout) {
            failed = Some(e);
            break;
        }
    }
    if let Some(slot) = bucket.min.get_mut(&layout.time) {
        *slot = Bson::DateTime(bson::DateTime::from_millis(bucket.min_time));
    }
    let written = match failed {
        Some(e) => Err(e),
        None => bucket_document(bucket).and_then(|doc| {
            let bytes = crate::bsondoc::to_vec(&doc)
                .map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))?;
            if bytes.len() > 16 * 1024 * 1024 {
                return Err(CommandError::new(
                    10334,
                    "BSONObjectTooLarge",
                    format!("BSONObj size: {} (0x{:X}) is invalid. Size must be between 0 and 16793600(16MB)", bytes.len(), bytes.len()),
                ));
            }
            let buckets_ns = target.buckets_ns();
            if previously == 0 {
                let (_, errors) = target
                    .storage
                    .insert(target.db, &buckets_ns, vec![bytes], true)
                    .map_err(crate::util::command_error)?;
                if let Some(e) = errors.first() {
                    return Err(write_error(e));
                }
            } else {
                let outcome = target
                    .storage
                    .update_matching(
                        target.db,
                        &buckets_ns,
                        &doc! {"_id": bucket.id},
                        &doc,
                        false,
                        false,
                    )
                    .map_err(crate::util::command_error)?;
                // Removed between the check above and this write.
                if outcome.matched == 0 {
                    return Err(CommandError::new(112, "WriteConflict", BUCKET_REMOVED));
                }
            }
            Ok(())
        }),
    };
    let mut stats = StatsRef {
        coll: &mut coll.stats,
        global,
    };
    match written {
        Ok(()) => {
            let bucket = &mut coll.open[at];
            let column_bytes: i32 = bucket
                .columns
                .iter()
                .map(|(_, b)| b.clone().finalize().len() as i32)
                .sum();
            // `finish`.
            bucket.size -= bucket.staged_estimate;
            bucket.size += column_bytes - bucket.column_bytes;
            bucket.column_bytes = column_bytes;
            bucket.staged_estimate = 0;
            bucket.committed += staged.len() as u64;
            bucket.last_time = staged.last().map(|(_, d)| layout.time_of(d));
            if converted_to_unsorted {
                stats.inc(Stat::ConvertedToUnsorted);
            }
            stats.inc(Stat::Commits);
            stats.inc(if previously == 0 {
                Stat::BucketInserts
            } else {
                Stat::BucketUpdates
            });
            if bucket.opened_due_to_metadata {
                stats.inc(Stat::OpenedDueToMetadata);
            }
            stats.add(Stat::MeasurementsCommitted, staged.len() as i64);
            for (index, _) in &staged {
                outcomes.insert(*index, Ok(()));
            }
            // `markBucketIdle`.
            let idle = (bucket.rollover == Reason::None && bucket.count == bucket.committed)
                .then(|| mem.next_idle());
            let reason = bucket.rollover;
            coll.open.set_idle(at, idle);
            coll.open[at].refresh_mem(mem);
            if action(reason) != Action::None {
                roll_over(coll, global, mem, uuid, at, reason);
            }
        }
        Err(e) => {
            // The write failed: the bucket leaves the catalog (`abort`), and
            // is reopened from what is stored when it is next wanted.
            close_open(coll, mem, at);
            coll.stats.0[Stat::ActiveBuckets as usize] -= 1;
            global.0[Stat::ActiveBuckets as usize] -= 1;
            if e.code == 112 && e.errmsg == BUCKET_REMOVED {
                retry.extend(
                    staged
                        .into_iter()
                        .map(|(index, doc)| Measurement { index, doc }),
                );
            } else {
                for (index, _) in &staged {
                    outcomes.insert(*index, Err(e.clone()));
                }
            }
        }
    }
    Ok(())
}

/// The bucket an update was writing no longer exists.
const BUCKET_REMOVED: &str = "the time-series bucket was removed while it was written";

/// A storage write error document as a command error.
fn write_error(e: &Document) -> CommandError {
    CommandError::new(
        e.get_i32("code").unwrap_or(8),
        "",
        e.get_str("errmsg")
            .unwrap_or("bucket write failed")
            .to_string(),
    )
}
