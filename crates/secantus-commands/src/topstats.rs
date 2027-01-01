//! Per-namespace operation accounting for the `top` command.
//!
//! `top` reports, per `db.collection`, how much time and how many operations
//! each category of work took. Before this existed every `{time, count}` was a
//! hard zero, so `mongotop` rendered an idle server no matter the load.
//!
//! mongod keeps one record per collection for `top` and for `$collStats`'
//! `latencyStats`, and adds to it for each ACCESS an operation makes to a
//! collection (`AutoStatsTracker`, `Top::record`), so neither counts
//! commands. Measured on mongod 8.2.11 (2026-12-01):
//!
//! - an `insert` is one access whatever its documents; an `update` or
//!   `delete` is one for each statement it reaches, in a `bulkWrite` too;
//! - an `aggregate` is one for each collection it reads (a view and the
//!   collection beneath it, a `$lookup`'s), over once it starts running, so
//!   a `$collStats` counts itself and no pipeline's run is timed; a `find`,
//!   `count` or `distinct` of a view is one more of the view;
//! - `aggregate`, `count`, `distinct` and `findAndModify` are in `top`'s
//!   `commands`; a `$merge` is an `update` (or `insert`) of its target;
//! - a command that does not parse makes none, one that fails later does;
//! - a collection's record ends with it: dropped, renamed, or replaced.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use crate::status::OpKind;

/// The nine sections mongod reports per namespace, in its own order.
pub const TOP_SECTIONS: [&str; 9] = [
    "total",
    "readLock",
    "writeLock",
    "queries",
    "getmore",
    "insert",
    "update",
    "remove",
    "commands",
];

/// What one access to a collection counts as: its section, and the lock it
/// took (`compact` and `create` count neither kind).
pub type Counted = (&'static str, Option<&'static str>);

pub const INSERT: Counted = ("insert", Some("writeLock"));
pub const UPDATE: Counted = ("update", Some("writeLock"));
pub const REMOVE: Counted = ("remove", Some("writeLock"));

/// What a command's own access counts as, for the commands that make one
/// access each, of the collection they name. `None` for the rest: `insert`,
/// `update`, `delete` and `aggregate` (and the `bulkWrite` and `$merge` that
/// run them) count where they make each access, and mongod counts none of
/// `validate`, `dataSize`, `drop`, `renameCollection`, `convertToCapped`.
fn command_access(name: &str) -> Option<Counted> {
    Some(match name {
        "find" => ("queries", Some("readLock")),
        "getMore" => ("getmore", Some("readLock")),
        "count"
        | "distinct"
        | "listIndexes"
        | "collStats"
        | "collstats"
        | "explain"
        | "mapReduce"
        | "mapreduce"
        | "planCacheClear"
        | "planCacheListFilters"
        | "planCacheSetFilter"
        | "planCacheClearFilters" => ("commands", Some("readLock")),
        "findAndModify" | "findandmodify" | "createIndexes" | "dropIndexes" | "deleteIndexes" => {
            ("commands", Some("writeLock"))
        }
        // mongod counts `collMod` under neither lock; that this server counts
        // it as a write is a scope decision (`tasks/backlog-rust-mongodb.md`).
        "collMod" => ("commands", Some("writeLock")),
        "compact" | "create" => ("commands", None),
        _ => return None,
    })
}

/// The collection a command acts on, or `None` when it isn't namespaced.
///
/// For most commands the first key's value IS the collection name. `getMore` is
/// the exception (its value is the cursor id, the namespace rides in
/// `collection`), and `explain` nests the command it explains one level down.
pub fn namespace_target<'a>(name: &str, doc: &'a bson::Document) -> Option<&'a str> {
    match name {
        "getMore" => doc.get_str("collection").ok(),
        "explain" => doc
            .get_document("explain")
            .ok()
            .and_then(|inner| inner.iter().next())
            .and_then(|(_, v)| v.as_str()),
        _ => doc.get_str(name).ok(),
    }
    .filter(|s| !s.is_empty())
}

/// The command this thread is running, for the accesses it makes.
#[derive(Clone)]
struct Running {
    stats: Arc<TopStats>,
    /// Which latency histogram its accesses go to, whatever each one does:
    /// the update a `$merge` makes is a read there (mongod's
    /// `Command::ReadWriteType`).
    kind: OpKind,
    /// What its reads of collections count as.
    reads: Counted,
}

thread_local! {
    static RUNNING: std::cell::RefCell<Option<Running>> = const { std::cell::RefCell::new(None) };
}

/// Makes a command the thread's running one until dropped.
pub struct RunningScope(Option<Running>);

impl Drop for RunningScope {
    fn drop(&mut self) {
        let previous = self.0.take();
        RUNNING.with(|r| *r.borrow_mut() = previous);
    }
}

/// Run `name`, counting its accesses in `stats`.
pub fn enter(stats: Option<&Arc<TopStats>>, name: &str) -> RunningScope {
    let running = stats.map(|stats| Running {
        stats: stats.clone(),
        kind: OpKind::of(name),
        reads: match name {
            "find" => ("queries", Some("readLock")),
            _ => ("commands", Some("readLock")),
        },
    });
    RunningScope(RUNNING.with(|r| r.replace(running)))
}

/// Count nothing until dropped: the server's own reads, not the command's.
pub fn uncounted() -> RunningScope {
    RunningScope(RUNNING.with(|r| r.take()))
}

/// An access to collections, counted against each when dropped, as mongod's
/// `AutoStatsTracker` counts one (so an access that fails counts).
#[must_use]
pub struct Access(Option<(Running, Vec<String>, Counted, std::time::Instant)>);

impl Drop for Access {
    fn drop(&mut self) {
        if let Some((running, namespaces, counted, started)) = self.0.take() {
            let micros = started.elapsed().as_micros().min(i64::MAX as u128) as i64;
            for ns in &namespaces {
                running.stats.record(ns, counted, running.kind, micros);
            }
        }
    }
}

fn begin(
    counted: impl Fn(&Running) -> Counted,
    namespaces: impl FnOnce() -> Vec<String>,
) -> Access {
    Access(RUNNING.with(|r| r.borrow().clone()).map(|running| {
        let counted = counted(&running);
        (running, namespaces(), counted, std::time::Instant::now())
    }))
}

/// One access to `db.coll`.
pub fn access(db: &str, coll: &str, counted: Counted) -> Access {
    begin(|_| counted, || vec![format!("{db}.{coll}")])
}

/// One read of `db.coll` by the running command.
pub fn read(db: &str, coll: &str) -> Access {
    begin(|r| r.reads, || vec![format!("{db}.{coll}")])
}

/// One read by the running command of each of the namespaces that
/// `namespaces` gives (not called when nothing is counted).
pub fn reads(namespaces: impl FnOnce() -> Vec<String>) -> Access {
    begin(|r| r.reads, namespaces)
}

/// The running command's own access, if it is one that makes one
/// ([`command_access`]).
pub fn command(
    name: &str,
    doc: &bson::Document,
    db: &str,
    storage: Option<&dyn crate::storage::Storage>,
) -> Option<Access> {
    let counted = command_access(name)?;
    let coll = namespace_target(name, doc)?;
    let exists = || storage.is_some_and(|s| s.collection_exists(db, coll).unwrap_or(false));
    match name {
        // mongod's explain of a write, and a `create` of what is there
        // already, count no access; `aggregate`'s explain counts its own.
        "explain" => {
            let inner = doc.get_document("explain").ok()?.keys().next()?;
            if !matches!(inner.as_str(), "find" | "count" | "distinct") {
                return None;
            }
        }
        "create" if exists() => return None,
        // Nor do these of a collection that is not there.
        "dropIndexes" | "deleteIndexes" | "collMod" if !exists() => return None,
        // mongod parses its query before it takes the collection, where
        // `count` and `distinct` parse theirs after.
        "findAndModify" | "findandmodify"
            if doc
                .get_document("query")
                .is_ok_and(|q| secantus_core::query::parse_refusal(q).is_some()) =>
        {
            return None;
        }
        _ => {}
    }
    Some(access(db, coll, counted))
}

/// `db.coll` was dropped, or renamed away or over: its counts start again
/// (mongod's `Top::collectionDropped`).
pub fn dropped(db: &str, coll: &str) {
    RUNNING.with(|r| {
        if let Some(running) = r.borrow().as_ref() {
            running.stats.forget(&format!("{db}.{coll}"));
        }
    });
}

/// mongod's `OperationLatencyHistogram` has 51 buckets. Their lower bounds in
/// microseconds: 0, the powers of two from 2 to 2^40, and half-way between
/// each from 2^11 to 2^21.
const BUCKETS: usize = 51;

fn bucket_bound(bucket: usize) -> i64 {
    match bucket {
        0 => 0,
        1..=10 => 1 << bucket,
        11..=30 => {
            let (power, half) = (11 + (bucket - 11) / 2, (bucket - 11) % 2);
            (1_i64 << power) + half as i64 * (1_i64 << (power - 1))
        }
        _ => 1 << (bucket - 10),
    }
}

fn bucket_of(micros: i64) -> usize {
    (1..BUCKETS)
        .rev()
        .find(|b| bucket_bound(*b) <= micros)
        .unwrap_or(0)
}

/// What a report of a [`Latency`] says of its buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Buckets {
    Omitted,
    All,
    /// `slowBuckets`: the buckets at or above this `slowms` as one, which
    /// says one more than the bound of the first of them that is filled.
    MergedFrom(i32),
}

/// A latency histogram: a collection's, or a reading of a server-wide one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Latency {
    total: Slot,
    buckets: [i64; BUCKETS],
}

impl Default for Latency {
    fn default() -> Self {
        Latency {
            total: Slot::default(),
            buckets: [0; BUCKETS],
        }
    }
}

impl Latency {
    pub fn report(&self, buckets: Buckets) -> bson::Document {
        let mut out = bson::Document::new();
        if buckets != Buckets::Omitted {
            // mongod 8.2.11 compares unsigned: a negative `slowms` merges
            // nothing.
            let slow = match buckets {
                Buckets::MergedFrom(ms) => u64::try_from(ms).map_or(u64::MAX, |ms| ms * 1000),
                _ => u64::MAX,
            };
            let mut filled: Vec<bson::Document> = Vec::new();
            let mut merged: Option<(i64, i64)> = None;
            for (b, &count) in self.buckets.iter().enumerate().filter(|(_, n)| **n > 0) {
                let bound = bucket_bound(b);
                if (bound as u64) < slow {
                    filled.push(bson::doc! {"micros": bound, "count": count});
                } else {
                    merged.get_or_insert((bound + 1, 0)).1 += count;
                }
            }
            if let Some((micros, count)) = merged {
                filled.push(bson::doc! {"micros": micros, "count": count});
            }
            out.insert("histogram", filled);
        }
        out.insert("latency", self.total.micros);
        out.insert("ops", self.total.count);
        // Queryable encryption is an Enterprise feature: nothing is ever
        // counted here on a Community mongod either.
        out.insert("queryableEncryptionLatencyMicros", 0_i64);
        out
    }
}

/// A server-wide latency histogram, which commands add to without a lock.
#[derive(Debug)]
pub struct AtomicLatency {
    micros: AtomicI64,
    ops: AtomicI64,
    buckets: [AtomicI64; BUCKETS],
}

impl Default for AtomicLatency {
    fn default() -> Self {
        AtomicLatency {
            micros: AtomicI64::new(0),
            ops: AtomicI64::new(0),
            buckets: std::array::from_fn(|_| AtomicI64::new(0)),
        }
    }
}

impl AtomicLatency {
    pub fn record(&self, micros: i64) {
        self.micros.fetch_add(micros, Relaxed);
        self.ops.fetch_add(1, Relaxed);
        self.buckets[bucket_of(micros)].fetch_add(1, Relaxed);
    }

    pub fn read(&self) -> Latency {
        Latency {
            total: Slot {
                micros: self.micros.load(Relaxed),
                count: self.ops.load(Relaxed),
            },
            buckets: std::array::from_fn(|b| self.buckets[b].load(Relaxed)),
        }
    }
}

/// What is counted of one namespace.
#[derive(Debug, Default)]
struct Usage {
    sections: HashMap<&'static str, Slot>,
    /// Reads, writes, commands.
    latency: [Latency; 3],
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub micros: i64,
    pub count: i64,
}

/// Server-wide `top` accounting. Shared behind an `Arc`; a single `Mutex`
/// serialises the writes, which is ample for a counter bump.
#[derive(Debug, Default)]
pub struct TopStats {
    inner: Mutex<HashMap<String, Usage>>,
    /// `serverStatus.opcounters`, in mongod's order: insert, query, update,
    /// delete, getmore, command.
    ops: [std::sync::atomic::AtomicI64; 6],
    /// `serverStatus.network`: requests read, bytes read, bytes written.
    net: [std::sync::atomic::AtomicI64; 5],
    /// `serverStatus.network.compression`, per compressor in
    /// [`COMPRESSORS`] order: compressor bytesIn / bytesOut, then
    /// decompressor bytesIn / bytesOut.
    compression: [[std::sync::atomic::AtomicI64; 4]; 3],
    /// The rest of `serverStatus`'s counters.
    pub status: crate::status::StatusCounters,
}

/// The compressors `serverStatus.network.compression` reports, in mongod
/// 8.2.11's order (its default `networkMessageCompressors`).
pub const COMPRESSORS: [&str; 3] = ["snappy", "zstd", "zlib"];

/// The names of `serverStatus.opcounters`, in mongod's order.
pub const OPCOUNTERS: [&str; 6] = ["insert", "query", "update", "delete", "getmore", "command"];

impl TopStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// Count a command for `serverStatus.opcounters` the way mongod counts
    /// it (measured 8.2.11): an insert by its documents, an update or delete
    /// by its statements, `find` and `aggregate` as queries, and every other
    /// command as a command.
    pub fn count_op(&self, request: &bson::Document) {
        self.count_op_of(request, None);
    }

    /// [`TopStats::count_op`] for a request whose `insert` documents may have
    /// arrived apart from it, as an `OP_MSG` document sequence the server
    /// keeps undecoded (`CommandContext::raw_insert_documents`): `sequence`
    /// is how many. That is how every driver sends a batch, and counted
    /// from the body alone an `insert_many` of five moved `opcounters.insert`
    /// by 1 where mongod 8.2.11 moves it by 5 (measured 2026-12-20).
    pub fn count_op_of(&self, request: &bson::Document, sequence: Option<usize>) {
        let Some((name, _)) = request.iter().next() else {
            return;
        };
        let listed = |field: &str| {
            request
                .get_array(field)
                .map_or(1, |items| items.len().max(1) as i64)
        };
        let (slot, by) = match name.as_str() {
            "insert" => (
                0,
                sequence.map_or_else(|| listed("documents"), |n| n.max(1) as i64),
            ),
            "find" | "aggregate" => (1, 1),
            "update" => (2, listed("updates")),
            "delete" => (3, listed("deletes")),
            "getMore" => (4, 1),
            _ => (5, 1),
        };
        self.ops[slot].fetch_add(by, std::sync::atomic::Ordering::Relaxed);
    }

    /// `bytes` came off a connection: a whole message, as it was sent.
    pub fn count_received(&self, bytes: usize) {
        self.net[3].fetch_add(bytes as i64, std::sync::atomic::Ordering::Relaxed);
    }

    /// One message read, of `bytes` with its header once decompressed. One
    /// that cannot be decompressed is not read.
    pub fn count_request(&self, bytes: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        self.net[0].fetch_add(1, Relaxed);
        self.net[1].fetch_add(bytes as i64, Relaxed);
    }

    /// One message written to a connection: `bytes` before it was
    /// compressed, `sent` as it went out.
    pub fn count_reply(&self, bytes: usize, sent: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        self.net[2].fetch_add(bytes as i64, Relaxed);
        self.net[4].fetch_add(sent as i64, Relaxed);
    }

    /// Requests read, bytes read and bytes written since the server started,
    /// then the bytes that came in and went out on the wire, which differ
    /// where a message was compressed.
    pub fn network(&self) -> [i64; 5] {
        std::array::from_fn(|i| self.net[i].load(std::sync::atomic::Ordering::Relaxed))
    }

    /// One message body compressed by `compressor` (a [`COMPRESSORS`] name):
    /// `bytes_in` uncompressed bytes became `bytes_out` compressed ones. As
    /// mongod 8.2.11 counts them, neither includes the message header or the
    /// `OP_COMPRESSED` prefix. An unknown name is not counted.
    pub fn count_compressed(&self, compressor: &str, bytes_in: usize, bytes_out: usize) {
        self.count_compression(compressor, 0, bytes_in, bytes_out);
    }

    /// One message body decompressed by `compressor`: `bytes_in` compressed
    /// bytes became `bytes_out` uncompressed ones.
    pub fn count_decompressed(&self, compressor: &str, bytes_in: usize, bytes_out: usize) {
        self.count_compression(compressor, 2, bytes_in, bytes_out);
    }

    fn count_compression(&self, compressor: &str, side: usize, bytes_in: usize, bytes_out: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(i) = COMPRESSORS.iter().position(|c| *c == compressor) else {
            return;
        };
        self.compression[i][side].fetch_add(bytes_in as i64, Relaxed);
        self.compression[i][side + 1].fetch_add(bytes_out as i64, Relaxed);
    }

    /// `serverStatus.network.compression`: for each compressor, in mongod's
    /// order, `{compressor: {bytesIn, bytesOut}, decompressor: {bytesIn,
    /// bytesOut}}` as int64 -- present at zero before any compressed traffic,
    /// as on mongod 8.2.11.
    pub fn compression(&self) -> bson::Document {
        use std::sync::atomic::Ordering::Relaxed;
        let mut out = bson::Document::new();
        for (name, counts) in COMPRESSORS.iter().zip(&self.compression) {
            let n: [i64; 4] = std::array::from_fn(|k| counts[k].load(Relaxed));
            out.insert(
                *name,
                bson::doc! {
                    "compressor": {"bytesIn": n[0], "bytesOut": n[1]},
                    "decompressor": {"bytesIn": n[2], "bytesOut": n[3]},
                },
            );
        }
        out
    }

    /// The six counters, in `OPCOUNTERS` order.
    pub fn opcounters(&self) -> [i64; 6] {
        std::array::from_fn(|i| self.ops[i].load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Accumulate one access to `namespace` (`db.collection`) by a command
    /// of `kind`.
    pub fn record(&self, namespace: &str, counted: Counted, kind: OpKind, micros: i64) {
        let micros = micros.max(0);
        let (section, lock_kind) = counted;
        let Ok(mut map) = self.inner.lock() else {
            return; // a poisoned counter must never take the server down
        };
        let usage = map.entry(namespace.to_string()).or_default();
        for key in ["total", section].into_iter().chain(lock_kind) {
            let slot = usage.sections.entry(key).or_default();
            slot.micros += micros;
            slot.count += 1;
        }
        let latency = &mut usage.latency[match kind {
            OpKind::Read => 0,
            OpKind::Write => 1,
            OpKind::Command => 2,
        }];
        latency.total.micros += micros;
        latency.total.count += 1;
        latency.buckets[bucket_of(micros)] += 1;
    }

    /// One read the server makes for itself, which mongod 8.2.11 counts in
    /// `top` under `readLock` (and `total`) alone and not in the
    /// namespace's `latencyStats`: its FTDC collector's reads of the
    /// collections it samples (RM-1082).
    pub fn record_internal_read(&self, namespace: &str, micros: i64) {
        let Ok(mut map) = self.inner.lock() else {
            return;
        };
        let usage = map.entry(namespace.to_string()).or_default();
        for key in ["total", "readLock"] {
            let slot = usage.sections.entry(key).or_default();
            slot.micros += micros.max(0);
            slot.count += 1;
        }
    }

    /// One write the server makes for itself, which mongod 8.2.11 counts in
    /// `top` under `writeLock` (and `total`) alone: its replication
    /// machinery's writes of `local.system.replset` as it starts (RM-1082).
    pub fn record_internal_write(&self, namespace: &str, micros: i64) {
        let Ok(mut map) = self.inner.lock() else {
            return;
        };
        let usage = map.entry(namespace.to_string()).or_default();
        for key in ["total", "writeLock"] {
            let slot = usage.sections.entry(key).or_default();
            slot.micros += micros.max(0);
            slot.count += 1;
        }
    }

    /// One read the server makes for itself as a query, which mongod 8.2.11
    /// counts in `top` under `readLock`, `queries` and `total`, and not in
    /// the namespace's `latencyStats`: its key manager's reads of
    /// `admin.system.keys` and `config.external_validation_keys` (RM-1082).
    pub fn record_internal_query(&self, namespace: &str, micros: i64) {
        let Ok(mut map) = self.inner.lock() else {
            return;
        };
        let usage = map.entry(namespace.to_string()).or_default();
        for key in ["total", "readLock", "queries"] {
            let slot = usage.sections.entry(key).or_default();
            slot.micros += micros.max(0);
            slot.count += 1;
        }
    }

    /// One insert the server makes for itself, which mongod 8.2.11 counts in
    /// `top` under `writeLock`, `insert` and `total`, and not in the
    /// namespace's `latencyStats`: its key manager's inserts into
    /// `admin.system.keys` (RM-1082).
    pub fn record_internal_insert(&self, namespace: &str, micros: i64) {
        let Ok(mut map) = self.inner.lock() else {
            return;
        };
        let usage = map.entry(namespace.to_string()).or_default();
        for key in ["total", "writeLock", "insert"] {
            let slot = usage.sections.entry(key).or_default();
            slot.micros += micros.max(0);
            slot.count += 1;
        }
    }

    /// One operation the server runs for itself, counted under `keys` (and
    /// `total`) as mongod 8.2.11 counts it, and not in the namespace's
    /// `latencyStats`: the logical session cache's `listIndexes`,
    /// `createIndexes`, bulk updates and removes of `config.system.sessions`
    /// (RM-1082).
    pub fn record_internal(&self, namespace: &str, keys: &[&'static str]) {
        let Ok(mut map) = self.inner.lock() else {
            return;
        };
        let usage = map.entry(namespace.to_string()).or_default();
        for key in std::iter::once(&"total").chain(keys) {
            usage.sections.entry(key).or_default().count += 1;
        }
    }

    /// The same operation in `serverStatus.opcounters`, by the section of
    /// `top` it is counted under: mongod's jobs run commands of their own,
    /// counted with everyone's (measured 8.2.11, 2026-12-29).
    pub fn count_internal_op(&self, keys: &[&'static str]) {
        for key in keys {
            let slot = match *key {
                "queries" => 1,
                "update" => 2,
                "remove" => 3,
                "getmore" => 4,
                "commands" => 5,
                _ => continue,
            };
            self.ops[slot].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// What mongod 8.2.11's `top` counts of the `config` collections its
    /// replica-set machinery reads as a member steps up (measured 2026-12-15
    /// and 2026-12-16, macOS arm64, 3 new sets and 2 restarts, the same each
    /// time; a standalone counts none of them): the settings (two reads), the
    /// query analyzer's configuration and the user writes' critical
    /// sections (one read each), all `queries`. A NEW set's query sampler
    /// also runs one `commands` each on `config.sampledQueries`,
    /// `config.sampledQueriesDiff` and `config.analyzeShardKeySplitPoints`,
    /// and lists `config.system.preimages` with nothing counted but `total`;
    /// a restart counts neither (RM-1082).
    pub fn count_replset_startup_namespaces(&self, initiated: bool) {
        for _ in 0..2 {
            self.record_internal_query("config.settings", 0);
        }
        self.record_internal_query("config.queryAnalyzers", 0);
        self.record_internal_query("config.user_writes_critical_sections", 0);
        if initiated {
            for ns in [
                "config.sampledQueries",
                "config.sampledQueriesDiff",
                "config.analyzeShardKeySplitPoints",
            ] {
                self.record_internal(ns, &["commands"]);
            }
            self.record_internal("config.system.preimages", &[]);
        }
    }

    /// Drop a namespace's counters. Probed on mongod 8.3.4: dropping a
    /// collection resets its `top` entry rather than accumulating across it.
    pub fn forget(&self, namespace: &str) {
        if let Ok(mut map) = self.inner.lock() {
            map.remove(namespace);
        }
    }

    /// Every namespace with a record, sorted: what `top` lists. mongod's
    /// `Top` lists the namespaces it has counted, not the catalog's
    /// collections (one read that never existed among them, and not a
    /// collection whose record ended with a drop or `convertToCapped`).
    pub fn namespaces(&self) -> Vec<String> {
        let mut names: Vec<String> = match self.inner.lock() {
            Ok(map) => map.keys().cloned().collect(),
            Err(_) => Vec::new(),
        };
        names.sort();
        names
    }

    /// Counters for one namespace, or `None` if it has seen no work.
    pub fn snapshot_ns(&self, namespace: &str) -> Option<HashMap<&'static str, Slot>> {
        self.inner
            .lock()
            .ok()?
            .get(namespace)
            .map(|usage| usage.sections.clone())
    }
}

/// `$collStats`' `latencyStats` of `namespace`, as the running command's
/// server counts it. A transaction's statements are counted as the reads and
/// writes they are, so `transactions` is always empty, as on mongod 8.2.11.
pub fn latency_stats(namespace: &str, histograms: bool) -> bson::Document {
    let latency = RUNNING
        .with(|r| {
            let running = r.borrow();
            let map = running.as_ref()?.stats.inner.lock().ok()?;
            map.get(namespace).map(|usage| usage.latency)
        })
        .unwrap_or_default();
    let buckets = if histograms {
        Buckets::All
    } else {
        Buckets::Omitted
    };
    bson::doc! {
        "commands": latency[2].report(buckets),
        "reads": latency[0].report(buckets),
        "writes": latency[1].report(buckets),
        "transactions": Latency::default().report(buckets),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn compression_counters_have_mongods_shape() {
        let stats = TopStats::new();
        let zero = doc! {
            "compressor": {"bytesIn": 0_i64, "bytesOut": 0_i64},
            "decompressor": {"bytesIn": 0_i64, "bytesOut": 0_i64},
        };
        // Every compressor, at zero, before any compressed traffic.
        assert_eq!(
            stats.compression(),
            doc! {"snappy": zero.clone(), "zstd": zero.clone(), "zlib": zero.clone()}
        );
        // The deltas mongod 8.2.11 showed for one zlib-compressed ping: 37
        // compressed bytes in became the 35-byte body; the 22-byte reply
        // body went out as 22 compressed bytes.
        stats.count_decompressed("zlib", 37, 35);
        stats.count_compressed("zlib", 22, 22);
        stats.count_compressed("lz4", 1, 1); // not one of mongod's: ignored
        let got = stats.compression();
        assert_eq!(
            got.get_document("zlib").unwrap(),
            &doc! {
                "compressor": {"bytesIn": 22_i64, "bytesOut": 22_i64},
                "decompressor": {"bytesIn": 37_i64, "bytesOut": 35_i64},
            }
        );
        assert_eq!(got.get_document("snappy").unwrap(), &zero);
        assert_eq!(got.get_document("zstd").unwrap(), &zero);
    }

    #[test]
    fn commands_count_as_the_mongod_probe_found() {
        let read = |section| Some((section, Some("readLock")));
        let write = |section| Some((section, Some("writeLock")));
        assert_eq!(command_access("find"), read("queries"));
        assert_eq!(command_access("getMore"), read("getmore"));
        assert_eq!(command_access("count"), read("commands"));
        assert_eq!(command_access("distinct"), read("commands"));
        assert_eq!(command_access("listIndexes"), read("commands"));
        assert_eq!(command_access("findAndModify"), write("commands"));
        assert_eq!(command_access("createIndexes"), write("commands"));
        // A scope decision: mongod counts it under neither lock.
        assert_eq!(command_access("collMod"), write("commands"));
        assert_eq!(command_access("create"), Some(("commands", None)));
        assert_eq!(command_access("validate"), None);
    }

    /// `opLatencies: {slowBuckets: true}` as mongod 8.2.11 answered it for
    /// these five reads at each `slowms`.
    #[test]
    fn slow_buckets_merge_as_mongods_do() {
        let latency = AtomicLatency::default();
        for micros in [600, 6500, 66000, 115000, 305000] {
            latency.record(micros);
        }
        let report = |buckets| {
            let d = latency.read().report(buckets);
            d.get_array("histogram")
                .unwrap()
                .iter()
                .map(|b| {
                    let b = b.as_document().unwrap();
                    (b.get_i64("micros").unwrap(), b.get_i64("count").unwrap())
                })
                .collect::<Vec<_>>()
        };
        let all = vec![(512, 1), (6144, 1), (65536, 1), (98304, 1), (262144, 1)];
        assert_eq!(report(Buckets::All), all);
        assert_eq!(report(Buckets::MergedFrom(0)), [(513, 5)]);
        assert_eq!(report(Buckets::MergedFrom(1)), [(512, 1), (6145, 4)]);
        assert_eq!(
            report(Buckets::MergedFrom(64)),
            [(512, 1), (6144, 1), (65537, 3)]
        );
        assert_eq!(
            report(Buckets::MergedFrom(66)),
            [(512, 1), (6144, 1), (65536, 1), (98305, 2)]
        );
        assert_eq!(report(Buckets::MergedFrom(100))[4], (262145, 1));
        assert_eq!(report(Buckets::MergedFrom(300)), all);
        assert_eq!(report(Buckets::MergedFrom(-1)), all);
        assert!(!latency
            .read()
            .report(Buckets::Omitted)
            .contains_key("histogram"));
    }

    /// The bounds mongod 8.2.11 printed in a histogram, and the ends.
    #[test]
    fn histogram_buckets_are_mongods() {
        for bound in [0, 16, 32, 12288, 32768, 98304, 262144, 1 << 40] {
            assert_eq!(bucket_bound(bucket_of(bound)), bound);
        }
        assert_eq!(bucket_bound(bucket_of(1)), 0);
        assert_eq!(bucket_bound(bucket_of(3071)), 2048);
        assert_eq!(bucket_bound(bucket_of(3072)), 3072);
        assert_eq!(bucket_bound(bucket_of(i64::MAX)), 1 << 40);
        assert!((1..BUCKETS).all(|b| bucket_bound(b - 1) < bucket_bound(b)));
    }

    /// A `$merge`'s update is an update to `top`, and a read to
    /// `latencyStats`, as its `aggregate` is (mongod 8.2.11).
    #[test]
    fn an_access_is_timed_as_its_command() {
        let stats = Arc::new(TopStats::new());
        let _running = enter(Some(&stats), "aggregate");
        drop(access("db", "c", UPDATE));
        {
            let _none = uncounted();
            drop(access("db", "c", UPDATE));
        }
        assert_eq!(stats.snapshot_ns("db.c").unwrap()["update"].count, 1);
        let ops = |section: &str| {
            let all = latency_stats("db.c", false);
            all.get_document(section).unwrap().get_i64("ops").unwrap()
        };
        assert_eq!((ops("reads"), ops("writes")), (1, 0));
        dropped("db", "c");
        assert_eq!(ops("reads"), 0);
    }

    #[test]
    fn total_is_read_plus_write() {
        let t = TopStats::new();
        t.record("db.c", INSERT, OpKind::Write, 10);
        t.record("db.c", ("queries", Some("readLock")), OpKind::Read, 5);
        t.record("db.c", UPDATE, OpKind::Write, 7);
        let ns = t.snapshot_ns("db.c").unwrap();
        assert_eq!(ns["total"].count, 3);
        assert_eq!(ns["readLock"].count, 1);
        assert_eq!(ns["writeLock"].count, 2);
        assert_eq!(ns["total"].micros, 22);
        assert_eq!(ns["insert"].count, 1);
        assert_eq!(ns["queries"].count, 1);
        assert_eq!(ns["update"].count, 1);
        assert!(!ns.contains_key("remove"));
    }

    #[test]
    fn an_internal_read_counts_the_read_lock_alone() {
        let t = TopStats::new();
        t.record_internal_read("local.oplog.rs", 4);
        t.record_internal_read("local.oplog.rs", 0);
        let ns = t.snapshot_ns("local.oplog.rs").unwrap();
        assert_eq!((ns["total"].count, ns["readLock"].count), (2, 2));
        assert_eq!(ns["total"].micros, 4);
        assert_eq!(ns.len(), 2);
        let map = t.inner.lock().unwrap();
        assert_eq!(map["local.oplog.rs"].latency[0].total.count, 0);
    }

    #[test]
    fn an_internal_write_counts_the_write_lock_alone() {
        let t = TopStats::new();
        t.record_internal_write("local.system.replset", 0);
        let ns = t.snapshot_ns("local.system.replset").unwrap();
        assert_eq!((ns["total"].count, ns["writeLock"].count), (1, 1));
        assert_eq!(ns.len(), 2);
    }

    #[test]
    fn a_sets_startup_counts_the_config_reads_mongod_does() {
        let t = TopStats::new();
        t.count_replset_startup_namespaces(true);
        let settings = t.snapshot_ns("config.settings").unwrap();
        assert_eq!(
            (
                settings["total"].count,
                settings["readLock"].count,
                settings["queries"].count
            ),
            (2, 2, 2)
        );
        let sampled = t.snapshot_ns("config.sampledQueries").unwrap();
        assert_eq!((sampled["total"].count, sampled["commands"].count), (1, 1));
        assert_eq!(t.snapshot_ns("config.system.preimages").unwrap().len(), 1);
        // A restart counts neither the sampler nor the pre-images.
        let t = TopStats::new();
        t.count_replset_startup_namespaces(false);
        assert!(t.snapshot_ns("config.sampledQueries").is_none());
        assert!(t.snapshot_ns("config.system.preimages").is_none());
        assert!(t.snapshot_ns("config.queryAnalyzers").is_some());
    }

    #[test]
    fn forget_resets_a_namespace() {
        let t = TopStats::new();
        t.record("db.c", INSERT, OpKind::Write, 10);
        assert!(t.snapshot_ns("db.c").is_some());
        t.forget("db.c");
        assert!(t.snapshot_ns("db.c").is_none());
    }

    #[test]
    fn namespace_target_handles_the_three_shapes() {
        assert_eq!(namespace_target("find", &doc! {"find": "c"}), Some("c"));
        assert_eq!(
            namespace_target("getMore", &doc! {"getMore": 7_i64, "collection": "c"}),
            Some("c")
        );
        assert_eq!(
            namespace_target("explain", &doc! {"explain": {"find": "c"}}),
            Some("c")
        );
        // Not namespaced.
        assert_eq!(namespace_target("ping", &doc! {"ping": 1}), None);
        assert_eq!(
            namespace_target("listCollections", &doc! {"listCollections": 1}),
            None
        );
        // Empty name is not a namespace.
        assert_eq!(namespace_target("find", &doc! {"find": ""}), None);
    }

    #[test]
    fn negative_elapsed_is_clamped() {
        let t = TopStats::new();
        t.record("db.c", INSERT, OpKind::Write, -5);
        assert_eq!(t.snapshot_ns("db.c").unwrap()["insert"].micros, 0);
    }
}
