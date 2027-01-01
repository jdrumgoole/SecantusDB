//! `setParameter` — the runtime-settable half of the server parameters.
//!
//! [`get_parameter`](crate::serverinfo::get_parameter) reports the parameters
//! this server has; this module is what lets a client CHANGE the ones mongod
//! lets you change at runtime, and refuse the rest the way mongod refuses them.
//!
//! Every code and message below was measured against mongod 8.2.11 on
//! 2026-09-29 (a standalone and a single-node replica set answered identically):
//!
//! | request | answer |
//! | --- | --- |
//! | a settable parameter | `ok: 1` plus `was`, the PREVIOUS value |
//! | a parameter that exists but is startup-only | 20 `IllegalOperation` "not allowed to change [X] at runtime" |
//! | a name the server does not register | 72 `InvalidOptions` "attempted to set unrecognized parameter [X], use help:true to see options " |
//! | no parameter at all | 72 `InvalidOptions` "no option found to set, use help:true to see options " |
//! | a settable parameter, wrong type | 2 `BadValue` "Invalid value for X: ..." |
//! | any of the above outside `admin` | 13 `Unauthorized` "setParameter may only be run against the admin database." |
//!
//! **We deliberately do NOT register a parameter we do not honour**: a
//! name accepted and then ignored lets a client ask for a behaviour and
//! silently get none, which is the "half-implemented feature that silently
//! diverges" this project prefers an honest refusal to. A server that does
//! not register a name answers 72, and so do we. The
//! `ingressConnectionEstablishment*` family mongo-go-driver's
//! `TestConnectionPoolBackpressure` sets is registered because it is
//! honoured: it drives mongod's connection establishment rate limiter
//! (`admission::rate_limiter`).

use std::collections::BTreeMap;
use std::sync::Mutex;

use bson::{Bson, Document};

use crate::{CommandContext, CommandError, HandlerResult};

/// mongod's `transactionTooLargeForCacheThreshold` (see [`SETTABLE`]).
pub const TXN_TOO_LARGE_THRESHOLD: &str = "transactionTooLargeForCacheThreshold";

/// Trailing space included — mongod emits one, and a driver that compares the
/// message verbatim sees it.
const HELP_SUFFIX: &str = ", use help:true to see options ";

/// MongoDB's *generic command arguments* — the envelope every command may
/// carry — which are NOT parameter names.
///
/// Filtering only `$`-prefixed keys is not enough, and the gap is not
/// theoretical: `pymongo` attaches an `lsid` to every command it sends, so
/// `{setParameter: 1, logLevel: 0}` arrived as three keys and the handler
/// rejected the whole call with "unrecognized parameter [lsid]". Every real
/// driver call would have failed while a unit test built from a bare document
/// passed. Found by the differential probe on 2026-09-29.
const GENERIC_ARGS: &[&str] = &[
    "lsid",
    "txnNumber",
    "autocommit",
    "startTransaction",
    "stmtId",
    "readConcern",
    "writeConcern",
    "maxTimeMS",
    "comment",
    "apiVersion",
    "apiStrict",
    "apiDeprecationErrors",
];

/// Whether `key` is envelope rather than a parameter the client wants to set.
pub(crate) fn is_generic_arg(key: &str) -> bool {
    key.starts_with('$') || GENERIC_ARGS.contains(&key)
}

/// Parameters a client may change at runtime, with the type each accepts.
///
/// Keep this in lockstep with `serverinfo::parameters`: a name that is
/// settable here must be reported there, or `getParameter` will not show the
/// value a client just set.
///
/// The two kinds behave very differently, and both were measured rather than
/// assumed (8.2.11, 2026-09-29) because the obvious guess is wrong for each:
///
///   * `LogLevel` COERCES any number or bool, truncating toward zero
///     (`1.9` -> `1`, `-0.5` -> `0`, `true` -> `1`) and CLAMPING the top end
///     (`6` and `99` both store `5`). It rejects only string / array /
///     document / null. A negative that does not truncate to zero (`-1`) is
///     rejected rather than clamped.
///   * `Bool` accepts **every** BSON type and stores its truthiness. `null`,
///     `0`, `0.0` and `false` are false; an EMPTY STRING, an array and a
///     document are all true.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    /// mongod's `logLevel`: a clamped 0..=5 integer with wide coercion.
    LogLevel,
    /// A boolean parameter, which mongod coerces from any BSON value.
    Bool,
    /// A whole number of seconds greater than zero (`ttlMonitorSleepSecs`).
    PositiveInt,
    /// Any 64-bit whole number (`cursorTimeoutMillis`): a bool or a number,
    /// truncated toward zero.
    Int64,
    /// A 32-bit whole number of at least the given value
    /// (`transactionLifetimeLimitSeconds` 1, the SCRAM iteration counts 5000).
    Int32AtLeast(i32),
    /// A 32-bit whole number between the two, both included
    /// (`dbCheckMaxRunsOnQueue`, 1 to 100).
    Int32Between(i32, i32),
    /// A number greater than zero, stored as a double
    /// (`ingressConnectionEstablishmentBurstCapacitySecs`). Any number type is
    /// taken; a bool, a string or null is not (mongod 8.2.11).
    DoubleAboveZero,
    /// A whole number greater than the given value; `true` for a 32-bit
    /// one (the aggregation memory budgets: 0, RM-211).
    IntAbove(i64, bool),
    /// A 64-bit whole number of at least the given value
    /// (`internalLookupStageIntermediateDocumentMaxSizeBytes`, 16793600).
    Int64AtLeast(i64),
    /// A 64-bit whole number between the two, both included
    /// (`batchedDeletesTargetStagedDocBytes`, 0 to 2147483647).
    Int64Between(i64, i64),
    /// `maxIndexBuildMemoryUsageMegabytes`: any number, stored as a double,
    /// greater than zero and at least 50 (mongod 8.2.11, 2026-10-26: 0 and
    /// -1 are "must be a positive value", 1 and 49 "Must be above minimum
    /// of 50 MB", a fraction is kept).
    BuildMemoryMegabytes,
    /// One of execution admission control's parameters, coerced and
    /// validated as mongod does each (`admission::execution`, RM-355).
    Execution,
    /// A memory size as a string (`internalQueryStatsCacheSize`): `"1%"`,
    /// `"64MB"`, ... A value of any other type is refused as one that does
    /// not coerce; a string that does not parse is 6007012.
    MemorySize,
    /// A number from 0 to 1, stored as a double
    /// (`internalQueryStatsSampleRate`).
    UnitInterval,
    /// A CIDR range list, `{ranges: [string]}` (`admission::cidr`):
    /// stored with each range in mongod's canonical form, refused with the
    /// IDL parser's codes.
    CidrRangeList,
    /// A string from a fixed list (`buildInfoAuthMode`). A number is
    /// refused as an enumeration value it does not name, any other type as
    /// unsupported (mongod 8.2.11, 2026-12-06).
    Enum(&'static [&'static str]),
}

/// How much of one attribute a log line shows, in KB: mongod's
/// `maxLogSizeKB`.
pub(crate) const MAX_LOG_SIZE_KB: &str = "maxLogSizeKB";
/// Whether `buildInfo` answers before a login (`--auth`): mongod's
/// `buildInfoAuthMode`, `requiresAuth` by default.
pub(crate) const BUILD_INFO_AUTH_MODE: &str = "buildInfoAuthMode";
/// The values `buildInfoAuthMode` takes on mongod 8.2.11.
const BUILD_INFO_AUTH_MODES: &[&str] = &["requiresAuth", "allowedPreAuth"];

/// `(name, kind)` for every runtime-settable parameter.
const SETTABLE: &[(&str, ParamKind)] = &[
    ("logLevel", ParamKind::LogLevel),
    // How much of an attribute a log line shows (`crate::logbuf`), read for
    // every line, so it is also kept in an atomic beside the stored value.
    (MAX_LOG_SIZE_KB, ParamKind::Int32AtLeast(0)),
    // Read by the `--auth` gate for every `buildInfo` before a login.
    (BUILD_INFO_AUTH_MODE, ParamKind::Enum(BUILD_INFO_AUTH_MODES)),
    // mongod's FTDC sampling (`crate::ftdc`), read by the collector on
    // every wake: the switch, and the period of at least 100 ms.
    ("diagnosticDataCollectionEnabled", ParamKind::Bool),
    (
        "diagnosticDataCollectionPeriodMillis",
        ParamKind::Int32AtLeast(100),
    ),
    // The FTDC archive's limits (`crate::ftdc_file`, RM-417), read at every
    // sample, with mongod 8.2.11's minimums. Its directory is fixed once
    // set: a change is 220 (`ftdc_path_refusal`).
    ("diagnosticDataCollectionDirectoryPath", ParamKind::Bool),
    (
        "diagnosticDataCollectionDirectorySizeMB",
        ParamKind::Int32AtLeast(10),
    ),
    (
        "diagnosticDataCollectionFileSizeMB",
        ParamKind::Int32AtLeast(1),
    ),
    (
        "diagnosticDataCollectionSamplesPerChunk",
        ParamKind::Int32AtLeast(2),
    ),
    (
        "diagnosticDataCollectionSamplesPerInterimUpdate",
        ParamKind::Int32AtLeast(2),
    ),
    // The FTDC switches that add to the sample (`crate::ftdc`, RM-690):
    // latency histograms in its `serverStatus`, and tcmalloc's verbose
    // section (which this server, like macOS mongod, has none of).
    (
        "diagnosticDataCollectionEnableLatencyHistograms",
        ParamKind::Bool,
    ),
    ("diagnosticDataCollectionVerboseTCMalloc", ParamKind::Bool),
    // Discard an accepted connection whose client has left
    // (`crate::accepted`, RM-690).
    (crate::accepted::PARAMETER, ParamKind::Bool),
    // How many samples apart FTDC captures its periodic metadata (RM-690).
    (
        "diagnosticDataCollectionMetadataCaptureFrequency",
        ParamKind::Int32AtLeast(1),
    ),
    // Refuse a query the planner would answer with a collection scan
    // (`crate::notablescan`); read on every query, so it is also kept in an
    // atomic beside the stored value.
    ("notablescan", ParamKind::Bool),
    // `dbCheck`'s throttle, how many of its batches pass between two
    // health-log records, and how many runs its queue holds (RM-688).
    ("maxDbCheckMBperSec", ParamKind::Int32AtLeast(0)),
    (
        "dbCheckHealthLogEveryNBatches",
        ParamKind::Int32Between(1, 10_000),
    ),
    ("dbCheckMaxRunsOnQueue", ParamKind::Int32Between(1, 100)),
    // How many keys an `extraIndexKeysCheck` reads on one snapshot, and how
    // many that are the same.
    (
        "dbCheckMaxTotalIndexKeysPerSnapshot",
        ParamKind::IntAbove(0, true),
    ),
    (
        "dbCheckMaxConsecutiveIdenticalIndexKeysPerSnapshot",
        ParamKind::IntAbove(0, true),
    ),
    ("quiet", ParamKind::Bool),
    // Read by every write of a bucket by hand (`ts_buckets::write_validator`).
    (crate::ts_buckets::LAX_VALIDATOR, ParamKind::Bool),
    // The time-series bucket catalog's idle bucket expiry reads this on every
    // insert (`ts_insert::Expiry`): a percentage of memory up to 100,
    // bytes above, a long mongod coerces from a number or a bool.
    (
        "timeseriesIdleBucketExpiryMemoryUsageThreshold",
        ParamKind::Int64,
    ),
    // How many queries a second the query stats store records (RM-215):
    // 0 none, -1 every one. Applied to the store as it changes.
    ("internalQueryStatsRateLimit", ParamKind::Int32AtLeast(-1)),
    // The query stats store's budget, whose change evicts down to it, and
    // the fraction of queries it samples, which takes over from the rate
    // limit while above 0 (RM-532).
    ("internalQueryStatsCacheSize", ParamKind::MemorySize),
    ("internalQueryStatsSampleRate", ParamKind::UnitInterval),
    // The share of the cache's dirty bytes a transaction rolled back under
    // cache pressure must hold to be TransactionTooLargeForCache rather than
    // a WriteConflict (mongod 8.2.11: 0 to 1, default 0.75, 1 turns it off).
    // Reaches the storage layer, which decides it.
    (TXN_TOO_LARGE_THRESHOLD, ParamKind::UnitInterval),
    // The TTL monitor, which these reach in the storage layer as well as
    // being stored here: a test sets the sleep to 1 to see a document expire
    // without waiting a minute.
    ("ttlMonitorEnabled", ParamKind::Bool),
    ("ttlMonitorSleepSecs", ParamKind::PositiveInt),
    // Whether the primary's noop writer writes (RM-700); its interval is
    // startup only.
    (WRITE_PERIODIC_NOOPS, ParamKind::Bool),
    // The two registries' limits: `cursorTimeoutMillis` for an idle cursor,
    // `transactionLifetimeLimitSeconds` for an idle transaction. Each is
    // changed in the registry as well as stored here.
    ("cursorTimeoutMillis", ParamKind::Int64),
    (
        "transactionLifetimeLimitSeconds",
        ParamKind::Int32AtLeast(1),
    ),
    // The iteration counts `createUser` / `updateUser` write into the
    // credentials they build from then on (`auth::scram_credentials`); a
    // credential already stored keeps its own count. mongod 8.2.11 takes
    // either at 5000 or more (measured 2026-10-20).
    // How long a transaction's statement waits for a lock before it fails
    // with LockTimeout (`session::statement`); -1 is no limit. mongod
    // 8.2.11 takes any whole number, a fraction truncated.
    (
        "maxTransactionLockRequestTimeoutMillis",
        ParamKind::Int32AtLeast(i32::MIN),
    ),
    ("scramIterationCount", ParamKind::Int32AtLeast(5000)),
    ("scramSHA256IterationCount", ParamKind::Int32AtLeast(5000)),
    // mongod's connection-establishment rate limiter, honoured by
    // `IngressLimiter::admit` for every connection the server accepts.
    (
        "ingressConnectionEstablishmentRateLimiterEnabled",
        ParamKind::Bool,
    ),
    (
        "ingressConnectionEstablishmentRatePerSec",
        ParamKind::Int32AtLeast(1),
    ),
    (
        "ingressConnectionEstablishmentBurstCapacitySecs",
        ParamKind::DoubleAboveZero,
    ),
    (
        "ingressConnectionEstablishmentMaxQueueDepth",
        ParamKind::Int32AtLeast(0),
    ),
    // The clients the limiter exempts (`admission::cidr`, RM-550).
    (
        "ingressConnectionEstablishmentRateLimiterBypass",
        ParamKind::CidrRangeList,
    ),
    // mongod's execution admission control (`admission::execution`),
    // applied to its pools and monitor as they change (RM-355).
    (
        "storageEngineConcurrentReadTransactions",
        ParamKind::Execution,
    ),
    (
        "storageEngineConcurrentWriteTransactions",
        ParamKind::Execution,
    ),
    ("storageEngineReadMaxQueueDepth", ParamKind::Execution),
    ("storageEngineWriteMaxQueueDepth", ParamKind::Execution),
    (
        "throughputProbingConcurrencyMovingAverageWeight",
        ParamKind::Execution,
    ),
    ("throughputProbingMaxConcurrency", ParamKind::Execution),
    ("throughputProbingReadWriteRatio", ParamKind::Execution),
    (
        "throughputProbingStallDetectionTimeoutMs",
        ParamKind::Execution,
    ),
    ("throughputProbingStepMultiple", ParamKind::Execution),
    ("wiredTigerConcurrentReadTransactions", ParamKind::Execution),
    (
        "wiredTigerConcurrentWriteTransactions",
        ParamKind::Execution,
    ),
    // mongod's ingress admission control (`admission::ingress`), applied
    // to the controller as they change (RM-355).
    ("ingressAdmissionControlEnabled", ParamKind::Bool),
    (
        "ingressAdmissionControllerTicketPoolSize",
        ParamKind::Int32AtLeast(0),
    ),
    (
        "ingressAdmissionControllerMaxQueueDepth",
        ParamKind::Int32AtLeast(0),
    ),
    // The aggregation memory budgets (`secantus_core::memlimit::Budgets`),
    // each read by every `aggregate` (RM-211). Types and bounds measured
    // on mongod 8.2.11, 2026-10-26: `internalQueryMaxPushBytes` is an int,
    // the rest longs; the `$lookup` result is at least 16793600 bytes.
    (
        "internalDocumentSourceBucketAutoMaxMemoryBytes",
        ParamKind::IntAbove(0, false),
    ),
    (
        "internalDocumentSourceGroupMaxMemoryBytes",
        ParamKind::IntAbove(0, false),
    ),
    (
        "internalDocumentSourceSetWindowFieldsMaxMemoryBytes",
        ParamKind::IntAbove(0, false),
    ),
    (
        "internalLookupStageIntermediateDocumentMaxSizeBytes",
        ParamKind::Int64AtLeast(16_793_600),
    ),
    (
        "internalQueryFacetMaxOutputDocSizeBytes",
        ParamKind::IntAbove(0, false),
    ),
    (
        "internalQueryMaxAddToSetBytes",
        ParamKind::IntAbove(0, false),
    ),
    // Past it a new plan cache entry keeps no debug information (bounds and
    // default measured on 8.2.12, 2026-12-30).
    (PLAN_CACHE_DEBUG_BYTES, ParamKind::Int64AtLeast(0)),
    (PLAN_CACHE_ENTRIES, ParamKind::Int32AtLeast(0)),
    (
        "internalQueryMaxConcatArraysBytes",
        ParamKind::IntAbove(0, false),
    ),
    (
        "internalQueryMaxBlockingSortMemoryUsageBytes",
        ParamKind::Int32AtLeast(0),
    ),
    ("internalQueryMaxPushBytes", ParamKind::IntAbove(0, true)),
    (
        "internalDocumentSourceGraphLookupMaxMemoryBytes",
        ParamKind::IntAbove(0, false),
    ),
    (
        "internalGraphLookupStageIntermediateDocumentMaxSizeBytes",
        ParamKind::Int64AtLeast(16_793_600),
    ),
    // What a stage must find free on the disk to spill to it, 0 for none
    // (measured 8.2.11, 2026-12-29).
    (
        "internalQuerySpillingMinAvailableDiskSpaceBytes",
        ParamKind::Int64AtLeast(0),
    ),
    // `$firstN`, `$topN` and their kin: an int, and settable at startup and
    // at runtime (mongod 8.2.12, 2026-12-29).
    (
        "internalQueryTopNAccumulatorBytes",
        ParamKind::IntAbove(0, true),
    ),
    // The SBE `$group`'s budget, settable at runtime and at startup on
    // mongod 8.2.11 (measured 2026-11-18, RM-612).
    (
        "internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill",
        ParamKind::IntAbove(0, false),
    ),
    // What ends a batch of a batched delete, 0 for no limit, read by each
    // delete as it starts (RM-896; bounds measured on 8.2.11, 2026-11-30).
    (BATCH_TIME_MS, ParamKind::Int64AtLeast(0)),
    // Off, a deleteMany deletes and logs each document alone (RM-914).
    (BATCH_USER_DELETES, ParamKind::Bool),
    (BATCH_DOCS, ParamKind::Int64AtLeast(0)),
    (
        STAGED_DOC_BYTES,
        ParamKind::Int64Between(0, i32::MAX as i64),
    ),
    // How long a plan executor runs between yields, each its interrupt
    // check (`secantus_core::deadline::check`, RM-360).
    (YIELD_PERIOD_MS, ParamKind::Int32AtLeast(0)),
    // How many `work()` calls of a plan executor pass between its yields
    // (`ElapsedTracker`'s hits between marks, RM-355); any int, a negative
    // one leaves the period alone to decide.
    (YIELD_ITERATIONS, ParamKind::Int32AtLeast(i32::MIN)),
    // An index build's sorters keep at most this much in memory before
    // spilling to `<dbpath>/_tmp` (RM-187), read by every build.
    (
        "maxIndexBuildMemoryUsageMegabytes",
        ParamKind::BuildMemoryMegabytes,
    ),
    (
        "internalQueryMaxSetUnionBytes",
        ParamKind::IntAbove(0, false),
    ),
];

/// The batched delete's targets (`storage::BatchedDeleteTargets`).
const BATCH_USER_DELETES: &str = "batchUserMultiDeletes";
const BATCH_TIME_MS: &str = "batchedDeletesTargetBatchTimeMS";
const BATCH_DOCS: &str = "batchedDeletesTargetBatchDocs";
const STAGED_DOC_BYTES: &str = "batchedDeletesTargetStagedDocBytes";

/// The size of the plan caches past which a new entry keeps no debug
/// information (`explain::plan_cache`).
const PLAN_CACHE_DEBUG_BYTES: &str = "internalQueryCacheMaxSizeBytesBeforeStripDebugInfo";
/// How many entries the plan cache keeps for one collection.
const PLAN_CACHE_ENTRIES: &str = "internalQueryCacheMaxEntriesPerCollection";

/// mongod's highest log level; `setParameter` clamps rather than refusing.
const MAX_LOG_LEVEL: i32 = 5;

/// When a session was last used, and whose it is (the SHA-256 of
/// `user@db`).
pub type SessionUse = bson::DateTime;

/// Server-wide store for the settable parameters' current values.
///
/// Only holds the ones that have been CHANGED; an unset parameter reads its
/// default from `known_params`, so the two cannot drift apart by construction.
#[derive(Default)]
pub struct ServerParams {
    values: Mutex<BTreeMap<String, Bson>>,
    /// Sticky: a user has existed on this server since it started. mongod closes
    /// its localhost exception for the life of the PROCESS once any user
    /// exists -- deleting every user does not reopen it until a restart
    /// (measured 8.2.11, 2026-09-30).
    users_seen: std::sync::atomic::AtomicBool,
    /// How many times a parameter was set, and whoever waits for the next.
    changes: Changes,
    /// Bumped by every user and role command, so that a connection's cached
    /// effective privileges (`rbac::effective`) are recomputed after one.
    user_cache_generation: std::sync::atomic::AtomicU64,
    /// The sessions commands have come in since the logical session cache
    /// last refreshed, each with when it was last used and whose it is (the
    /// SHA-256 of `user@db`, `session::user_digest`): mongod's active
    /// sessions, what `$listLocalSessions` lists. A refresh writes them to
    /// `config.system.sessions` and starts the set again
    /// (`logical_sessions::refresh`).
    sessions: Mutex<BTreeMap<Vec<u8>, SessionUse>>,
    /// The logical session cache's ended sessions and job statistics.
    logical_sessions: crate::logical_sessions::LogicalSessionCache,
    /// The `config.settings` read/write-concern defaults document, read once
    /// and kept so a write need not look it up (`crate::rwconcern`). The
    /// outer `None` is "not read yet"; the inner one is "no document".
    rw_defaults: Mutex<Option<Option<Document>>>,
    /// When `getDefaultRWConcern` last read them and found none.
    rw_defaults_loaded: Mutex<Option<bson::DateTime>>,
    /// `notablescan`, read by every query: kept here as well as in `values`
    /// so the read takes no lock.
    notablescan: std::sync::atomic::AtomicBool,
    /// The feature compatibility version, once read from
    /// `admin.system.version` (`cluster_admin::current_fcv`) or set.
    fcv: Mutex<Option<String>>,
    /// mongod's connection establishment rate limiter
    /// (`admit_connection`, RM-355).
    establishment: crate::admission::rate_limiter::SessionEstablishmentRateLimiter,
    /// The accepted connections discarded because their client had left
    /// (`crate::accepted`, RM-690).
    conns_discarded: std::sync::atomic::AtomicI64,
    /// The TCP listener's backlog depth when its last accept started
    /// (`crate::accepted::backlog_depth`, RM-690).
    backlog_depth: std::sync::atomic::AtomicI32,
    /// The Unix socket's path, while the server listens on one.
    unix_socket: std::sync::OnceLock<String>,
    /// mongod's ingress admission control, which every command passes
    /// through (RM-355).
    ingress_admission: crate::admission::ingress::IngressAdmissionController,
    /// mongod's execution admission control, once the server starts it.
    execution: std::sync::OnceLock<std::sync::Arc<crate::admission::execution::ExecutionControl>>,
    /// mongod's query stats store, which `$queryStats` lists (RM-215).
    query_stats: std::sync::Arc<crate::query_stats::QueryStatsStore>,
    /// The `dbCheck` runs in progress, and the queue they wait in.
    db_checks: std::sync::Arc<crate::db_check::DbCheckRuns>,
}

/// See [`ServerParams::changes`].
#[derive(Default)]
struct Changes {
    count: Mutex<u64>,
    more: std::sync::Condvar,
}

impl Changes {
    fn note(&self) {
        *self.count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.more.notify_all();
    }
}

impl ServerParams {
    pub fn new() -> Self {
        Self::default()
    }

    /// The server's `dbCheck` runs (RM-688).
    pub fn db_checks(&self) -> &std::sync::Arc<crate::db_check::DbCheckRuns> {
        &self.db_checks
    }

    /// The server's query stats store (RM-215).
    pub fn query_stats(&self) -> &std::sync::Arc<crate::query_stats::QueryStatsStore> {
        &self.query_stats
    }

    /// A user or role changed: every connection recomputes its privileges
    /// on its next command (mongod's `invalidateUserCache`).
    pub fn invalidate_user_cache(&self) {
        self.user_cache_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn user_cache_generation(&self) -> u64 {
        self.user_cache_generation
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether a query the planner would answer with a collection scan is
    /// refused (the `notablescan` parameter).
    pub fn notablescan(&self) -> bool {
        self.notablescan.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Record that a user exists (see `users_seen`).
    pub fn mark_users_seen(&self) {
        self.users_seen
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// A command came in the session kept under `key` (`session::session_key`).
    pub fn note_session(&self, key: &[u8]) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.insert(key.to_vec(), bson::DateTime::now());
        }
    }

    /// The sessions used since the logical session cache last refreshed:
    /// the id, when each was last used, and whose it is.
    pub fn sessions(&self) -> Vec<(Vec<u8>, bson::DateTime, Vec<u8>)> {
        self.sessions.lock().map_or_else(
            |_| Vec::new(),
            |sessions| {
                sessions
                    .iter()
                    .map(|(key, used)| {
                        let (id, uid) = crate::session::key_parts(key);
                        (id, *used, uid)
                    })
                    .collect()
            },
        )
    }

    /// Take the sessions used since the last refresh, starting the set
    /// again: what a refresh of the logical session cache writes.
    pub fn take_sessions(&self) -> BTreeMap<Vec<u8>, SessionUse> {
        self.sessions
            .lock()
            .map(|mut sessions| std::mem::take(&mut *sessions))
            .unwrap_or_default()
    }

    /// Forget the sessions kept under `keys` (`endSessions`).
    pub fn forget_sessions(&self, keys: &[Vec<u8>]) {
        if let Ok(mut sessions) = self.sessions.lock() {
            for key in keys {
                sessions.remove(key);
            }
        }
    }

    /// The logical session cache's ended sessions and job statistics.
    pub fn logical_sessions(&self) -> &crate::logical_sessions::LogicalSessionCache {
        &self.logical_sessions
    }

    /// Set a parameter the server was started with (`--setParameter`),
    /// which `getParameter` then reports and the server honours.
    pub fn set_startup(&self, name: &str, value: Bson) {
        // A range list is kept in mongod's canonical form, as `setParameter`
        // keeps it.
        let value = match kind_of(name) {
            Some(ParamKind::CidrRangeList) => {
                coerce(ParamKind::CidrRangeList, &value).unwrap_or(value)
            }
            _ => value,
        };
        if let (YIELD_PERIOD_MS, Bson::Int32(ms)) = (name, &value) {
            secantus_core::deadline::set_yield_period_ms(i64::from(*ms));
        }
        if let (YIELD_ITERATIONS, Bson::Int32(n)) = (name, &value) {
            secantus_core::deadline::set_yield_iterations(*n);
        }
        if let (MAX_LOG_SIZE_KB, Bson::Int32(kb)) = (name, &value) {
            crate::logbuf::set_max_attr_kb(*kb);
        }
        if let (PLAN_CACHE_DEBUG_BYTES, Bson::Int64(bytes)) = (name, &value) {
            crate::explain::plan_cache::set_debug_info_limit(*bytes);
        }
        if let (PLAN_CACHE_ENTRIES, Bson::Int32(n)) = (name, &value) {
            crate::explain::plan_cache::set_max_entries(*n, None);
        }
        self.set(name, value);
    }

    /// A whole-number parameter's value: the one it was started or set
    /// with, else `default`.
    pub fn number(&self, name: &str, default: i64) -> i64 {
        match self.get(name) {
            Some(Bson::Int32(n)) => i64::from(n),
            Some(Bson::Int64(n)) => n,
            Some(Bson::Double(d)) => d as i64,
            _ => default,
        }
    }

    /// The batched delete's targets, each as it was started or set with,
    /// else mongod's default.
    pub fn batched_delete_targets(&self) -> crate::storage::BatchedDeleteTargets {
        let default = crate::storage::BatchedDeleteTargets::default();
        crate::storage::BatchedDeleteTargets {
            batch_time_ms: self.number(BATCH_TIME_MS, default.batch_time_ms),
            batch_docs: self.number(BATCH_DOCS, default.batch_docs),
            staged_doc_bytes: self.number(STAGED_DOC_BYTES, default.staged_doc_bytes),
            user_multi_deletes: self.flag(BATCH_USER_DELETES, default.user_multi_deletes),
        }
    }

    /// `transactionTooLargeForCacheThreshold` as started or set, else
    /// mongod's default, 0.75.
    pub fn transaction_too_large_for_cache_threshold(&self) -> f64 {
        match self.get(TXN_TOO_LARGE_THRESHOLD) {
            Some(Bson::Double(d)) => d,
            Some(Bson::Int32(n)) => f64::from(n),
            Some(Bson::Int64(n)) => n as f64,
            _ => 0.75,
        }
    }

    /// A boolean parameter's value, else `default`.
    pub fn flag(&self, name: &str, default: bool) -> bool {
        match self.get(name) {
            Some(Bson::Boolean(b)) => b,
            _ => default,
        }
    }

    /// Whether a connection being established may go ahead, as mongod's
    /// connection establishment rate limiter decides while
    /// `ingressConnectionEstablishmentRateLimiterEnabled` is on: at once,
    /// after waiting its turn, or not at all (`false`: close it unanswered,
    /// as mongod ends a session whose `throttleIfNeeded` failed).
    /// `disconnected` says whether the client has gone while it waits.
    pub fn admit_connection(
        &self,
        peer: Option<std::net::IpAddr>,
        disconnected: &mut dyn FnMut() -> bool,
    ) -> bool {
        use crate::admission::rate_limiter::ENABLED;
        if !matches!(self.get(ENABLED), Some(Bson::Boolean(true))) {
            return true;
        }
        self.establishment
            .throttle_if_needed(peer, disconnected)
            .is_ok()
    }

    /// Count an accepted connection discarded because its client had left.
    pub fn count_discarded_connection(&self) {
        self.conns_discarded
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// How many accepted connections were discarded (FTDC's
    /// `connsDiscardedDueToClientDisconnect`).
    pub fn discarded_connections(&self) -> i64 {
        self.conns_discarded
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Keep the TCP listener's backlog depth, measured as an accept starts.
    pub fn set_backlog_depth(&self, depth: i32) {
        self.backlog_depth
            .store(depth, std::sync::atomic::Ordering::Relaxed);
    }

    /// Name the Unix socket the server listens on, once, as it starts.
    pub fn set_unix_socket(&self, path: String) {
        // One server has one socket: a second name would be a bug, and
        // the first, the one listened on, stays.
        let first = self.unix_socket.set(path).is_ok();
        debug_assert!(first, "the Unix socket is named once");
    }

    /// The Unix socket's path (FTDC lists it before the TCP listener).
    pub fn unix_socket(&self) -> Option<&str> {
        self.unix_socket.get().map(String::as_str)
    }

    /// The depth last measured (FTDC's `listenerSocketBacklogQueueDepths`).
    pub fn backlog_depth(&self) -> i32 {
        self.backlog_depth
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// mongod's connection establishment rate limiter (RM-355).
    pub fn establishment_limiter(
        &self,
    ) -> &crate::admission::rate_limiter::SessionEstablishmentRateLimiter {
        &self.establishment
    }

    /// mongod's ingress admission control (RM-355).
    pub fn ingress_admission(&self) -> &crate::admission::ingress::IngressAdmissionController {
        &self.ingress_admission
    }

    /// Start mongod's execution admission control with the parameters the
    /// server was started with (once; a second call answers the first's).
    pub fn start_execution_control(
        &self,
        logs: Option<std::sync::Arc<crate::logbuf::LogBuffer>>,
    ) -> std::sync::Arc<crate::admission::execution::ExecutionControl> {
        use crate::admission::execution as ex;
        self.execution
            .get_or_init(|| {
                // A concurrency given at startup fixes the pools, and mongod
                // reports the algorithm as fixed then.
                if self.number(ex::READ_TRANSACTIONS, 0) != 0
                    || self.number(ex::WRITE_TRANSACTIONS, 0) != 0
                {
                    self.set(
                        ex::ALGORITHM,
                        Bson::String(ex::FIXED_CONCURRENT_TRANSACTIONS.to_string()),
                    );
                }
                ex::ExecutionControl::start(&|n| self.get(n), logs)
            })
            .clone()
    }

    /// The feature compatibility version, if it has been read or set.
    pub fn fcv(&self) -> Option<String> {
        self.fcv.lock().ok()?.clone()
    }

    pub fn set_fcv(&self, version: &str) {
        if let Ok(mut guard) = self.fcv.lock() {
            *guard = Some(version.to_string());
        }
    }

    /// Whether a user has existed since the server started.
    pub fn users_seen(&self) -> bool {
        self.users_seen.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The cached read/write-concern defaults document: `None` when it has
    /// not been read since the last change to `config.settings`.
    pub fn rw_defaults_cached(&self) -> Option<Option<Document>> {
        self.rw_defaults.lock().ok()?.clone()
    }

    pub fn cache_rw_defaults(&self, settings: Option<Document>) {
        if let Ok(mut guard) = self.rw_defaults.lock() {
            *guard = Some(settings);
        }
    }

    /// The defaults were read again and there are none, which mongod takes as
    /// a change of them.
    pub fn reloaded_rw_defaults(&self) {
        if let Ok(mut guard) = self.rw_defaults_loaded.lock() {
            *guard = Some(bson::DateTime::now());
        }
    }

    pub fn rw_defaults_loaded(&self) -> Option<bson::DateTime> {
        *self.rw_defaults_loaded.lock().ok()?
    }

    pub fn forget_rw_defaults(&self) {
        if let Ok(mut guard) = self.rw_defaults.lock() {
            *guard = None;
        }
    }

    /// The current value, or `None` when it has never been set.
    pub fn get(&self, name: &str) -> Option<Bson> {
        self.values.lock().ok()?.get(name).cloned()
    }

    /// The aggregation memory budgets, as `setParameter` left them (RM-211).
    pub fn budgets(&self) -> secantus_core::memlimit::Budgets {
        let mut budgets = secantus_core::memlimit::Budgets::default();
        for name in secantus_core::memlimit::Budgets::PARAMETERS {
            let bytes = match self.get(name) {
                Some(Bson::Int32(n)) => i64::from(n),
                Some(Bson::Int64(n)) => n,
                _ => continue,
            };
            budgets.set(name, usize::try_from(bytes).unwrap_or(usize::MAX));
        }
        budgets
    }

    /// The SCRAM-SHA-1 and SCRAM-SHA-256 iteration counts `setParameter`
    /// set, each `None` while it holds its default.
    pub fn scram_iterations(&self) -> (Option<u32>, Option<u32>) {
        let count = |name| match self.get(name) {
            Some(Bson::Int32(n)) => u32::try_from(n).ok(),
            _ => None,
        };
        (
            count("scramIterationCount"),
            count("scramSHA256IterationCount"),
        )
    }

    /// Store `value`, returning nothing — the caller already holds the previous
    /// value for `was`.
    fn set(&self, name: &str, value: Bson) {
        self.ingress_admission.apply(name, &value);
        self.establishment.apply(name, &value);
        if let Ok(mut guard) = self.values.lock() {
            if let Some(alias) = crate::admission::execution::alias(name) {
                guard.insert(alias.to_string(), value.clone());
            }
            guard.insert(name.to_string(), value);
        }
        self.changes.note();
    }

    /// How many times a parameter was set.
    pub fn changes(&self) -> u64 {
        *self.changes.count.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sleep `time`, or until [`Self::changes`] is no longer `seen`.
    pub fn wait_for_change(&self, seen: u64, time: std::time::Duration) {
        let count = self.changes.count.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .changes
            .more
            .wait_timeout_while(count, time, |count| *count == seen)
            .unwrap_or_else(|e| e.into_inner());
    }

    /// End every [`Self::wait_for_change`], as the server stops.
    pub fn wake(&self) {
        self.changes.note();
    }

    /// Apply a value `set` stored to execution control (mongod's
    /// `on_update`, whose refusal comes after the value was stored).
    fn apply_execution(&self, name: &str, value: &Bson) -> Result<(), CommandError> {
        match self.execution.get() {
            Some(control) => control.apply(name, value),
            None => Ok(()),
        }
    }

    /// Overlay the changed values onto a `known_params`-shaped document.
    pub fn overlay(&self, params: &mut Document) {
        if let Ok(guard) = self.values.lock() {
            for (k, v) in guard.iter() {
                params.insert(k.clone(), v.clone());
            }
        }
    }
}

/// The SBE `$group`'s memory budget, which `--setParameter` also sets.
const SBE_GROUP_BUDGET: &str =
    "internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill";

/// How long a plan executor runs between yields, also set at startup.
const YIELD_PERIOD_MS: &str = "internalQueryExecYieldPeriodMS";
/// How many work units of a plan executor pass between its yields, also set
/// at startup.
const YIELD_ITERATIONS: &str = "internalQueryExecYieldIterations";

/// A whole number given to `--setParameter`, as mongod's `NumberParser`
/// reads one with no base named: `0x` is hexadecimal and a leading `0`
/// octal, after one optional sign. It refuses in mongod 8.2.11's order
/// (measured 2026-12-01): no digits, more than 64 bits, anything left
/// over, and only then more than the parameter's own type holds.
pub(crate) fn startup_integer<T: TryFrom<i64>>(raw: &str) -> Result<T, &'static str> {
    let unsigned = raw.strip_prefix(['-', '+']).unwrap_or(raw);
    if unsigned.is_empty() {
        return Err("No digits");
    }
    let (digits, base) = match unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        Some(hex) => (hex, 16),
        None if unsigned.starts_with('0') => (unsigned, 8),
        None => (unsigned, 10),
    };
    let end = digits
        .find(|c: char| !c.is_digit(base))
        .unwrap_or(digits.len());
    if end == 0 {
        return Err("Did not consume whole string.");
    }
    let sign = if raw.starts_with('-') { "-" } else { "" };
    let n =
        i64::from_str_radix(&format!("{sign}{}", &digits[..end]), base).map_err(|_| "Overflow")?;
    if end != digits.len() {
        return Err("Did not consume whole string.");
    }
    T::try_from(n).map_err(|_| "Overflow")
}

/// The parameters `--setParameter name=value` sets when the server starts,
/// and whether each is a boolean (else a whole number): the logical session
/// cache's, which mongod takes only at startup.
const STARTUP: &[(&str, bool)] = &[
    (crate::accepted::PARAMETER, true),
    (BATCH_USER_DELETES, true),
    ("TransactionRecordMinimumLifetimeMinutes", false),
    (crate::ftdc::ENABLED_PARAMETER, true),
    ("disableLogicalSessionCacheRefresh", true),
    ("localLogicalSessionTimeoutMinutes", false),
    ("logicalSessionRefreshMillis", false),
    (WRITE_PERIODIC_NOOPS, true),
];

/// Whether the primary's noop writer writes its `periodic noop` entries
/// (mongod's `writePeriodicNoops`, default on, RM-700).
pub const WRITE_PERIODIC_NOOPS: &str = "writePeriodicNoops";
/// How often, in seconds, the primary's noop writer looks at the oplog:
/// mongod's `periodicNoopIntervalSecs`, 1 to 10, default 10, startup only.
pub const PERIODIC_NOOP_INTERVAL: &str = "periodicNoopIntervalSecs";

/// Whether the process keeps the umask it was started with, startup only.
pub const HONOR_SYSTEM_UMASK: &str = "honorSystemUmask";
/// The umask the process sets otherwise, startup only.
pub const PROCESS_UMASK: &str = "processUmask";
/// `processUmask`'s default: what the server creates is its user's alone.
pub const DEFAULT_UMASK: i32 = 0o077;

/// The umask a server started with `params` sets, `None` for the one it was
/// started with. mongod sets one before it creates a file, so its data, its
/// spill files and its log are private to its user (8.2.12, 2026-12-30).
pub fn startup_umask(params: &[(String, Bson)]) -> Option<i32> {
    let last = |name: &str| params.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v);
    if last(HONOR_SYSTEM_UMASK) == Some(&Bson::Boolean(true)) {
        return None;
    }
    Some(match last(PROCESS_UMASK) {
        Some(Bson::Int32(mask)) => *mask,
        _ => DEFAULT_UMASK,
    })
}

fn umasks_together() -> String {
    format!("{HONOR_SYSTEM_UMASK} and {PROCESS_UMASK} may not be specified together")
}

/// One of the two umask parameters: an octal number of the group's and the
/// others' bits, or a boolean, and not both (mongod 8.2.12, 2026-12-30).
fn startup_umask_parameter(
    name: &str,
    value: &str,
    earlier: &[(String, Bson)],
) -> Result<Bson, String> {
    if name == HONOR_SYSTEM_UMASK {
        return match value {
            "true" | "1" => Ok(Bson::Boolean(true)),
            "false" | "0" => Ok(Bson::Boolean(false)),
            _ => Err(format!("{name} must be 'true' or 'false'")),
        };
    }
    if startup_umask(earlier).is_none() {
        return Err(umasks_together());
    }
    // As `strtol` reads it: blanks and a sign may come first, and nothing at
    // all is 0.
    let unsigned = value.trim_ascii_start();
    let digits = unsigned.strip_prefix(['+', '-']).unwrap_or(unsigned);
    let octal = digits.bytes().all(|b| (b'0'..=b'7').contains(&b));
    if !octal || (digits.is_empty() && !value.is_empty()) {
        return Err(format!("'{value}' is not a valid octal value"));
    }
    let mask = match digits.trim_start_matches('0') {
        "" => Some(0),
        d => i32::from_str_radix(d, 8)
            .ok()
            .filter(|m| m & !DEFAULT_UMASK == 0 && !unsigned.starts_with('-')),
    };
    mask.map(Bson::Int32)
        .ok_or_else(|| format!("'{value}' attempted to set invalid umask bits"))
}

/// Parse one `--setParameter name=value`, refusing as mongod 8.2.11 refuses
/// at startup (measured 2026-10-27): a name it does not know is `Unknown
/// --setParameter 'name'`, a whole number as [`startup_integer`] does, a
/// boolean other than `true`/`false`/`1`/`0` `Value is
/// not a valid boolean`. A parameter mongod knows that this server does not
/// take at startup is refused by name.
///
/// Execution admission control's parameters are parsed and validated as
/// mongod does them (RM-355): against the values `earlier` ones gave, with
/// the concurrencies' floor of 5 lifted when `test_commands` is on.
pub fn parse_startup_parameter(
    arg: &str,
    test_commands: bool,
    earlier: &[(String, Bson)],
) -> Result<(String, Bson), String> {
    let (name, value) = arg.split_once('=').unwrap_or((arg, ""));
    let bad = |why: &str| format!("Bad value for parameter \"{name}\": {why}");
    if crate::admission::execution::is_parameter(name) {
        let current = |n: &str| {
            earlier
                .iter()
                .rev()
                .find(|(e, _)| e == n)
                .map(|(_, v)| v.clone())
        };
        return crate::admission::execution::parse_startup(name, value, test_commands, &current)
            .map(|v| (name.to_string(), v))
            .map_err(|why: String| bad(why.as_str()));
    }
    if name == HONOR_SYSTEM_UMASK || name == PROCESS_UMASK {
        let parsed = startup_umask_parameter(name, value, earlier).map_err(|why| bad(&why))?;
        // mongod reads the two in this order, so names the second.
        if parsed == Bson::Boolean(true) && earlier.iter().any(|(n, _)| n == PROCESS_UMASK) {
            return Err(format!(
                "Bad value for parameter \"{PROCESS_UMASK}\": {}",
                umasks_together()
            ));
        }
        return Ok((name.to_string(), parsed));
    }
    if name == "timeseriesIdleBucketExpiryMemoryUsageThreshold" {
        // A long, any sign (mongod 8.2.11, 2026-11-27).
        let n: i64 = startup_integer(value).map_err(bad)?;
        return Ok((name.to_string(), Bson::Int64(n)));
    }
    if name == "timeseriesIdleBucketExpiryMaxCountPerAttempt" {
        // An int of at least 2, settable only at startup.
        let n: i32 = startup_integer(value).map_err(bad)?;
        if n < 2 {
            return Err(bad(&format!(
                "Invalid value for parameter {name}: {n} is not greater than or equal to 2"
            )));
        }
        return Ok((name.to_string(), Bson::Int32(n)));
    }
    if name == PERIODIC_NOOP_INTERVAL {
        // An int above 0 and at most 10 (mongod 8.2.11, 2026-12-28).
        let n: i32 = startup_integer(value).map_err(bad)?;
        if n <= 0 {
            return Err(bad(&format!(
                "Invalid value for parameter {name}: {n} is not greater than 0"
            )));
        }
        if n > 10 {
            return Err(bad(&format!(
                "Invalid value for parameter {name}: {n} is not less than or equal to 10"
            )));
        }
        return Ok((name.to_string(), Bson::Int32(n)));
    }
    if name == SBE_GROUP_BUDGET {
        // A long above 0 (mongod 8.2.11, 2026-11-18).
        let n: i64 = startup_integer(value).map_err(bad)?;
        if n <= 0 {
            return Err(bad(&format!(
                "Invalid value for parameter {name}: {n} is not greater than 0"
            )));
        }
        return Ok((name.to_string(), Bson::Int64(n)));
    }
    if name == crate::ftdc::PERIOD_PARAMETER
        || name == crate::ftdc_file::CAPTURE_FREQUENCY
        || name == YIELD_PERIOD_MS
        || name == YIELD_ITERATIONS
        || name == MAX_LOG_SIZE_KB
    {
        // An int of at least its runtime minimum (mongod 8.2.11, 2026-11-30;
        // the yield period 2026-12-01).
        let Some(ParamKind::Int32AtLeast(min)) = kind_of(name) else {
            unreachable!("each is Int32AtLeast in SETTABLE");
        };
        let n: i32 = startup_integer(value).map_err(bad)?;
        if n < min {
            return Err(bad(&format!(
                "Invalid value for parameter {name}: {n} is not greater than or equal to {min}"
            )));
        }
        return Ok((name.to_string(), Bson::Int32(n)));
    }
    if name == BUILD_INFO_AUTH_MODE {
        let kind = kind_of(name).expect("in SETTABLE");
        let v = Bson::String(value.to_string());
        return coerce(kind, &v)
            .map(|v| (name.to_string(), v))
            .ok_or_else(|| bad(&refusal(kind, name, &v)));
    }
    if let BATCH_TIME_MS | BATCH_DOCS | STAGED_DOC_BYTES = name {
        // A long within its runtime bounds (mongod 8.2.11, 2026-11-30).
        let n: i64 = startup_integer(value).map_err(bad)?;
        let kind = kind_of(name).expect("each is in SETTABLE");
        return coerce(kind, &Bson::Int64(n))
            .map(|v| (name.to_string(), v))
            .ok_or_else(|| bad(&refusal(kind, name, &Bson::Int64(n))));
    }
    let Some((_, boolean)) = STARTUP.iter().find(|(n, _)| *n == name) else {
        if crate::serverinfo::known_params(false).contains_key(name) {
            return Err(format!(
                "secantusd-mdb does not take --setParameter '{name}' at startup"
            ));
        }
        return Err(format!("Unknown --setParameter '{name}'"));
    };
    let parsed = if *boolean {
        match value {
            "true" | "1" => Bson::Boolean(true),
            "false" | "0" => Bson::Boolean(false),
            _ => return Err(bad("Value is not a valid boolean")),
        }
    } else {
        Bson::Int32(startup_integer(value).map_err(bad)?)
    };
    Ok((name.to_string(), parsed))
}

/// Whether a client may change `name` while the server runs.
pub(crate) fn settable(name: &str) -> bool {
    kind_of(name).is_some()
}

fn kind_of(name: &str) -> Option<ParamKind> {
    SETTABLE.iter().find(|(n, _)| *n == name).map(|(_, k)| *k)
}

/// The value mongod would STORE for `value`, or `None` when it refuses it.
fn coerce(kind: ParamKind, value: &Bson) -> Option<Bson> {
    match kind {
        ParamKind::LogLevel => {
            let n: f64 = match value {
                Bson::Int32(i) => *i as f64,
                Bson::Int64(i) => *i as f64,
                Bson::Double(d) => *d,
                Bson::Boolean(b) => {
                    if *b {
                        1.0
                    } else {
                        0.0
                    }
                }
                _ => return None,
            };
            // Truncate toward zero first, THEN reject a negative: -0.5 lands on
            // 0 and is accepted, while -1 is refused.
            let truncated = n.trunc();
            if truncated < 0.0 {
                return None;
            }
            Some(Bson::Int32(
                (truncated as i64).min(MAX_LOG_LEVEL as i64) as i32
            ))
        }
        ParamKind::Int64 => integral(value, false).ok().map(Bson::Int64),
        ParamKind::Int32AtLeast(min) => match integral(value, true) {
            Ok(n) if n >= i64::from(min) => Some(Bson::Int32(n as i32)),
            _ => None,
        },
        ParamKind::Int32Between(min, max) => match integral(value, true) {
            Ok(n) if (i64::from(min)..=i64::from(max)).contains(&n) => Some(Bson::Int32(n as i32)),
            _ => None,
        },
        ParamKind::DoubleAboveZero => match double(value) {
            Some(d) if d > 0.0 => Some(Bson::Double(d)),
            _ => None,
        },
        ParamKind::BuildMemoryMegabytes => match double(value) {
            Some(d) if d >= 50.0 => Some(Bson::Double(d)),
            _ => None,
        },
        ParamKind::IntAbove(min, int32) => match integral(value, int32) {
            Ok(n) if n > min && int32 => Some(Bson::Int32(n as i32)),
            Ok(n) if n > min => Some(Bson::Int64(n)),
            _ => None,
        },
        ParamKind::Int64AtLeast(min) => match integral(value, false) {
            Ok(n) if n >= min => Some(Bson::Int64(n)),
            _ => None,
        },
        ParamKind::Int64Between(min, max) => match integral(value, false) {
            Ok(n) if (min..=max).contains(&n) => Some(Bson::Int64(n)),
            _ => None,
        },
        ParamKind::PositiveInt => match whole(value) {
            Some(n) if n > 0 => Some(Bson::Int32(n.min(i64::from(i32::MAX)) as i32)),
            _ => None,
        },
        // Coerced by name (`coerce_named`).
        ParamKind::Execution => None,
        ParamKind::CidrRangeList => crate::admission::cidr::parse(value)
            .ok()
            .map(|ranges| Bson::Document(crate::admission::cidr::to_document(&ranges))),
        ParamKind::MemorySize => match value {
            Bson::String(s) => Some(Bson::String(s.clone())),
            _ => None,
        },
        ParamKind::UnitInterval => match double(value) {
            Some(d) if (0.0..=1.0).contains(&d) => Some(Bson::Double(d)),
            _ => None,
        },
        ParamKind::Enum(values) => match value {
            Bson::String(s) if values.contains(&s.as_str()) => Some(value.clone()),
            _ => None,
        },
        // Accepts every BSON type; only these four are falsey.
        ParamKind::Bool => Some(Bson::Boolean(crate::util::true_value(value))),
    }
}

/// Any number as a double, or `None` for anything else (a bool included).
fn double(value: &Bson) -> Option<f64> {
    match value {
        Bson::Int32(i) => Some(f64::from(*i)),
        Bson::Int64(i) => Some(*i as f64),
        Bson::Double(d) => Some(*d),
        Bson::Decimal128(d) => d.to_string().parse().ok(),
        _ => None,
    }
}

/// A number truncated toward zero, or `None` for anything that is not one.
fn whole(value: &Bson) -> Option<i64> {
    match value {
        Bson::Int32(i) => Some(i64::from(*i)),
        Bson::Int64(i) => Some(*i),
        Bson::Double(d) if d.is_finite() => Some(d.trunc() as i64),
        _ => None,
    }
}

/// A value as mongod coerces it to a whole number for a parameter: a bool
/// is 0 or 1, a number is truncated toward zero, and each failure has its
/// own words (measured 8.2.11, 2026-10-15).
pub(crate) fn integral(value: &Bson, int32: bool) -> Result<i64, &'static str> {
    let n = match value {
        Bson::Boolean(b) => return Ok(i64::from(*b)),
        Bson::Int32(i) => return Ok(i64::from(*i)),
        Bson::Int64(i) if int32 && i32::try_from(*i).is_err() => {
            return Err("Out of bounds coercing to integral value")
        }
        Bson::Int64(i) => return Ok(*i),
        Bson::Double(d) => *d,
        Bson::Decimal128(d) => d
            .to_string()
            .parse::<f64>()
            .map_err(|_| "Unable to coerce value to integral type")?,
        _ => return Err("Unable to coerce value to integral type"),
    };
    if !n.is_finite() {
        return Err("Unable to coerce NaN/Inf to integral type");
    }
    // mongod bounds the double before truncating it (RM-541, measured
    // 8.2.11): `2147483647.9` and `-2147483648.5` are out of an int's range.
    let out_of_bounds = if int32 {
        n < f64::from(i32::MIN) || n > f64::from(i32::MAX)
    } else {
        n < i64::MIN as f64 || n >= i64::MAX as f64
    };
    if out_of_bounds {
        return Err("Out of bounds coercing to integral value");
    }
    Ok(n.trunc() as i64)
}

/// mongod's words for a value `coerce` refused (measured 8.2.11).
fn refusal(kind: ParamKind, name: &str, value: &Bson) -> String {
    let bound = match kind {
        ParamKind::IntAbove(min, int32) => Some((min, int32, "greater than")),
        ParamKind::Int64AtLeast(min) => Some((min, false, "greater than or equal to")),
        _ => None,
    };
    if let Some((min, int32, relation)) = bound {
        return match integral(value, int32) {
            Err(why) => format!("Failed validating {name}: {why}"),
            Ok(n) => format!("Invalid value for parameter {name}: {n} is not {relation} {min}"),
        };
    }
    let between = match kind {
        ParamKind::Int32Between(min, max) => Some((i64::from(min), i64::from(max), true)),
        ParamKind::Int64Between(min, max) => Some((min, max, false)),
        _ => None,
    };
    if let Some((min, max, int32)) = between {
        return match integral(value, int32) {
            Err(why) => format!("Failed validating {name}: {why}"),
            Ok(n) if n < min => format!(
                "Invalid value for parameter {name}: {n} is not greater than or equal to {min}"
            ),
            Ok(n) => format!(
                "Invalid value for parameter {name}: {n} is not less than or equal to {max}"
            ),
        };
    }
    let min = match kind {
        ParamKind::Int64 => Some(None),
        ParamKind::Int32AtLeast(min) => Some(Some(min)),
        _ => None,
    };
    if let Some(min) = min {
        return match integral(value, min.is_some()) {
            Err(why) => format!("Failed validating {name}: {why}"),
            Ok(n) => format!(
                "Invalid value for parameter {name}: {n} is not greater than or equal to {}",
                min.unwrap_or(1)
            ),
        };
    }
    if kind == ParamKind::BuildMemoryMegabytes {
        return match double(value) {
            Some(d) if d <= 0.0 => format!("{name} must be a positive value"),
            Some(_) => "Must be above minimum of 50 MB".to_string(),
            None => format!("Failed validating {name}: Unable to coerce value to correct type"),
        };
    }
    if kind == ParamKind::UnitInterval {
        let g = |d: f64| crate::explain::debug_string::g(d, 6);
        return match double(value) {
            Some(d) if d < 0.0 => format!(
                "Invalid value for parameter {name}: {} is not greater than or equal to 0",
                g(d)
            ),
            Some(d) => format!(
                "Invalid value for parameter {name}: {} is not less than or equal to 1",
                g(d)
            ),
            None => format!("Failed validating {name}: Unable to coerce value to correct type"),
        };
    }
    if let ParamKind::Enum(_) = kind {
        let shown = match value {
            Bson::String(s) => s.clone(),
            Bson::Int32(n) => n.to_string(),
            Bson::Int64(n) => n.to_string(),
            // C++'s `std::to_string`: six decimals.
            Bson::Double(d) => format!("{d:.6}"),
            other => {
                return format!(
                    "Unsupported type {} (value: '{name}: {}') for setParameter: {name}",
                    secantus_core::query::bson_type_name(other),
                    crate::explain::debug_string::value(other)
                )
            }
        };
        return format!(
            "Invalid value for Server Parameter: '{name}' :: caused by :: Enumeration value \
             '{shown}' for field '{name}' is not a valid value."
        );
    }
    if kind == ParamKind::MemorySize {
        return format!("Failed validating {name}: Unable to coerce value to correct type");
    }
    if kind == ParamKind::DoubleAboveZero {
        return match double(value) {
            Some(d) => format!(
                "Invalid value for parameter {name}: {} is not greater than 0",
                crate::explain::debug_string::g(d, 6)
            ),
            None => format!("Failed validating {name}: Unable to coerce value to correct type"),
        };
    }
    match (kind, whole(value)) {
        (ParamKind::PositiveInt, Some(n)) => {
            format!("Invalid value for parameter {name}: {n} is not greater than 0")
        }
        (ParamKind::PositiveInt, None) => {
            format!("Failed validating {name}: Unable to coerce value to integral type")
        }
        _ => format!("Invalid value for {name}: {}", render_element(name, value)),
    }
}

/// mongod renders the offending element shell-style in its "Invalid value"
/// message -- `logLevel: "nope"`, `logLevel: [ 1, 2 ]`, `logLevel: { a: 1 }`,
/// `logLevel: null` -- so a driver comparing the message verbatim sees the
/// spacing too.
fn render_element(name: &str, value: &Bson) -> String {
    format!("{name}: {}", render_value(value))
}

fn render_value(value: &Bson) -> String {
    match value {
        Bson::String(s) => format!("{s:?}"),
        Bson::Null => "null".to_string(),
        Bson::Boolean(b) => b.to_string(),
        Bson::Int32(i) => i.to_string(),
        Bson::Int64(i) => i.to_string(),
        Bson::Double(d) => {
            if d.fract() == 0.0 && d.is_finite() {
                format!("{d:.1}")
            } else {
                d.to_string()
            }
        }
        Bson::Array(a) => {
            if a.is_empty() {
                "[]".to_string()
            } else {
                let inner: Vec<String> = a.iter().map(render_value).collect();
                format!("[ {} ]", inner.join(", "))
            }
        }
        Bson::Document(d) => {
            if d.is_empty() {
                "{}".to_string()
            } else {
                let inner: Vec<String> = d.iter().map(|(k, v)| render_element(k, v)).collect();
                format!("{{ {} }}", inner.join(", "))
            }
        }
        other => format!("{other:?}"),
    }
}

/// The value `setParameter` stores for `name` of `kind`, or mongod's words
/// for refusing `value`.
fn coerce_named(
    name: &str,
    kind: ParamKind,
    value: &Bson,
    ctx: &CommandContext,
) -> Result<Bson, String> {
    if kind == ParamKind::Execution {
        let store = ctx.server_params.clone();
        return crate::admission::execution::coerce_runtime(
            name,
            value,
            ctx.failpoints.is_some(),
            &|n| store.as_ref().and_then(|s| s.get(n)),
        );
    }
    coerce(kind, value).ok_or_else(|| refusal(kind, name, value))
}

/// mongod's refusal to move the FTDC directory once it is set, which it is
/// from the start on a server with a dbpath (8.2.11, 2026-11-14: any value,
/// of any type).
fn ftdc_path_refusal(ctx: &CommandContext) -> CommandError {
    let path = crate::serverinfo::ftdc_directory(ctx);
    CommandError::new(
        220,
        "FTDCPathAlreadySet",
        format!("FTDC path has already been set to '{path}'. It cannot be changed."),
    )
}

/// mongod's check that an FTDC file fits in its directory, made AFTER the
/// new value is stored: on 8.2.11 (2026-11-14) a refused
/// `diagnosticDataCollectionFileSizeMB: 300` still reads back as 300, and
/// the next change reports it as `was`.
fn ftdc_sizes_agree(params: &ServerParams, name: &str) -> Result<(), CommandError> {
    use crate::ftdc_file::{DIRECTORY_SIZE_MB, FILE_SIZE_MB};
    let file = params.number(FILE_SIZE_MB, 10);
    let directory = params.number(DIRECTORY_SIZE_MB, 250);
    let why = match name {
        FILE_SIZE_MB if file > directory => format!(
            "{FILE_SIZE_MB} must be less than or equal to '{directory}' which is the current \
             value of {DIRECTORY_SIZE_MB}."
        ),
        DIRECTORY_SIZE_MB if directory < file => format!(
            "{DIRECTORY_SIZE_MB} must be greater than or equal to '{file}' which is the \
             current value of {FILE_SIZE_MB}."
        ),
        _ => return Ok(()),
    };
    Err(CommandError::new(2, "BadValue", why))
}

/// `setParameter` — change a runtime-settable server parameter.
pub fn set_parameter(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    if ctx.db_name != "admin" {
        return Err(CommandError::new(
            13,
            "Unauthorized",
            "setParameter may only be run against the admin database.",
        ));
    }
    // Everything but the command name and the `$`-prefixed wire metadata is a
    // parameter the client wants to set.
    let requested: Vec<(&String, &Bson)> = doc
        .iter()
        .filter(|(k, _)| k.as_str() != "setParameter" && !is_generic_arg(k))
        .collect();
    if requested.is_empty() {
        return Err(CommandError::new(
            72,
            "InvalidOptions",
            format!("no option found to set{HELP_SUFFIX}"),
        ));
    }

    let defaults = crate::serverinfo::known_params(ctx.failpoints.is_some());
    // mongod validates every named parameter BEFORE applying any of them, so a
    // batch that names one bad parameter changes nothing.
    for (name, value) in &requested {
        if name.as_str() == crate::ftdc_file::DIRECTORY_PATH {
            return Err(ftdc_path_refusal(ctx));
        }
        // A parameter this server reports and does not let a client change.
        // Answering 20 and not 72 matters: 72 claims the parameter does not
        // exist, and `getParameter` would immediately contradict that. (mongod
        // lets some of these be changed while it runs; this server does not,
        // and says so in mongod's words for a parameter it will not change.)
        if !settable(name) && defaults.contains_key(name.as_str()) {
            return Err(CommandError::new(
                20,
                "IllegalOperation",
                format!("not allowed to change [{name}] at runtime"),
            ));
        }
        let Some(kind) = kind_of(name) else {
            return Err(CommandError::new(
                72,
                "InvalidOptions",
                format!("attempted to set unrecognized parameter [{name}]{HELP_SUFFIX}"),
            ));
        };
        if kind == ParamKind::CidrRangeList {
            crate::admission::cidr::parse(value)?;
        }
        if let Err(why) = coerce_named(name, kind, value, ctx) {
            return Err(CommandError::new(2, "BadValue", why));
        }
        // `validateQueryStatsStoreSize`: the size must parse.
        if let (ParamKind::MemorySize, Bson::String(text)) = (kind, value) {
            if crate::query_stats::parse_size(text).is_none() {
                return Err(CommandError::new(
                    6007012,
                    "Location6007012",
                    "Unable to parse memory size string",
                ));
            }
        }
    }

    let store = ctx.server_params.clone();
    let mut out = Document::new();
    // mongod reports a single `was`: the previous value of the parameter
    // whose NAME sorts first, whatever order they were given in (measured
    // 8.2.11, 2026-10-20: `{quiet, logLevel}` reports logLevel's, and
    // `{ttlMonitorSleepSecs, cursorTimeoutMillis, logLevel}`
    // cursorTimeoutMillis's).
    let first = requested.iter().map(|(name, _)| name.as_str()).min();
    for (name, value) in &requested {
        let previous = crate::serverinfo::ttl_monitor_param(ctx, name)
            .or_else(|| store.as_ref().and_then(|s| s.get(name)))
            .or_else(|| defaults.get(name.as_str()).cloned())
            .unwrap_or(Bson::Null);
        // Store what mongod would store, not what the client sent, so
        // `getParameter` reports the coerced value (`logLevel: 99` reads back
        // as 5, `quiet: "yes"` as true). The setting takes effect whether or
        // not there is a store to remember it in.
        if let Ok(coerced) = coerce_named(name, kind_of(name).expect("validated above"), value, ctx)
        {
            if let Ok(storage) = ctx.storage() {
                match (name.as_str(), &coerced) {
                    ("ttlMonitorSleepSecs", Bson::Int32(n)) => {
                        storage.set_ttl_monitor(Some(i64::from(*n)), None)
                    }
                    ("ttlMonitorEnabled", Bson::Boolean(on)) => {
                        storage.set_ttl_monitor(None, Some(*on))
                    }
                    _ => {}
                }
            }
            match (name.as_str(), &coerced) {
                ("cursorTimeoutMillis", Bson::Int64(ms)) => {
                    if let Ok(cursors) = ctx.cursors() {
                        cursors.set_cursor_timeout_millis(*ms);
                    }
                }
                ("transactionLifetimeLimitSeconds", Bson::Int32(secs)) => {
                    if let Some(transactions) = &ctx.transactions {
                        transactions.set_lifetime_seconds(f64::from(*secs));
                    }
                }
                (YIELD_PERIOD_MS, Bson::Int32(ms)) => {
                    secantus_core::deadline::set_yield_period_ms(i64::from(*ms));
                }
                (YIELD_ITERATIONS, Bson::Int32(n)) => {
                    secantus_core::deadline::set_yield_iterations(*n);
                }
                ("internalQueryStatsRateLimit", Bson::Int32(n)) => {
                    if let Some(s) = store.as_ref() {
                        s.query_stats.set_rate_limit(*n);
                    }
                }
                ("internalQueryStatsCacheSize", Bson::String(size)) => {
                    if let Some(s) = store.as_ref() {
                        s.query_stats.set_cache_size(size);
                    }
                }
                ("internalQueryStatsSampleRate", Bson::Double(rate)) => {
                    if let Some(s) = store.as_ref() {
                        s.query_stats.set_sample_rate(*rate);
                    }
                }
                (MAX_LOG_SIZE_KB, Bson::Int32(kb)) => crate::logbuf::set_max_attr_kb(*kb),
                (PLAN_CACHE_DEBUG_BYTES, Bson::Int64(bytes)) => {
                    crate::explain::plan_cache::set_debug_info_limit(*bytes);
                }
                (PLAN_CACHE_ENTRIES, Bson::Int32(n)) => {
                    crate::explain::plan_cache::set_max_entries(*n, ctx.storage.as_deref());
                }
                ("notablescan", Bson::Boolean(on)) => {
                    if let Some(s) = store.as_ref() {
                        s.notablescan
                            .store(*on, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                _ => {}
            }
            if let Some(s) = store.as_ref() {
                s.set(name, coerced.clone());
                if let (
                    BATCH_USER_DELETES | BATCH_TIME_MS | BATCH_DOCS | STAGED_DOC_BYTES,
                    Ok(storage),
                ) = (name.as_str(), ctx.storage())
                {
                    storage.set_batched_delete_targets(s.batched_delete_targets());
                }
                if let (TXN_TOO_LARGE_THRESHOLD, Ok(storage)) = (name.as_str(), ctx.storage()) {
                    storage.set_transaction_too_large_for_cache_threshold(
                        s.transaction_too_large_for_cache_threshold(),
                    );
                }
                s.apply_execution(name, &coerced)?;
                ftdc_sizes_agree(s, name)?;
            }
        }
        if Some(name.as_str()) == first {
            out.insert("was", previous);
        }
    }
    out.insert("ok", 1.0);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn an_int_bounds_the_double_before_truncating() {
        // RM-541: mongod 8.2.11 takes 2147483647.0, refuses 2147483647.9.
        assert_eq!(integral(&Bson::Double(2147483647.0), true), Ok(2147483647));
        assert_eq!(
            integral(&Bson::Double(-2147483648.0), true),
            Ok(-2147483648)
        );
        let oob = Err("Out of bounds coercing to integral value");
        assert_eq!(integral(&Bson::Double(2147483647.9), true), oob);
        assert_eq!(integral(&Bson::Double(-2147483648.5), true), oob);
        assert_eq!(integral(&Bson::Double(-1.9), true), Ok(-1));
    }

    fn ctx() -> CommandContext {
        let mut c = CommandContext::new(1);
        c.db_name = "admin".to_string();
        c.server_params = Some(std::sync::Arc::new(ServerParams::new()));
        c
    }

    #[test]
    fn the_ftdc_parameters_coerce_and_refuse_as_mongod_does() {
        // mongod 8.2.11, 2026-11-10 (RM-417).
        let mut c = ctx();
        let period = |c: &mut CommandContext, v: Bson| {
            set_parameter(
                &doc! {"setParameter": 1, "diagnosticDataCollectionPeriodMillis": v},
                c,
            )
        };
        let r = period(&mut c, Bson::Int32(500)).unwrap();
        assert_eq!(r.get_i32("was").unwrap(), 1000);
        let r = period(&mut c, Bson::Double(100.9)).unwrap();
        assert_eq!(r.get_i32("was").unwrap(), 500);
        for (value, message) in [
            (
                Bson::Int32(99),
                "Invalid value for parameter diagnosticDataCollectionPeriodMillis: 99 is not \
                 greater than or equal to 100",
            ),
            (
                Bson::String("x".into()),
                "Failed validating diagnosticDataCollectionPeriodMillis: Unable to coerce \
                 value to integral type",
            ),
            (
                Bson::Int64(3_000_000_000),
                "Failed validating diagnosticDataCollectionPeriodMillis: Out of bounds \
                 coercing to integral value",
            ),
        ] {
            let e = period(&mut c, value).unwrap_err();
            assert_eq!((e.code, e.errmsg.as_str()), (2, message));
        }
        let enabled = |c: &mut CommandContext, v: Bson| {
            set_parameter(
                &doc! {"setParameter": 1, "diagnosticDataCollectionEnabled": v},
                c,
            )
            .unwrap()
        };
        assert!(enabled(&mut c, Bson::Int32(0)).get_bool("was").unwrap());
        assert!(!enabled(&mut c, Bson::Null).get_bool("was").unwrap());
        assert!(!enabled(&mut c, Bson::String("true".into()))
            .get_bool("was")
            .unwrap());
        let params = c.server_params.as_ref().unwrap();
        assert_eq!(
            crate::ftdc::schedule(params),
            (true, std::time::Duration::from_millis(100))
        );
    }

    #[test]
    fn sets_a_settable_parameter_and_reports_the_previous_value() {
        let mut c = ctx();
        let r = set_parameter(&doc! {"setParameter": 1, "logLevel": 3_i32}, &mut c).unwrap();
        assert_eq!(r.get_i32("was").unwrap(), 0);
        // and it sticks
        let r2 = set_parameter(&doc! {"setParameter": 1, "logLevel": 5_i32}, &mut c).unwrap();
        assert_eq!(r2.get_i32("was").unwrap(), 3);
    }

    /// The SCRAM iteration counts (mongod 8.2.11, 2026-10-20): settable at
    /// runtime, an int32 of at least 5000, a double truncated.
    #[test]
    fn the_scram_iteration_counts_are_settable_from_5000() {
        let mut c = ctx();
        for name in ["scramIterationCount", "scramSHA256IterationCount"] {
            assert!(settable(name));
            let r = set_parameter(&doc! {"setParameter": 1, name: 12000.7}, &mut c).unwrap();
            assert!(r.contains_key("was"));
            assert_eq!(
                c.server_params.as_ref().unwrap().get(name),
                Some(Bson::Int32(12000))
            );
            let e = set_parameter(&doc! {"setParameter": 1, name: 4999}, &mut c).unwrap_err();
            assert_eq!(
                (e.code, e.errmsg),
                (
                    2,
                    format!(
                        "Invalid value for parameter {name}: 4999 is not greater than or equal to 5000"
                    )
                )
            );
            let e =
                set_parameter(&doc! {"setParameter": 1, name: 1_i64 << 31}, &mut c).unwrap_err();
            assert_eq!(
                e.errmsg,
                format!("Failed validating {name}: Out of bounds coercing to integral value")
            );
        }
        assert_eq!(
            c.server_params.as_ref().unwrap().scram_iterations(),
            (Some(12000), Some(12000))
        );
    }

    /// The aggregation memory budgets (mongod 8.2.11, 2026-10-26; RM-211):
    /// above 0, the `$lookup` one at least 16793600, `internalQueryMaxPushBytes`
    /// an int and the rest longs; and what is set is what `aggregate` reads.
    #[test]
    fn the_memory_budgets_coerce_and_refuse_as_mongod_does() {
        let mut c = ctx();
        let group = "internalDocumentSourceGroupMaxMemoryBytes";
        set_parameter(&doc! {"setParameter": 1, group: 2.7}, &mut c).unwrap();
        assert_eq!(
            c.server_params.as_ref().unwrap().get(group),
            Some(Bson::Int64(2))
        );
        assert_eq!(c.server_params.as_ref().unwrap().budgets().group, 2);
        let e = set_parameter(&doc! {"setParameter": 1, group: 0}, &mut c).unwrap_err();
        assert_eq!(
            e.errmsg,
            format!("Invalid value for parameter {group}: 0 is not greater than 0")
        );
        let push = "internalQueryMaxPushBytes";
        let e = set_parameter(&doc! {"setParameter": 1, push: 1_i64 << 31}, &mut c).unwrap_err();
        assert_eq!(
            e.errmsg,
            format!("Failed validating {push}: Out of bounds coercing to integral value")
        );
        set_parameter(&doc! {"setParameter": 1, push: true}, &mut c).unwrap();
        assert_eq!(
            c.server_params.as_ref().unwrap().get(push),
            Some(Bson::Int32(1))
        );
        let lookup = "internalLookupStageIntermediateDocumentMaxSizeBytes";
        let e = set_parameter(&doc! {"setParameter": 1, lookup: 16_793_599}, &mut c).unwrap_err();
        assert_eq!(
            e.errmsg,
            format!(
                "Invalid value for parameter {lookup}: 16793599 is not greater than or equal to \
                 16793600"
            )
        );
    }

    /// The ingress rate limiter's parameters (mongod 8.2.11, 2026-10-20).
    #[test]
    fn the_ingress_parameters_coerce_and_refuse_as_mongod_does() {
        let mut c = ctx();
        let burst = "ingressConnectionEstablishmentBurstCapacitySecs";
        set_parameter(&doc! {"setParameter": 1, burst: 5}, &mut c).unwrap();
        assert_eq!(
            c.server_params.as_ref().unwrap().get(burst),
            Some(Bson::Double(5.0))
        );
        for (bad, words) in [
            (
                Bson::Int32(0),
                format!("Invalid value for parameter {burst}: 0 is not greater than 0"),
            ),
            (
                Bson::Double(-1.5),
                format!("Invalid value for parameter {burst}: -1.5 is not greater than 0"),
            ),
            (
                Bson::Double(f64::NAN),
                format!("Invalid value for parameter {burst}: nan is not greater than 0"),
            ),
            (
                Bson::Boolean(true),
                format!("Failed validating {burst}: Unable to coerce value to correct type"),
            ),
        ] {
            let e = set_parameter(&doc! {"setParameter": 1, burst: bad}, &mut c).unwrap_err();
            assert_eq!(e.errmsg, words);
        }
        let depth = "ingressConnectionEstablishmentMaxQueueDepth";
        let e = set_parameter(&doc! {"setParameter": 1, depth: -1}, &mut c).unwrap_err();
        assert_eq!(
            e.errmsg,
            format!("Invalid value for parameter {depth}: -1 is not greater than or equal to 0")
        );
        let rate = "ingressConnectionEstablishmentRatePerSec";
        set_parameter(&doc! {"setParameter": 1, rate: 1.9}, &mut c).unwrap();
        assert_eq!(
            c.server_params.as_ref().unwrap().get(rate),
            Some(Bson::Int32(1))
        );
    }

    /// `was` is the previous value of the parameter whose name sorts first.
    #[test]
    fn was_reports_the_parameter_whose_name_sorts_first() {
        let mut c = ctx();
        set_parameter(&doc! {"setParameter": 1, "logLevel": 2}, &mut c).unwrap();
        let r = set_parameter(
            &doc! {"setParameter": 1, "quiet": true, "logLevel": 0},
            &mut c,
        )
        .unwrap();
        assert_eq!(r.get_i32("was"), Ok(2));
    }

    /// The bucket: a full one admits one connection a token; with the
    /// limiter off every connection goes ahead.
    #[test]
    fn the_bucket_admits_a_token_at_a_time() {
        let params = ServerParams::new();
        assert!(params.admit_connection(None, &mut || false));
        params.set(
            "ingressConnectionEstablishmentRateLimiterEnabled",
            Bson::Boolean(true),
        );
        params.set("ingressConnectionEstablishmentRatePerSec", Bson::Int32(1));
        params.set(
            "ingressConnectionEstablishmentBurstCapacitySecs",
            Bson::Double(1.0),
        );
        assert!(params.admit_connection(None, &mut || false));
        assert!(!params.admit_connection(None, &mut || false));
    }

    /// The TTL monitor's two parameters (mongod 8.2.11, 2026-10-10). Both
    /// were "unrecognized", so a test could not shorten the monitor's sleep.
    #[test]
    fn the_ttl_monitor_parameters_are_settable() {
        let mut c = ctx();
        let r = set_parameter(
            &doc! {"setParameter": 1, "ttlMonitorSleepSecs": 1_i32},
            &mut c,
        )
        .unwrap();
        assert_eq!(r.get_i32("was").unwrap(), 60);
        let r = set_parameter(
            &doc! {"setParameter": 1, "ttlMonitorEnabled": false},
            &mut c,
        )
        .unwrap();
        assert!(r.get_bool("was").unwrap());

        let e = set_parameter(
            &doc! {"setParameter": 1, "ttlMonitorSleepSecs": "x"},
            &mut c,
        )
        .unwrap_err();
        assert_eq!(e.code, 2);
        assert_eq!(
            e.errmsg,
            "Failed validating ttlMonitorSleepSecs: Unable to coerce value to integral type"
        );
        let e = set_parameter(
            &doc! {"setParameter": 1, "ttlMonitorSleepSecs": 0_i32},
            &mut c,
        )
        .unwrap_err();
        assert_eq!(e.code, 2);
        assert_eq!(
            e.errmsg,
            "Invalid value for parameter ttlMonitorSleepSecs: 0 is not greater than 0"
        );
    }

    #[test]
    fn unrecognized_parameter_is_invalid_options() {
        let mut c = ctx();
        let e = set_parameter(&doc! {"setParameter": 1, "nope": 1_i32}, &mut c).unwrap_err();
        assert_eq!(e.code, 72);
        assert_eq!(
            e.errmsg,
            "attempted to set unrecognized parameter [nope], use help:true to see options "
        );
    }

    #[test]
    fn startup_only_parameter_is_illegal_operation_not_unrecognized() {
        // 72 would claim the parameter does not exist, which `getParameter`
        // reporting it would immediately contradict.
        let mut c = ctx();
        let e = set_parameter(
            &doc! {"setParameter": 1, "enableTestCommands": true},
            &mut c,
        )
        .unwrap_err();
        assert_eq!(e.code, 20);
        assert_eq!(
            e.errmsg,
            "not allowed to change [enableTestCommands] at runtime"
        );
    }

    #[test]
    fn the_session_envelope_is_not_mistaken_for_a_parameter() {
        // pymongo attaches `lsid` to every command; before this filter existed
        // that made EVERY real driver call fail with "unrecognized parameter
        // [lsid]" while a unit test built from a bare document passed.
        let mut c = ctx();
        let r = set_parameter(
            &doc! {
                "setParameter": 1,
                "logLevel": 2_i32,
                "lsid": doc! {"id": "x"},
                "$db": "admin",
                "$clusterTime": doc! {},
                "writeConcern": doc! {"w": 1_i32},
            },
            &mut c,
        )
        .expect("the envelope must be ignored");
        assert_eq!(r.get_i32("was").unwrap(), 0);
        assert_eq!(
            c.server_params.as_ref().unwrap().get("logLevel"),
            Some(Bson::Int32(2))
        );
    }

    #[test]
    fn an_envelope_only_call_still_reports_no_option_found() {
        // ... and the envelope must not be counted as "a parameter was named".
        let mut c = ctx();
        let e =
            set_parameter(&doc! {"setParameter": 1, "lsid": doc! {"id": "x"}}, &mut c).unwrap_err();
        assert_eq!(e.code, 72);
        assert_eq!(
            e.errmsg,
            "no option found to set, use help:true to see options "
        );
    }

    #[test]
    fn no_parameter_named_at_all() {
        let mut c = ctx();
        let e = set_parameter(&doc! {"setParameter": 1}, &mut c).unwrap_err();
        assert_eq!(e.code, 72);
        assert_eq!(
            e.errmsg,
            "no option found to set, use help:true to see options "
        );
    }

    #[test]
    fn wrong_type_is_bad_value_and_renders_the_element_shell_style() {
        // The exact strings mongod 8.2.11 emits, measured 2026-09-29 -- the
        // spacing inside the array and document braces included.
        for (value, rendered) in [
            (Bson::String("nope".into()), "logLevel: \"nope\""),
            (
                Bson::Array(vec![Bson::Int32(1), Bson::Int32(2)]),
                "logLevel: [ 1, 2 ]",
            ),
            (Bson::Document(doc! {"a": 1_i32}), "logLevel: { a: 1 }"),
            (Bson::Null, "logLevel: null"),
        ] {
            let mut c = ctx();
            let e =
                set_parameter(&doc! {"setParameter": 1, "logLevel": value}, &mut c).unwrap_err();
            assert_eq!(e.code, 2);
            // The parameter name really does appear TWICE -- once in the
            // sentence and once as the rendered element's key.
            assert_eq!(e.errmsg, format!("Invalid value for logLevel: {rendered}"));
        }
    }

    #[test]
    fn log_level_coerces_and_clamps_rather_than_refusing() {
        // Every one of these is ACCEPTED by mongod; the obvious guess (an int
        // parameter takes only ints) is wrong four ways.
        for (input, stored) in [
            (Bson::Int32(3), 3_i32),
            (Bson::Double(1.9), 1),  // truncates toward zero
            (Bson::Double(-0.5), 0), // ... so a small negative lands on zero
            (Bson::Boolean(true), 1),
            (Bson::Boolean(false), 0),
            (Bson::Int32(6), 5), // clamped, not refused
            (Bson::Int32(99), 5),
        ] {
            let mut c = ctx();
            set_parameter(&doc! {"setParameter": 1, "logLevel": input.clone()}, &mut c)
                .unwrap_or_else(|e| panic!("{input:?} should be accepted: {}", e.errmsg));
            assert_eq!(
                c.server_params.as_ref().unwrap().get("logLevel"),
                Some(Bson::Int32(stored)),
                "input {input:?}"
            );
        }
    }

    #[test]
    fn a_negative_log_level_that_does_not_truncate_to_zero_is_refused() {
        let mut c = ctx();
        let e = set_parameter(&doc! {"setParameter": 1, "logLevel": -1_i32}, &mut c).unwrap_err();
        assert_eq!(e.code, 2);
        assert_eq!(e.errmsg, "Invalid value for logLevel: logLevel: -1");
    }

    #[test]
    fn a_bool_parameter_accepts_every_type_and_stores_truthiness() {
        // mongod refuses NOTHING here -- an empty string, an array and a
        // document are all true; only false / null / 0 / 0.0 are false.
        for (input, stored) in [
            (Bson::Boolean(true), true),
            (Bson::Boolean(false), false),
            (Bson::Int32(1), true),
            (Bson::Int32(0), false),
            (Bson::Double(0.0), false),
            (Bson::String("yes".into()), true),
            (Bson::String(String::new()), true),
            (Bson::Null, false),
            (Bson::Array(vec![Bson::Int32(1)]), true),
            (Bson::Document(doc! {"a": 1_i32}), true),
        ] {
            let mut c = ctx();
            set_parameter(&doc! {"setParameter": 1, "quiet": input.clone()}, &mut c)
                .unwrap_or_else(|e| panic!("{input:?} should be accepted: {}", e.errmsg));
            assert_eq!(
                c.server_params.as_ref().unwrap().get("quiet"),
                Some(Bson::Boolean(stored)),
                "input {input:?}"
            );
        }
    }

    #[test]
    fn only_on_the_admin_database() {
        let mut c = ctx();
        c.db_name = "test".to_string();
        let e = set_parameter(&doc! {"setParameter": 1, "logLevel": 0_i32}, &mut c).unwrap_err();
        assert_eq!(e.code, 13);
        assert_eq!(
            e.errmsg,
            "setParameter may only be run against the admin database."
        );
    }

    #[test]
    fn a_bad_name_in_a_batch_changes_nothing() {
        // mongod validates the whole batch first; a partially applied set would
        // leave the server in a state the client never asked for.
        let mut c = ctx();
        let e = set_parameter(
            &doc! {"setParameter": 1, "logLevel": 4_i32, "nope": 1_i32},
            &mut c,
        )
        .unwrap_err();
        assert_eq!(e.code, 72);
        assert_eq!(c.server_params.as_ref().unwrap().get("logLevel"), None);
    }

    #[test]
    fn notablescan_is_read_without_the_lock() {
        let mut c = ctx();
        let params = c.server_params.clone().unwrap();
        assert!(!params.notablescan());
        let r = set_parameter(&doc! {"setParameter": 1, "notablescan": "yes"}, &mut c).unwrap();
        assert!(!r.get_bool("was").unwrap());
        assert!(params.notablescan());
        assert_eq!(params.get("notablescan"), Some(Bson::Boolean(true)));
        set_parameter(&doc! {"setParameter": 1, "notablescan": Bson::Null}, &mut c).unwrap();
        assert!(!params.notablescan());
    }

    #[test]
    fn overlay_shows_the_changed_value_to_get_parameter() {
        let mut c = ctx();
        set_parameter(&doc! {"setParameter": 1, "quiet": true}, &mut c).unwrap();
        let mut params = crate::serverinfo::known_params(false);
        c.server_params.as_ref().unwrap().overlay(&mut params);
        assert!(params.get_bool("quiet").unwrap());
    }

    /// `buildInfoAuthMode` takes mongod 8.2.11's two values and refuses
    /// the rest in its words, at runtime and at startup (2026-12-06, RM-965).
    #[test]
    fn build_info_auth_mode_takes_mongods_values() {
        let mut c = ctx();
        let set = |c: &mut CommandContext, v: Bson| {
            set_parameter(&doc! {"setParameter": 1, "buildInfoAuthMode": v}, c)
                .map(|r| r.get("was").cloned())
                .map_err(|e| e.errmsg)
        };
        assert_eq!(
            set(&mut c, Bson::String("allowedPreAuth".into())),
            Ok(Some(Bson::String("requiresAuth".into())))
        );
        let enum_err = |shown: &str| {
            Err(format!(
                "Invalid value for Server Parameter: 'buildInfoAuthMode' :: caused by :: \
                 Enumeration value '{shown}' for field 'buildInfoAuthMode' is not a valid value."
            ))
        };
        assert_eq!(set(&mut c, Bson::String("bogus".into())), enum_err("bogus"));
        assert_eq!(set(&mut c, Bson::Int32(5)), enum_err("5"));
        assert_eq!(set(&mut c, Bson::Double(1.5)), enum_err("1.500000"));
        assert_eq!(
            set(&mut c, Bson::Boolean(true)),
            Err(
                "Unsupported type bool (value: 'buildInfoAuthMode: true') for setParameter: \
                 buildInfoAuthMode"
                    .to_string()
            )
        );
        assert_eq!(
            parse_startup_parameter("buildInfoAuthMode=bogus", false, &[]),
            Err(
                "Bad value for parameter \"buildInfoAuthMode\": Invalid value for Server \
                 Parameter: 'buildInfoAuthMode' :: caused by :: Enumeration value 'bogus' for \
                 field 'buildInfoAuthMode' is not a valid value."
                    .to_string()
            )
        );
        assert_eq!(
            parse_startup_parameter("buildInfoAuthMode=allowedPreAuth", false, &[]),
            Ok((
                "buildInfoAuthMode".to_string(),
                Bson::String("allowedPreAuth".into())
            ))
        );
    }

    /// `--setParameter` refuses as mongod 8.2.11 refuses at startup
    /// (measured 2026-10-27).
    /// Execution control's parameters at startup (mongod 8.2.11, measured
    /// 2026-11-09): each refusal in mongod's words, the probing
    /// concurrencies checked against the values given before them, and the
    /// concurrencies' floor of 5 lifted with test commands.
    #[test]
    fn execution_parameters_parse_and_refuse_at_startup_as_mongod_does() {
        let parse = |arg: &str| parse_startup_parameter(arg, false, &[]);
        let bad = |name: &str, why: &str| Err(format!("Bad value for parameter \"{name}\": {why}"));
        assert_eq!(
            parse("storageEngineConcurrencyAdjustmentAlgorithm=bogus"),
            bad(
                "storageEngineConcurrencyAdjustmentAlgorithm",
                "Enumeration value 'bogus' for field 'storageEngineConcurrencyAdjustmentAlgorithm' \
                 is not a valid value."
            )
        );
        assert_eq!(
            parse("storageEngineConcurrencyAdjustmentIntervalMillis=5"),
            bad(
                "storageEngineConcurrencyAdjustmentIntervalMillis",
                "Invalid value for parameter storageEngineConcurrencyAdjustmentIntervalMillis: 5 \
                 is not greater than or equal to 10"
            )
        );
        assert_eq!(
            parse("throughputProbingMinConcurrency=0"),
            bad(
                "throughputProbingMinConcurrency",
                "Throughput probing minimum concurrency cannot be less than 1"
            )
        );
        assert_eq!(
            parse("throughputProbingInitialConcurrency=2"),
            bad(
                "throughputProbingInitialConcurrency",
                "Throughput probing initial concurrency cannot be less than minimum concurrency"
            )
        );
        assert_eq!(
            parse("throughputProbingInitialConcurrency=500"),
            bad(
                "throughputProbingInitialConcurrency",
                "Throughput probing initial concurrency cannot be greater than maximum concurrency"
            )
        );
        assert_eq!(
            parse("throughputProbingMinConcurrency=200"),
            bad(
                "throughputProbingMinConcurrency",
                "Throughput probing minimum concurrency cannot be greater than maximum concurrency"
            )
        );
        assert_eq!(
            parse("delinquentAcquisitionIntervalMillis=5"),
            bad(
                "delinquentAcquisitionIntervalMillis",
                "Invalid value for parameter delinquentAcquisitionIntervalMillis: 5 is not \
                 greater than or equal to 10"
            )
        );
        assert_eq!(
            parse("storageEngineConcurrentWriteTransactions=3"),
            bad(
                "storageEngineConcurrentWriteTransactions",
                "Concurrent write transactions limit must be greater than or equal to 5."
            )
        );
        assert_eq!(
            parse("storageEngineConcurrentWriteTransactions=x"),
            bad(
                "storageEngineConcurrentWriteTransactions",
                "Did not consume whole string."
            )
        );
        assert_eq!(
            parse("throughputProbingStepMultiple=x"),
            bad(
                "throughputProbingStepMultiple",
                "Did not consume any digits"
            )
        );
        assert_eq!(
            parse("throughputProbingStepMultiple=0.9"),
            bad(
                "throughputProbingStepMultiple",
                "Invalid value for parameter throughputProbingStepMultiple: 0.9 is not less \
                 than or equal to 0.5"
            )
        );
        assert_eq!(
            parse("throughputProbingReadWriteRatio=2"),
            bad(
                "throughputProbingReadWriteRatio",
                "Invalid value for parameter throughputProbingReadWriteRatio: 2 is not less \
                 than or equal to 1"
            )
        );
        assert_eq!(
            parse("throughputProbingMaxConcurrency=2"),
            bad(
                "throughputProbingMaxConcurrency",
                "Throughput probing maximum concurrency cannot be less than minimum concurrency"
            )
        );
        // Accepted, in mongod's types.
        assert_eq!(
            parse("throughputProbingStepMultiple=1e-1"),
            Ok((
                "throughputProbingStepMultiple".to_string(),
                Bson::Double(0.1)
            ))
        );
        assert_eq!(
            parse("wiredTigerConcurrentWriteTransactions=10"),
            Ok((
                "wiredTigerConcurrentWriteTransactions".to_string(),
                Bson::Int32(10)
            ))
        );
        // Test commands lift the floor; an earlier minimum moves the bound.
        assert!(
            parse_startup_parameter("storageEngineConcurrentWriteTransactions=3", true, &[])
                .is_ok()
        );
        let earlier = [(
            "throughputProbingMinConcurrency".to_string(),
            Bson::Int32(2),
        )];
        assert!(
            parse_startup_parameter("throughputProbingMaxConcurrency=2", false, &earlier).is_ok()
        );
    }

    /// A concurrency given at startup fixes the pools, and mongod then
    /// reports the algorithm as fixed (measured 8.2.11, 2026-11-09).
    #[test]
    fn a_startup_concurrency_reports_the_algorithm_as_fixed() {
        let params = ServerParams::new();
        params.set_startup("storageEngineConcurrentWriteTransactions", Bson::Int32(10));
        let control = params.start_execution_control(None);
        assert!(control.supports_runtime_size_adjustment());
        assert_eq!(
            params.get("storageEngineConcurrencyAdjustmentAlgorithm"),
            Some(Bson::String("fixedConcurrentTransactions".into()))
        );
        assert_eq!(
            params.get("wiredTigerConcurrentWriteTransactions"),
            Some(Bson::Int32(10))
        );
    }

    /// The SBE `$group`'s budget at startup: a long above 0, refused in
    /// mongod 8.2.11's words (measured 2026-11-18, RM-612).
    #[test]
    fn the_sbe_group_budget_is_a_positive_long_at_startup() {
        let n = SBE_GROUP_BUDGET;
        assert_eq!(
            parse_startup_parameter(&format!("{n}=50000"), false, &[]),
            Ok((n.to_string(), Bson::Int64(50_000)))
        );
        for (value, why) in [
            ("abc", "Did not consume whole string.".to_string()),
            ("1.5", "Did not consume whole string.".to_string()),
            (
                "0",
                format!("Invalid value for parameter {n}: 0 is not greater than 0"),
            ),
            (
                "-1",
                format!("Invalid value for parameter {n}: -1 is not greater than 0"),
            ),
        ] {
            assert_eq!(
                parse_startup_parameter(&format!("{n}={value}"), false, &[]),
                Err(format!("Bad value for parameter \"{n}\": {why}")),
                "{value}"
            );
        }
    }

    /// The idle bucket expiry's parameters at startup (mongod 8.2.11,
    /// measured 2026-11-27, RM-711): the threshold a long of any sign, the
    /// count per attempt an int of at least 2.
    #[test]
    fn the_idle_bucket_expiry_parameters_parse_at_startup_as_mongod_does() {
        let threshold = "timeseriesIdleBucketExpiryMemoryUsageThreshold";
        let count = "timeseriesIdleBucketExpiryMaxCountPerAttempt";
        assert_eq!(
            parse_startup_parameter(&format!("{threshold}=30000"), false, &[]),
            Ok((threshold.to_string(), Bson::Int64(30_000)))
        );
        assert_eq!(
            parse_startup_parameter(&format!("{threshold}=-3"), false, &[]),
            Ok((threshold.to_string(), Bson::Int64(-3)))
        );
        assert_eq!(
            parse_startup_parameter(&format!("{count}=7"), false, &[]),
            Ok((count.to_string(), Bson::Int32(7)))
        );
        for (name, value, why) in [
            (threshold, "abc", "Did not consume whole string."),
            (threshold, "2.5", "Did not consume whole string."),
            (count, "abc", "Did not consume whole string."),
            (count, "99999999999", "Overflow"),
        ] {
            assert_eq!(
                parse_startup_parameter(&format!("{name}={value}"), false, &[]),
                Err(format!("Bad value for parameter \"{name}\": {why}")),
                "{name}={value}"
            );
        }
        assert_eq!(
            parse_startup_parameter(&format!("{count}=1"), false, &[]),
            Err(format!(
                "Bad value for parameter \"{count}\": Invalid value for parameter {count}: 1 is not greater than or equal to 2"
            ))
        );
        // The count is startup only: a client may not change it.
        assert!(!settable(count));
        assert!(settable(threshold));
    }

    /// mongod 8.2.11's `--setParameter` whole numbers (measured
    /// 2026-12-01, RM-844): the base is inferred, and a 64-bit overflow is
    /// reported before what is left over, an int's after it.
    #[test]
    fn a_startup_integer_is_read_as_mongods_number_parser_reads_it() {
        const REST: &str = "Did not consume whole string.";
        for (raw, want) in [
            ("86400000", Ok(86_400_000)),
            ("-0", Ok(0)),
            ("+5", Ok(5)),
            ("00", Ok(0)),
            ("010", Ok(8)),
            ("-010", Ok(-8)),
            ("0x10", Ok(16)),
            ("+0x10", Ok(16)),
            ("0X1f", Ok(31)),
            ("2147483647", Ok(i32::MAX)),
            ("", Err("No digits")),
            ("-", Err("No digits")),
            ("+", Err("No digits")),
            ("0x", Err(REST)),
            ("0x-5", Err(REST)),
            ("08", Err(REST)),
            ("+-5", Err(REST)),
            ("--5", Err(REST)),
            ("abc", Err(REST)),
            ("1.5", Err(REST)),
            (" 5", Err(REST)),
            ("5 ", Err(REST)),
            ("99999999999x", Err(REST)),
            ("99999999999999999999x", Err("Overflow")),
            ("2147483648", Err("Overflow")),
            ("-99999999999", Err("Overflow")),
        ] {
            assert_eq!(startup_integer::<i32>(raw), want, "{raw:?}");
        }
        assert_eq!(startup_integer("9223372036854775807"), Ok(i64::MAX));
        assert_eq!(
            startup_integer::<i64>("-9223372036854775809"),
            Err("Overflow")
        );
    }

    #[test]
    fn a_startup_umask_is_the_others_bits_alone() {
        let parse = |v: &str| parse_startup_parameter(&format!("{PROCESS_UMASK}={v}"), false, &[]);
        for (value, mask) in [
            ("027", 0o27),
            ("0027", 0o27),
            ("23", 0o23),
            ("", 0),
            ("-0", 0),
            (" +7", 7),
        ] {
            let parsed = parse(value).unwrap();
            assert_eq!(parsed.1, Bson::Int32(mask));
            assert_eq!(startup_umask(&[parsed]), Some(mask));
        }
        for (value, why) in [
            ("177", "'177' attempted to set invalid umask bits"),
            ("-1", "'-1' attempted to set invalid umask bits"),
            (" ", "' ' is not a valid octal value"),
            ("8", "'8' is not a valid octal value"),
            ("abc", "'abc' is not a valid octal value"),
        ] {
            assert_eq!(
                parse(value),
                Err(format!(
                    "Bad value for parameter \"{PROCESS_UMASK}\": {why}"
                ))
            );
        }
        assert_eq!(startup_umask(&[]), Some(0o77));
        let honor =
            parse_startup_parameter(&format!("{HONOR_SYSTEM_UMASK}=1"), false, &[]).unwrap();
        assert_eq!(startup_umask(std::slice::from_ref(&honor)), None);
        assert!(parse_startup_parameter(&format!("{PROCESS_UMASK}=027"), false, &[honor]).is_err());
    }

    #[test]
    fn startup_parameters_parse_and_refuse_as_mongod_does() {
        assert_eq!(
            parse_startup_parameter("logicalSessionRefreshMillis=0", false, &[]),
            Ok(("logicalSessionRefreshMillis".to_string(), Bson::Int32(0)))
        );
        assert_eq!(
            parse_startup_parameter("disableLogicalSessionCacheRefresh=1", false, &[]),
            Ok((
                "disableLogicalSessionCacheRefresh".to_string(),
                Bson::Boolean(true)
            ))
        );
        assert_eq!(
            parse_startup_parameter("foo=1", false, &[]),
            Err("Unknown --setParameter 'foo'".to_string())
        );
        assert_eq!(
            parse_startup_parameter("logicalSessionRefreshMillis=abc", false, &[]),
            Err(
                "Bad value for parameter \"logicalSessionRefreshMillis\": Did not consume \
                 whole string."
                    .to_string()
            )
        );
        assert_eq!(
            parse_startup_parameter("disableLogicalSessionCacheRefresh=yes", false, &[]),
            Err(
                "Bad value for parameter \"disableLogicalSessionCacheRefresh\": Value is not \
                 a valid boolean"
                    .to_string()
            )
        );
        let check = crate::accepted::PARAMETER;
        assert_eq!(
            parse_startup_parameter(&format!("{check}=1"), false, &[]),
            Ok((check.to_string(), Bson::Boolean(true)))
        );
        // A parameter mongod has that this server takes only at runtime.
        assert!(parse_startup_parameter("notablescan=1", false, &[])
            .unwrap_err()
            .contains("does not take"));
    }

    #[test]
    fn the_batched_delete_targets_parse_at_startup_as_mongod_does() {
        // RM-896, measured on mongod 8.2.11 (2026-11-30).
        let parse = |arg: &str| parse_startup_parameter(arg, false, &[]);
        assert_eq!(
            parse("batchedDeletesTargetBatchTimeMS=3000000000"),
            Ok((BATCH_TIME_MS.to_string(), Bson::Int64(3_000_000_000)))
        );
        for (name, value, why) in [
            (BATCH_TIME_MS, "", "No digits".to_string()),
            (
                BATCH_TIME_MS,
                "1.5",
                "Did not consume whole string.".to_string(),
            ),
            (
                BATCH_DOCS,
                "-1",
                format!(
                    "Invalid value for parameter {BATCH_DOCS}: -1 is not greater than or equal to 0"
                ),
            ),
            (
                STAGED_DOC_BYTES,
                "3000000000",
                format!(
                    "Invalid value for parameter {STAGED_DOC_BYTES}: 3000000000 is not less \
                     than or equal to 2147483647"
                ),
            ),
            (
                STAGED_DOC_BYTES,
                "99999999999999999999",
                "Overflow".to_string(),
            ),
        ] {
            assert_eq!(
                parse(&format!("{name}={value}")),
                Err(format!("Bad value for parameter \"{name}\": {why}"))
            );
        }
        let params = ServerParams::new();
        params.set_startup(BATCH_DOCS, Bson::Int64(3));
        let targets = params.batched_delete_targets();
        assert_eq!((targets.batch_docs, targets.batch_time_ms), (3, 5));
        assert!(targets.user_multi_deletes);
        // RM-914, measured on mongod 8.2.11 (2026-12-01).
        assert_eq!(
            parse("batchUserMultiDeletes=2"),
            Err(
                "Bad value for parameter \"batchUserMultiDeletes\": Value is not a valid boolean"
                    .to_string()
            )
        );
        let (name, value) = parse("batchUserMultiDeletes=false").unwrap();
        params.set_startup(&name, value);
        assert!(!params.batched_delete_targets().user_multi_deletes);
    }

    #[test]
    fn the_ftdc_schedule_parses_at_startup_as_mongod_does() {
        // mongod 8.2.11, 2026-11-30.
        for (name, min) in [
            ("diagnosticDataCollectionMetadataCaptureFrequency", 1),
            ("diagnosticDataCollectionPeriodMillis", 100),
        ] {
            let parse = |v: &str| parse_startup_parameter(&format!("{name}={v}"), false, &[]);
            assert_eq!(parse("+250"), Ok((name.to_string(), Bson::Int32(250))));
            let low = |n: i32| {
                format!(
                    "Invalid value for parameter {name}: {n} is not greater than or equal to {min}"
                )
            };
            for (value, why) in [
                ("0", low(0)),
                ("-5", low(-5)),
                ("1.5", "Did not consume whole string.".to_string()),
                ("x", "Did not consume whole string.".to_string()),
                ("", "No digits".to_string()),
                ("99999999999", "Overflow".to_string()),
            ] {
                assert_eq!(
                    parse(value),
                    Err(format!("Bad value for parameter \"{name}\": {why}"))
                );
            }
        }
    }

    #[test]
    fn startup_values_are_what_get_parameter_reports() {
        let params = ServerParams::new();
        params.set_startup("logicalSessionRefreshMillis", Bson::Int32(1000));
        assert_eq!(params.number("logicalSessionRefreshMillis", 300_000), 1000);
        assert_eq!(params.number("localLogicalSessionTimeoutMinutes", 30), 30);
        assert!(!params.flag("disableLogicalSessionCacheRefresh", false));
        let mut known = crate::serverinfo::known_params(false);
        params.overlay(&mut known);
        assert_eq!(known.get_i32("logicalSessionRefreshMillis"), Ok(1000));
    }
}
