//! `dbCheck` (RM-219, RM-688), as a one-member replica set's primary runs it.
//!
//! mongod 8.2.11's primary reads the collection in `_id` order, in batches,
//! and writes an oplog command entry per batch carrying the MD5 of the
//! batch's documents (their BSON, concatenated in `_id` order: reproduced
//! exactly), for its secondaries to compare against their own copy. With no
//! secondary there is nothing to compare, so what is left on a single node
//! is those entries and the records in `local.system.healthlog`.
//!
//! The command answers at once and each run has a thread of its own
//! ([`DbCheckRuns`]). A collection's run waits its turn in a queue, the
//! running one at its front; a whole database's does not queue. Each batch
//! is one snapshot, and the documents it hashes are throttled to
//! `maxDbCheckMBperSec`, which is what usually ends a batch of large ones
//! (`maxBatchTimeMillis`). An `extraIndexKeysCheck` reads its index twice
//! for each batch, under the same throttle ([`Checker::extra_index_keys`]).
//! All measured 2026-11-30.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bson::{doc, spec::BinarySubtype, Binary, Bson, Document, Timestamp};
use md5::{Digest, Md5};
use secantus_core::keystring::{Builder, Ordering, Version};

use crate::lock_manager::{self, LockManager, Mode, Owner, Resource};
use crate::ops::{BuildOpGuard, OpRegistry, RunningOp};
use crate::params::ServerParams;
use crate::storage::{IndexFrom, IndexKeyRow, RecordId, Storage};
use crate::util::command_error;
use crate::{CommandContext, CommandError, HandlerResult};

const HEALTHLOG: &str = "system.healthlog";
/// mongod's default batch size in documents (`maxDocsPerBatch`).
const DEFAULT_DOCS_PER_BATCH: i64 = 5000;
/// mongod's default `maxBatchTimeMillis`.
const DEFAULT_BATCH_MILLIS: i64 = 1000;
/// How many documents are read at a time within a batch.
const CHUNK: usize = 64;
/// What a killed check of documents says in the health log.
const UNEXPECTED: &str = "dbCheck failed with unexpected result";
const EXTRA_KEYS: &str = "extraIndexKeysCheck";
const VALIDATE_MODES: &[&str] = &[
    "dataConsistency",
    "dataConsistencyAndMissingIndexKeysCheck",
    EXTRA_KEYS,
];
const BSON_VALIDATE_MODES: &[&str] = &["kDefault", "kExtended", "kFull"];
const NUMBER: &str = "types '[double, long, int, decimal]'";
const BOOL: &str = "types '[long, double, decimal, bool, int]'";

fn error(code: i32, msg: impl Into<String>) -> CommandError {
    CommandError::new(code, crate::util::error_code_name(code), msg)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The server's `dbCheck` runs: their threads, and the queue a collection's
/// run waits in.
#[derive(Default)]
pub struct DbCheckRuns {
    state: Mutex<RunsState>,
    changed: Condvar,
    health_log: HealthLogWriter,
}

/// mongod's `HealthLog`: records go onto a buffer, and a thread of its own
/// ("healthlog writer") inserts them into `local.system.healthlog` in the
/// order they came. A run never waits for the insert: on the node where a
/// disk is busy, an insert that took a tenth of a second moved every later
/// batch's counts, which are wall-clock ones.
#[derive(Default)]
struct HealthLogWriter {
    shared: Arc<HealthLogShared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
struct HealthLogShared {
    state: Mutex<HealthLogState>,
    wake: Condvar,
}

#[derive(Default)]
struct HealthLogState {
    stopping: bool,
    queue: VecDeque<Buffered>,
    /// The bytes of the records in `queue`.
    bytes: usize,
}

/// A record waiting for the writer, with its size.
struct Buffered {
    storage: Arc<dyn Storage>,
    record: Document,
    size: usize,
}

/// How much may wait for the health log's writer. A check that finds this
/// much waiting writes the oldest records itself after it adds its own, so
/// checks that log faster than one thread writes are slowed to its pace
/// instead of filling the memory (#3795). No record is dropped.
const HEALTH_LOG_BUFFER_RECORDS: usize = 1_000;
const HEALTH_LOG_BUFFER_BYTES: usize = 10 * 1024 * 1024;

impl HealthLogState {
    fn push(&mut self, next: Buffered) {
        self.bytes += next.size;
        self.queue.push_back(next);
    }

    fn pop(&mut self) -> Option<Buffered> {
        let next = self.queue.pop_front()?;
        self.bytes -= next.size;
        Some(next)
    }

    /// The oldest records, taken out until what is left is within bounds.
    fn overflow(&mut self) -> Vec<Buffered> {
        let mut out = Vec::new();
        while self.queue.len() > HEALTH_LOG_BUFFER_RECORDS || self.bytes > HEALTH_LOG_BUFFER_BYTES {
            match self.pop() {
                Some(oldest) => out.push(oldest),
                None => break,
            }
        }
        out
    }
}

impl HealthLogWriter {
    /// Buffer `record` for the writer. After shutdown, or when the thread
    /// cannot start, it is written here and now.
    fn log(&self, storage: &Arc<dyn Storage>, record: Document) -> Result<(), CommandError> {
        {
            let mut thread = lock(&self.thread);
            let mut state = lock(&self.shared.state);
            if !state.stopping {
                if thread.is_none() {
                    let shared = self.shared.clone();
                    match std::thread::Builder::new()
                        .name("healthlog writer".to_string())
                        .spawn(move || HealthLogWriter::run(&shared))
                    {
                        Ok(handle) => *thread = Some(handle),
                        Err(e) => eprintln!("secantus: no health log writer thread: {e}"),
                    }
                }
                if thread.is_some() {
                    let size = crate::bsondoc::to_vec(&record).map_or(0, |bytes| bytes.len());
                    state.push(Buffered {
                        storage: storage.clone(),
                        record,
                        size,
                    });
                    let overflow = state.overflow();
                    drop(state);
                    drop(thread);
                    self.shared.wake.notify_one();
                    for oldest in overflow {
                        write_buffered(oldest);
                    }
                    return Ok(());
                }
            }
        }
        insert_healthlog(storage.as_ref(), record)
    }

    fn run(shared: &HealthLogShared) {
        loop {
            let next = {
                let mut state = lock(&shared.state);
                loop {
                    if let Some(next) = state.pop() {
                        break next;
                    }
                    // What is buffered is written before the thread ends.
                    if state.stopping {
                        return;
                    }
                    state = shared.wake.wait(state).unwrap_or_else(|e| e.into_inner());
                }
            };
            write_buffered(next);
        }
    }

    /// Write what is buffered and end the thread.
    fn shutdown(&self) {
        lock(&self.shared.state).stopping = true;
        self.shared.wake.notify_all();
        if let Some(thread) = lock(&self.thread).take() {
            if thread.join().is_err() {
                eprintln!("secantus: the health log writer panicked");
            }
        }
    }
}

impl Drop for HealthLogWriter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Default)]
struct RunsState {
    stopping: bool,
    next_id: u64,
    /// Each collection's run by number, the running one first, with what
    /// mongod reports of it.
    queue: VecDeque<(u64, Document)>,
    /// Each run's thread, with its operation.
    threads: Vec<(Arc<RunningOp>, JoinHandle<()>)>,
}

impl DbCheckRuns {
    fn stopping(&self) -> bool {
        lock(&self.state).stopping
    }

    /// Wake the runs that wait, to see that one was killed. The lock is
    /// taken so that none is between its check and its wait.
    fn wake(&self) {
        drop(lock(&self.state));
        self.changed.notify_all();
    }

    /// Wait `time`, or until the server stops or the run is killed: whether
    /// it goes on.
    fn pause(&self, time: Duration, op: &RunningOp) -> bool {
        let until = Instant::now() + time;
        let _waiting = Waiting::new(op);
        let mut state = lock(&self.state);
        loop {
            // mongod's `sleepFor` checks for an interrupt before it waits
            // and each time it wakes, the last time included.
            secantus_core::deadline::count_check();
            op.check_counted();
            if state.stopping || op.killed() {
                return false;
            }
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                return true;
            };
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// End every run and wait for its thread, which holds the storage; none
    /// starts after this.
    pub fn shutdown(&self) {
        let threads = {
            let mut state = lock(&self.state);
            state.stopping = true;
            std::mem::take(&mut state.threads)
        };
        self.changed.notify_all();
        // One may be waiting for a lock (`fsyncLock` holds up its writes).
        for (op, _) in &threads {
            op.kill_flag()
                .store(true, std::sync::atomic::Ordering::Release);
        }
        for (_, thread) in threads {
            if thread.join().is_err() {
                eprintln!("secantus: a dbCheck thread panicked");
            }
        }
        // The runs are over, so nothing more is buffered.
        self.health_log.shutdown();
    }

    /// Start `run` on a thread of its own.
    fn start(self: &Arc<Self>, run: Run) -> Result<(), CommandError> {
        let runs = self.clone();
        let mut state = lock(&self.state);
        if state.stopping {
            return Err(error(11600, "interrupted at shutdown"));
        }
        state.threads.retain(|(_, t)| !t.is_finished());
        let op = run.op.clone();
        let thread = std::thread::Builder::new()
            .name("dbCheck".to_string())
            .spawn(move || {
                lock_manager::begin_operation();
                let _admission = run.op.check_admission().map(lock_manager::admission_scope);
                if let Err(e) = run.go(&runs) {
                    run.failed(&runs, &e);
                }
            })
            .map_err(|e| error(1, format!("could not start the dbCheck thread: {e}")))?;
        state.threads.push((op, thread));
        Ok(())
    }

    /// Queue a collection's run, unless the queue is full: then the runs in
    /// it come back.
    fn enqueue(&self, info: Document, max: usize) -> Result<u64, Vec<Bson>> {
        let mut state = lock(&self.state);
        if state.queue.len() >= max {
            return Err(state
                .queue
                .iter()
                .map(|(_, d)| Bson::Document(d.clone()))
                .collect());
        }
        state.next_id += 1;
        let id = state.next_id;
        state.queue.push_back((id, info));
        Ok(id)
    }

    /// Wait for run `id` to reach the front: whether it did before the
    /// server stopped or the run was killed.
    fn wait_turn(&self, id: u64, op: &RunningOp) -> bool {
        let _waiting = Waiting::new(op);
        let mut state = lock(&self.state);
        loop {
            // mongod 8.2.11 waits for its turn on a condition that checks
            // for an interrupt before it waits (`numInterruptChecks: 1` on
            // a queued run) and each time it wakes.
            secantus_core::deadline::count_check();
            op.check_counted();
            if state.stopping || op.killed() {
                return false;
            }
            if state.queue.front().is_some_and(|(front, _)| *front == id) {
                return true;
            }
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// A run's operation waits, until this drops.
struct Waiting<'a>(&'a RunningOp);

impl<'a> Waiting<'a> {
    fn new(op: &'a RunningOp) -> Self {
        op.check_waiting(true);
        Waiting(op)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.check_waiting(false);
    }
}

/// A run's locks and the execution ticket taken with them, let go on drop;
/// none off the server, which has no lock manager.
#[must_use = "the locks are let go when this drops"]
struct Round(Option<(Arc<LockManager>, Owner)>);

impl Drop for Round {
    fn drop(&mut self) {
        if let Some((locks, owner)) = &self.0 {
            locks.release(*owner);
        }
    }
}

/// A queued run's place, given up when it ends however it ends.
struct Place<'a>(&'a DbCheckRuns, u64);

impl Drop for Place<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).queue.retain(|(id, _)| *id != self.1);
        self.0.changed.notify_all();
    }
}

/// mongod's `DataThrottle`: what is read in a second is held to
/// `maxDbCheckMBperSec`.
struct Throttle {
    started: Instant,
    bytes: u64,
    /// The MB and the seconds of the windows that ended.
    total: (f32, f32),
}

impl Throttle {
    fn new() -> Self {
        Throttle {
            started: Instant::now(),
            bytes: 0,
            total: (0.0, 0.0),
        }
    }

    /// Count `size` bytes, waiting once the second's share is used; whether
    /// the run goes on.
    fn wait(&mut self, size: usize, run: &Run, runs: &DbCheckRuns) -> bool {
        let (params, op) = (&run.server, &run.op);
        let limit = params.number("maxDbCheckMBperSec", 1).max(0) as u64 * 1024 * 1024;
        if limit == 0 {
            return !run.interrupted(runs);
        }
        let elapsed = self.started.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let (mb, secs) = (self.bytes as f32 / 1_048_576.0, elapsed.as_secs_f32());
            self.total.0 += mb;
            self.total.1 += secs;
            op.check_throughput(mb / secs, self.total.0 / self.total.1);
            self.started = Instant::now();
            self.bytes = 0;
        }
        self.bytes += size as u64;
        if self.bytes < limit {
            return !run.interrupted(runs);
        }
        // One large document is paid for in full, not only to the next
        // second.
        let share = Duration::from_secs_f64((self.bytes as f64 / limit as f64).max(1.0));
        runs.pause(share.saturating_sub(self.started.elapsed()), op)
    }
}

/// What a collection is checked with.
#[derive(Clone)]
struct Options {
    /// `secondaryIndexCheckParameters`; a whole database's run has none.
    params: Option<Document>,
    start: Option<Document>,
    end: Option<Document>,
    docs_per_batch: i64,
    batch_millis: i64,
    max_count: i64,
    max_size: i64,
    write_concern: Document,
}

impl Options {
    fn whole_database() -> Self {
        Options {
            params: None,
            start: None,
            end: None,
            docs_per_batch: DEFAULT_DOCS_PER_BATCH,
            batch_millis: DEFAULT_BATCH_MILLIS,
            max_count: i64::MAX,
            max_size: i64::MAX,
            write_concern: doc! {"w": "majority", "wtimeout": 0_i32},
        }
    }

    fn param(&self, name: &str) -> &str {
        self.params
            .as_ref()
            .and_then(|p| p.get_str(name).ok())
            .unwrap_or("")
    }
}

/// Parse a single-collection `dbCheck`, in the order its fields come.
fn parse(doc: &Document) -> Result<Options, CommandError> {
    let mut o = Options::whole_database();
    let mut mode = "dataConsistency".to_string();
    let mut index = String::new();
    let mut skip_lookup = false;
    let mut bson_mode = "kDefault".to_string();
    for (k, v) in doc.iter().skip(1) {
        if crate::params::is_generic_arg(k) {
            continue;
        }
        let wrong = |expected: &str| {
            error(
                14,
                format!(
                    "BSON field '.{k}' is the wrong type '{}', expected {expected}",
                    secantus_core::query::bson_type_name(v)
                ),
            )
        };
        let number = || match v {
            Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => {
                crate::util::as_i64(v).ok_or_else(|| wrong(NUMBER))
            }
            _ => Err(wrong(NUMBER)),
        };
        let between = |min: i64, max: i64| {
            let n = number()?;
            let (relation, bound) = if n < min {
                (">=", min)
            } else if n > max {
                ("<=", max)
            } else {
                return Ok(n);
            };
            Err(error(
                2,
                format!("BSON field '{k}' value must be {relation} {bound}, actual value '{n}'"),
            ))
        };
        let object = || match v {
            Bson::Document(d) => Ok(d.clone()),
            _ => Err(wrong("type 'object'")),
        };
        let string = || match v {
            Bson::String(s) => Ok(s.clone()),
            _ => Err(wrong("type 'string'")),
        };
        let one_of = |names: &[&str]| {
            let s = string()?;
            if names.contains(&s.as_str()) {
                return Ok(s);
            }
            Err(error(
                2,
                format!("Enumeration value '{s}' for field '.{k}' is not a valid value."),
            ))
        };
        let null = matches!(v, Bson::Null);
        match k.as_str() {
            // Taken, whatever their type, and not used: `start` and `end`
            // are the bounds.
            "minKey" | "maxKey" => {}
            "start"
            | "end"
            | "maxCount"
            | "maxSize"
            | "maxDocsPerBatch"
            | "maxBatchTimeMillis"
            | "snapshotRead"
            | "batchWriteConcern"
            | "validateMode"
            | "secondaryIndex"
            | "skipLookupForExtraKeys"
            | "bsonValidateMode"
                if null => {}
            "start" => o.start = Some(object()?),
            "end" => o.end = Some(object()?),
            "maxCount" => o.max_count = number()?,
            "maxSize" => o.max_size = number()?,
            "maxDocsPerBatch" => o.docs_per_batch = between(1, 10_000)?,
            "maxBatchTimeMillis" => o.batch_millis = between(10, 20_000)?,
            "batchWriteConcern" => {
                let mut given = object()?;
                // Refused as mongod's `WriteConcernOptions` refuses it; what
                // was given is kept as given.
                crate::rwconcern::parse_write_concern(&given)?;
                let w = given.remove("w").unwrap_or(Bson::Int32(1));
                let wtimeout = given.remove("wtimeout").unwrap_or(Bson::Int32(0));
                o.write_concern = doc! {"w": w};
                o.write_concern.extend(given);
                o.write_concern.insert("wtimeout", wtimeout);
            }
            "validateMode" => mode = one_of(VALIDATE_MODES)?,
            "bsonValidateMode" => bson_mode = one_of(BSON_VALIDATE_MODES)?,
            "secondaryIndex" => index = string()?,
            "snapshotRead" | "skipLookupForExtraKeys" => {
                let set = match v {
                    Bson::Boolean(b) => *b,
                    Bson::Int32(n) => *n != 0,
                    Bson::Int64(n) => *n != 0,
                    Bson::Double(n) => *n != 0.0,
                    Bson::Decimal128(_) => {
                        !secantus_core::decimal_as_exact_double(v).is_some_and(|n| n == 0.0)
                    }
                    _ => return Err(wrong(BOOL)),
                };
                if k == "skipLookupForExtraKeys" {
                    skip_lookup = set;
                }
            }
            // mongod's parser names no struct here: `BSON field '.x'`.
            _ => return Err(unknown_field(k)),
        }
    }
    if mode == EXTRA_KEYS {
        if index.is_empty() {
            return Err(error(
                72,
                "When validateMode is set to extraIndexKeysCheck, the secondaryIndex parameter \
                 must be set.",
            ));
        }
    } else {
        let refuse = |name: &str| {
            error(
                72,
                format!(
                    "When validateMode is set to dataConsistency or \
                     dataConsistencyAndMissingIndexKeysCheck, the {name} parameter cannot be set."
                ),
            )
        };
        if !index.is_empty() {
            return Err(refuse("secondaryIndex"));
        }
        if skip_lookup {
            return Err(refuse("skipLookupForExtraKeys"));
        }
    }
    o.params = Some(doc! {
        "validateMode": mode,
        "secondaryIndex": index,
        "skipLookupForExtraKeys": skip_lookup,
        "bsonValidateMode": bson_mode,
    });
    Ok(o)
}

fn unknown_field(name: &str) -> CommandError {
    error(40415, format!("BSON field '.{name}' is an unknown field."))
}

/// `dbCheck`.
pub fn db_check(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let db = ctx.db_name.clone();
    let storage = ctx
        .storage
        .clone()
        .ok_or_else(|| error(1, "storage backend not configured"))?;
    let server = ctx
        .server_params
        .clone()
        .ok_or_else(|| error(1, "server parameters not configured"))?;
    let runs = server.db_checks().clone();
    let target = match doc.get("dbCheck") {
        Some(Bson::String(coll)) => {
            let options = parse(doc)?;
            let ns = format!("{db}.{coll}");
            if coll.is_empty() {
                return Err(error(
                    73,
                    format!("Namespace {db}is not a valid collection name"),
                ));
            }
            if crate::views::is_view(storage.as_ref(), &db, coll) {
                return Err(error(
                    166,
                    format!(
                        "{coll} is a view hence 'dbcheck' is not supported. :: caused by :: \
                         Namespace {ns} is a view, not a collection"
                    ),
                ));
            }
            // `system.views` is there while the database has a view.
            let colls = crate::views::catalog_collections(storage.as_ref(), &db)?;
            // So is the oplog, which is no collection of the store's catalog.
            if !(db == "local" && coll == "oplog.rs")
                && !colls.contains(coll)
                && !storage
                    .collection_exists(&db, coll)
                    .map_err(command_error)?
            {
                return Err(error(26, format!("Collection {coll} not found")));
            }
            if db == "local" {
                return Err(error(
                    40619,
                    format!("Cannot run dbCheck on {ns} because it is not replicated"),
                ));
            }
            let snapshot = doc.get("snapshotRead");
            if matches!(snapshot, Some(Bson::Boolean(false)))
                || snapshot.is_some_and(|v| {
                    crate::util::as_i64(v) == Some(0) && !matches!(v, Bson::Double(n) if *n != 0.0)
                })
            {
                return Err(error(
                    6769500,
                    "dbCheck no longer supports snapshotRead:false",
                ));
            }
            let target = Target::new(storage.as_ref(), &db, coll)?;
            let info = target.info(&options);
            let max = server.number("dbCheckMaxRunsOnQueue", 5).max(1) as usize;
            match runs.enqueue(info, max) {
                Ok(id) => Work::Collection(id, target, Box::new(options)),
                // mongod still answers ok, and says so in the health log.
                Err(queue) => {
                    runs.health_log.log(
                        &storage,
                        doc! {
                            "_id": secantus_core::oid::new(),
                            "timestamp": bson::DateTime::now(),
                            "severity": "error",
                            "msg": "too many dbcheck runs in queue",
                            "scope": "database",
                            "operation": "dbCheckBatch",
                            "data": {
                                "dbCheckQueue": queue,
                                "dbCheckParameters": options.params.unwrap_or_default(),
                            },
                        },
                    )?;
                    return Ok(doc! {"ok": 1.0});
                }
            }
        }
        Some(Bson::Null) | None => {
            return Err(error(
                40414,
                "BSON field '.dbCheck' is missing but a required field",
            ))
        }
        Some(Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)) => {
            if let Some((k, _)) = doc
                .iter()
                .skip(1)
                .find(|(k, _)| !crate::params::is_generic_arg(k))
            {
                return Err(unknown_field(k));
            }
            if db == "local" {
                return Err(error(73, "Cannot run dbCheck on local database"));
            }
            let colls = crate::views::catalog_collections(storage.as_ref(), &db)?;
            if colls.is_empty() {
                return Err(error(26, format!("Database {db} not found")));
            }
            // mongod walks a hash table keyed by each collection's random
            // UUID: its order differs from one run to the next.
            let targets = colls
                .iter()
                .map(|coll| Target::new(storage.as_ref(), &db, coll))
                .collect::<Result<Vec<_>, _>>()?;
            Work::Database(targets)
        }
        Some(other) => {
            return Err(error(
                14,
                format!(
                    "BSON field '.dbCheck' is the wrong type '{}', expected {NUMBER}",
                    secantus_core::query::bson_type_name(other)
                ),
            ))
        }
    };
    let queued = match &target {
        Work::Collection(id, ..) => Some(*id),
        Work::Database(_) => None,
    };
    let registry = ctx
        .ops
        .clone()
        .unwrap_or_else(|| Arc::new(OpRegistry::new()));
    // Weak: the runs hold the thread that holds the operation.
    let waker = Arc::downgrade(&runs);
    let (op, listed) = registry.begin_db_check(
        ctx.locks.clone(),
        Box::new(move || {
            if let Some(runs) = waker.upgrade() {
                runs.wake();
            }
        }),
    );
    let started = runs.start(Run {
        storage,
        server,
        op,
        _listed: listed,
        work: target,
    });
    if let (Err(_), Some(id)) = (&started, queued) {
        drop(Place(&runs, id));
    }
    started.map(|()| doc! {"ok": 1.0})
}

/// A collection being checked, as it was when the command came in.
struct Target {
    db: String,
    coll: String,
    ns: String,
    uuid: Vec<u8>,
}

impl Target {
    fn new(storage: &dyn Storage, db: &str, coll: &str) -> Result<Self, CommandError> {
        Ok(Target {
            db: db.to_string(),
            coll: coll.to_string(),
            ns: format!("{db}.{coll}"),
            uuid: storage.collection_uuid(db, coll).map_err(command_error)?,
        })
    }

    fn uuid(&self) -> Bson {
        Bson::Binary(Binary {
            subtype: BinarySubtype::Uuid,
            bytes: self.uuid.clone(),
        })
    }

    fn uuid_text(&self) -> String {
        bson::uuid::Uuid::from_bytes(self.uuid.clone().try_into().unwrap_or([0; 16])).to_string()
    }

    /// Whether the collection is still the one the command named.
    fn exists(&self, storage: &dyn Storage) -> Result<bool, CommandError> {
        // The view definitions are catalog rows here, not a collection.
        if self.coll == "system.views" {
            return Ok(!crate::ts_buckets::view_definitions(storage, &self.db)?.is_empty());
        }
        Ok(storage
            .collection_exists(&self.db, &self.coll)
            .map_err(command_error)?
            && storage
                .collection_uuid(&self.db, &self.coll)
                .map_err(command_error)?
                == self.uuid)
    }

    /// What mongod reports of the run in its queue and in `currentOp`; a
    /// whole database's has no `secondaryIndexCheckParameters`.
    fn info(&self, o: &Options) -> Document {
        // An `extraIndexKeysCheck`'s own bounds are under its index's NAME.
        let field = match o.param("secondaryIndex") {
            "" => "_id",
            index => index,
        };
        let mut info = doc! {"dbcheck": self.ns.clone(), "uuid": self.uuid()};
        if let Some(params) = &o.params {
            info.insert("secondaryIndexCheckParameters", params.clone());
        }
        info.extend(doc! {
            "start": o.start.clone().unwrap_or_else(|| doc! {field: Bson::MinKey}),
            "end": o.end.clone().unwrap_or_else(|| doc! {field: Bson::MaxKey}),
            "maxDocsPerBatch": o.docs_per_batch,
            "maxBatchTimeMillis": o.batch_millis,
            "maxCount": o.max_count,
            "maxSize": o.max_size,
            "writeConcern": o.write_concern.clone(),
        });
        info
    }
}

enum Work {
    Collection(u64, Target, Box<Options>),
    Database(Vec<Target>),
}

/// One command's work, on its own thread.
struct Run {
    storage: Arc<dyn Storage>,
    server: Arc<ServerParams>,
    /// What `currentOp` lists and `killOp` kills, while `_listed` lives.
    op: Arc<RunningOp>,
    _listed: BuildOpGuard,
    work: Work,
}

impl Run {
    fn interrupted(&self, runs: &DbCheckRuns) -> bool {
        self.op.killed() || runs.stopping()
    }

    /// Count an interrupt check: one for each document or index key read.
    fn checked(&self) {
        secantus_core::deadline::count_check();
        self.op.check_counted();
    }

    /// Take the global lock in `global`, with an execution ticket, after
    /// the state transition lock in IX when `transition`, as mongod's run
    /// does; `None` when the server is stopping or the run was killed. The
    /// kill flag is watched only here: the reads look for a kill
    /// themselves, between two documents.
    fn round(
        &self,
        runs: &DbCheckRuns,
        transition: bool,
        global: Mode,
    ) -> Result<Option<Round>, CommandError> {
        if self.interrupted(runs) {
            return Ok(None);
        }
        let Some((locks, owner)) = self.op.check_locker() else {
            return Ok(Some(Round(None)));
        };
        let mut chain = vec![(Resource::Global, global)];
        if transition {
            chain.insert(0, (Resource::ReplicationStateTransition, Mode::Ix));
        }
        let taken = {
            let _watch = secantus_core::deadline::watch_interrupt(self.op.kill_flag());
            chain.iter().try_for_each(|link| {
                let taken = lock_manager::acquire_chain(locks, owner, std::slice::from_ref(link));
                // Its row has what it took while it waits for the next.
                self.op.check_locked();
                taken
            })
        };
        let refused = lock_manager::take_ticket_error();
        match taken {
            Ok(()) => Ok(Some(Round(Some((locks.clone(), owner))))),
            Err(_) if self.interrupted(runs) => Ok(None),
            Err(e) => Err(refused.unwrap_or_else(|| e.into())),
        }
    }

    /// Write an oplog entry under its locks; `None` as [`Self::round`].
    fn write(
        &self,
        runs: &DbCheckRuns,
        ns: &str,
        entry: Document,
    ) -> Result<Option<Timestamp>, CommandError> {
        let Some(_round) = self.round(runs, true, Mode::Ix)? else {
            return Ok(None);
        };
        append(self.storage.as_ref(), ns, entry).map(Some)
    }

    fn go(&self, runs: &DbCheckRuns) -> Result<(), CommandError> {
        // mongod's run reads with no plan executor: it checks for an
        // interrupt where it says so, never for the clock.
        let _own = secantus_core::deadline::own_checks_only();
        match &self.work {
            Work::Collection(id, target, options) => {
                let _place = Place(runs, *id);
                let checker = Checker {
                    run: self,
                    runs,
                    target,
                    options,
                };
                if !runs.wait_turn(*id, &self.op) {
                    if runs.stopping() {
                        return Ok(());
                    }
                    // Killed in the queue. mongod 8.2.11 leaves it there,
                    // and no later run gets its turn; here its place is
                    // given up.
                    return checker.killed("cluster", "dbCheck failed");
                }
                self.op.check_collection(&target.ns, target.info(options));
                let marker = |kind: &str| {
                    doc! {
                        "dbCheck": target.ns.clone(),
                        "type": kind,
                        "secondaryIndexCheckParameters": options.params.clone().unwrap_or_default(),
                        "uuid": target.uuid(),
                    }
                };
                healthlog(runs, &self.storage, "dbCheckStart", Some((target, options)))?;
                let started = self.write(runs, "admin.$cmd", marker("start"))?;
                let extra_keys = options.param("validateMode") == EXTRA_KEYS;
                let checked = if started.is_none() {
                    Ok(false)
                } else if extra_keys {
                    checker.extra_index_keys()
                } else {
                    checker.documents()
                };
                // The check ends with its stop records however it went.
                let checked = checked.or_else(|e| {
                    self.failed(runs, &e);
                    Ok::<_, CommandError>(true)
                });
                // Killed as it waited to write its stop entry, it has none.
                if !checked? || self.write(runs, "admin.$cmd", marker("stop"))?.is_none() {
                    if runs.stopping() {
                        return Ok(());
                    }
                    // A killed run writes no stop entry to the oplog.
                    if extra_keys {
                        checker.killed("cluster", "dbCheck failed with an uncaught exception")?;
                    } else {
                        checker.killed("collection", UNEXPECTED)?;
                    }
                    return healthlog(runs, &self.storage, "dbCheckStop", Some((target, options)));
                }
                healthlog(runs, &self.storage, "dbCheckStop", Some((target, options)))
            }
            Work::Database(targets) => {
                let options = Options::whole_database();
                let marker = |kind: &str| doc! {"dbCheck": "admin.$cmd", "type": kind};
                healthlog(runs, &self.storage, "dbCheckStart", None)?;
                self.write(runs, "admin.$cmd", marker("start"))?;
                let mut killed = false;
                for target in targets {
                    let checker = Checker {
                        run: self,
                        runs,
                        target,
                        options: &options,
                    };
                    if !self.op.killed() {
                        self.op.check_collection(&target.ns, target.info(&options));
                    }
                    if !checker.documents()? {
                        if runs.stopping() {
                            return Ok(());
                        }
                        // Each collection left is recorded as killed too.
                        checker.killed("collection", UNEXPECTED)?;
                        killed = true;
                    }
                }
                if !killed {
                    self.write(runs, "admin.$cmd", marker("stop"))?;
                    if runs.stopping() {
                        return Ok(());
                    }
                }
                healthlog(runs, &self.storage, "dbCheckStop", None)
            }
        }
    }

    /// A run that could not finish says so in the health log, and on
    /// stderr when even that cannot be written.
    fn failed(&self, runs: &DbCheckRuns, e: &CommandError) {
        let mut record = doc! {"_id": secantus_core::oid::new()};
        if let Work::Collection(_, target, _) = &self.work {
            record.insert("namespace", target.ns.clone());
            record.insert("collectionUUID", target.uuid());
        }
        record.insert("timestamp", bson::DateTime::now());
        record.insert("severity", "error");
        record.insert("msg", "dbCheck failed");
        record.insert("scope", "cluster");
        record.insert("operation", "dbCheckBatch");
        record.insert("data", doc! {"success": false, "error": format!("{e:?}")});
        eprintln!("secantus: dbCheck failed: {e:?}");
        if let Err(log) = runs.health_log.log(&self.storage, record) {
            eprintln!("secantus: dbCheck could not write its health log: {log:?}");
        }
    }
}

fn append(storage: &dyn Storage, ns: &str, entry: Document) -> Result<Timestamp, CommandError> {
    storage
        .append_command_entry(ns, entry)
        .map_err(command_error)
}

fn batch_id() -> Bson {
    Bson::Binary(Binary {
        subtype: BinarySubtype::Uuid,
        bytes: bson::uuid::Uuid::new().bytes().to_vec(),
    })
}

/// Run `f` on one snapshot; the timestamp it read at.
fn at_snapshot<T>(
    storage: &dyn Storage,
    f: impl FnOnce() -> Result<T, CommandError>,
) -> Result<(T, Timestamp), CommandError> {
    let Some((at, _)) = storage.snapshot_clock() else {
        // A store that keeps no history reads what is there.
        let at = storage.current_cluster_time();
        return Ok((f()?, at));
    };
    let mut f = Some(f);
    let mut out = None;
    storage
        .read_at(at, &mut || {
            if let Some(f) = f.take() {
                out = Some(f());
            }
        })
        .map_err(command_error)?;
    let out = out.ok_or_else(|| error(1, "the dbCheck batch was not read"))??;
    Ok((out, at))
}

/// Where a scan in `_id` order goes on from.
#[derive(Clone)]
enum Position {
    Start,
    /// Past this entry of the `_id` index.
    Index(Vec<u8>),
    /// Past this record of a clustered collection.
    Record(RecordId),
    /// Past this `_id`'s KeyString.
    Key(Vec<u8>),
}

/// How a collection is read in `_id` order.
#[derive(Clone, Copy, PartialEq)]
enum Source {
    Index,
    /// A clustered collection's records are in `_id` order.
    Records,
    /// Every document, sorted: view definitions, and a collection whose
    /// `_id` index is collated or missing.
    Sorted,
}

/// One batch of documents.
struct Batch {
    count: i64,
    bytes: i64,
    md5: String,
    /// The last `_id` hashed, as its index key has it.
    last: Option<Bson>,
    at: Position,
    reached_end: bool,
}

/// How a batch's logging went.
enum Logging {
    Logged,
    /// Its write concern failed: the run ends, its failure recorded.
    Failed,
    /// The server is stopping or the run was killed.
    Killed,
}

/// A batch's oplog entry, and what its health-log record adds.
struct Logged<'a> {
    md5: &'a str,
    start: Document,
    end: Document,
    count: i64,
    bytes: i64,
    read_at: Timestamp,
    /// An `extraIndexKeysCheck`'s: the last key, the index's spec, and how
    /// many keys at the end of the batch are the same one.
    keys: Option<(Document, Document, i64)>,
}

fn hex(md5: Md5) -> String {
    md5.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

struct Checker<'a> {
    run: &'a Run,
    runs: &'a DbCheckRuns,
    target: &'a Target,
    options: &'a Options,
}

impl Checker<'_> {
    fn storage(&self) -> &dyn Storage {
        self.run.storage.as_ref()
    }

    /// The record mongod writes when it abandons a check, `msg` and `err`.
    fn abandon(
        &self,
        severity: &str,
        scope: &str,
        msg: &str,
        err: String,
        context: Document,
    ) -> Result<(), CommandError> {
        let mut data = doc! {"success": false, "error": err, "context": context};
        if let Some(params) = &self.options.params {
            data.insert("dbCheckParameters", params.clone());
        }
        self.runs.health_log.log(
            &self.run.storage,
            doc! {
                "_id": secantus_core::oid::new(),
                "namespace": self.target.ns.clone(),
                "collectionUUID": self.target.uuid(),
                "timestamp": bson::DateTime::now(),
                "severity": severity,
                "msg": msg,
                "scope": scope,
                "operation": "dbCheckBatch",
                "data": data,
            },
        )
    }

    /// The record of a check `killOp` ended.
    fn killed(&self, scope: &str, msg: &str) -> Result<(), CommandError> {
        let err = "Interrupted: operation was interrupted".to_string();
        self.abandon("error", scope, msg, err, Document::new())
    }

    /// [`Self::abandon`] a collection that was dropped.
    fn gone(&self, msg: &str, context: Document) -> Result<(), CommandError> {
        self.abandon(
            "warning",
            "cluster",
            msg,
            format!(
                "NamespaceNotFound: Collection under dbCheck no longer exists; cannot find \
                 collection for ns {} and uuid {}",
                self.target.ns,
                self.target.uuid_text()
            ),
            context,
        )
    }

    /// Write a batch's oplog entry; every
    /// `dbCheckHealthLogEveryNBatches`th of a collection's is recorded in
    /// the health log too. [`Logging::Killed`] when the server is stopping
    /// or the run was killed.
    fn log_batch(&self, number: i64, batch: Logged<'_>) -> Result<Logging, CommandError> {
        let every = self
            .run
            .server
            .number("dbCheckHealthLogEveryNBatches", 25)
            .max(1);
        let record = number % every == 0;
        let ns = &self.target.ns;
        let id = batch_id();
        let mut entry = doc! {
            "dbCheck": ns.clone(),
            "type": "batch",
            "md5": batch.md5,
            "minKey": Bson::MinKey,
            "maxKey": Bson::MaxKey,
        };
        if let Some(params) = &self.options.params {
            entry.insert("batchStart", batch.start.clone());
            entry.insert("batchEnd", batch.end.clone());
            entry.insert("readTimestamp", batch.read_at);
            entry.insert("secondaryIndexCheckParameters", params.clone());
            entry.insert("logBatchToHealthLog", record);
            entry.insert("batchId", id.clone());
            if let Some((last, ..)) = &batch.keys {
                entry.insert("lastKeyChecked", last.clone());
            }
        } else {
            // A whole database's entries have their bounds here instead.
            let value = |d: &Document| d.values().next().cloned().unwrap_or(Bson::Null);
            entry.insert("minKey", value(&batch.start));
            entry.insert("maxKey", value(&batch.end));
            entry.insert("readTimestamp", batch.read_at);
        }
        let Some(ts) = self.run.write(self.runs, ns, entry)? else {
            return Ok(Logging::Killed);
        };
        if !self.wait_for_write_concern()? {
            return Ok(Logging::Killed);
        }
        // A write concern one node cannot satisfy fails mongod 8.2.11's
        // wait, which ends the run with this record in place of the
        // batch's (`w: 2`, measured 2026-12-07).
        if let Some((_, name, msg)) =
            crate::unsatisfied_write_concern(self.options.write_concern.get("w"))
        {
            self.abandon(
                "error",
                "collection",
                "dbCheck failed waiting for writeConcern",
                format!("{name}: {msg}"),
                doc! {"lastKey": Document::new()},
            )?;
            return Ok(Logging::Failed);
        }
        if !record {
            return Ok(Logging::Logged);
        }
        let mut data = Document::new();
        if self.options.params.is_some() {
            data.insert("batchId", id);
        }
        data.insert("success", true);
        data.insert("count", batch.count);
        data.insert("bytes", batch.bytes);
        data.insert("md5", doc! {"expected": batch.md5, "found": batch.md5});
        data.insert("batchStart", batch.start);
        data.insert("batchEnd", batch.end);
        data.insert(
            "nConsecutiveIdenticalIndexKeysSeenAtEnd",
            batch.keys.as_ref().map_or(0_i64, |(_, _, n)| *n),
        );
        data.insert("readTimestamp", batch.read_at);
        if let Some((_, spec, _)) = batch.keys {
            data.insert("indexSpec", spec);
        }
        data.insert(
            "optime",
            doc! {"ts": ts, "t": self.storage().current_term()},
        );
        if let Some(params) = &self.options.params {
            data.insert("dbCheckParameters", params.clone());
        }
        self.runs.health_log.log(
            &self.run.storage,
            doc! {
                "_id": secantus_core::oid::new(),
                "namespace": ns.clone(),
                "collectionUUID": self.target.uuid(),
                "timestamp": bson::DateTime::now(),
                "severity": "info",
                "msg": "dbCheck batch consistent",
                "scope": "cluster",
                "operation": "dbCheckBatch",
                "data": data,
            },
        )?;
        Ok(Logging::Logged)
    }

    /// The interrupt checks of mongod 8.2.11's `waitForWriteConcern` for a
    /// batch's oplog entry, which on one node is already durable and
    /// majority-committed when it is waited for; `false` as [`Run::round`].
    ///
    /// Its sync mode is `j`'s, or `fsync`'s, or for a majority with `j`
    /// unset the journal's (`writeConcernMajorityJournalDefault`). Under
    /// `fsync` or the journal it first waits for no oplog holes: the
    /// oplog's locks and two checks more. Then a journal wait with no other
    /// node to wait for waits for the journal flusher's next flush (a
    /// check before the wait and one on the wake), and one with other
    /// nodes to wait for (a majority, or `w` above 1) only triggers the
    /// flush and waits for replication instead: three checks. Each count
    /// past the locks was measured (2026-12-07, against `{w: 1}`: `fsync`
    /// 4 more, `j` 6, a majority 7, a majority under `j: false` 3).
    fn wait_for_write_concern(&self) -> Result<bool, CommandError> {
        let wc = &self.options.write_concern;
        let others = match wc.get("w") {
            Some(Bson::String(_)) => true,
            Some(w) => crate::util::as_i64(w).is_some_and(|w| w > 1),
            None => false,
        };
        let flag = |name: &str| wc.get(name).map(crate::util::truthy);
        let (journal, fsync) = match (flag("j"), flag("fsync")) {
            (_, Some(true)) => (false, true),
            (Some(j), _) => (j, false),
            (None, _) => (others, false),
        };
        let count = |n: usize| {
            for _ in 0..n {
                self.run.checked();
            }
        };
        if journal || fsync {
            if self.run.round(self.runs, true, Mode::Is)?.is_none() {
                return Ok(false);
            }
            count(2);
        }
        if others {
            count(3);
        } else if journal {
            count(2);
        }
        Ok(!self.run.interrupted(self.runs))
    }

    /// Check the collection's documents; `false` when the server is
    /// stopping or the run was killed.
    fn documents(&self) -> Result<bool, CommandError> {
        if self.run.interrupted(self.runs) {
            return Ok(false);
        }
        let storage = self.storage();
        let Target { db, coll, .. } = self.target;
        let gone = || {
            self.gone(
                "abandoning dbCheck batch because collection no longer exists",
                Document::new(),
            )
        };
        // mongod looks the collection up under a lock of its own.
        if self.run.round(self.runs, false, Mode::Is)?.is_none() {
            return Ok(false);
        }
        if !self.target.exists(storage)? {
            gone()?;
            return Ok(true);
        }
        let collection = storage
            .get_collection_options(db, coll)
            .map_err(command_error)?;
        let collation = collection
            .get_document("collation")
            .ok()
            .and_then(secantus_core::collation::parse);
        let source = if coll == "system.views" {
            Source::Sorted
        } else if collection.contains_key("clusteredIndex") {
            Source::Records
        } else if storage
            .list_indexes(db, coll)
            .map_err(command_error)?
            .iter()
            .any(|i| i.get_str("name") == Ok("_id_"))
        {
            Source::Index
        } else {
            Source::Sorted
        };
        let scan = Scan {
            source,
            collation,
            start: self.options.start.clone(),
            end: bound(
                self.options
                    .end
                    .as_ref()
                    .unwrap_or(&doc! {"_id": Bson::MaxKey}),
            )?,
            low: bound(
                self.options
                    .start
                    .as_ref()
                    .unwrap_or(&doc! {"_id": Bson::MinKey}),
            )?,
        };
        // mongod's total is the whole collection's, whatever the bounds.
        let total = storage
            .collection_sizes(db, coll)
            .map_err(command_error)?
            .records;
        self.run.op.check_progress(0, total);
        let mut throttle = Throttle::new();
        let mut start = scan
            .start
            .clone()
            .unwrap_or_else(|| doc! {"_id": Bson::MinKey});
        let last_end = self
            .options
            .end
            .clone()
            .unwrap_or_else(|| doc! {"_id": Bson::MaxKey});
        let (mut at, mut count, mut bytes) = (Position::Start, 0_i64, 0_i64);
        for number in 1.. {
            let Some(round) = self.run.round(self.runs, false, Mode::Is)? else {
                return Ok(false);
            };
            let read = at_snapshot(storage, || {
                self.read_batch(&scan, at.clone(), &mut throttle)
            });
            drop(round);
            // A collection dropped under the read looks like one that came
            // to its end: nothing of such a batch is written.
            if !self.target.exists(storage)? {
                gone()?;
                return Ok(true);
            }
            let (batch, read_at) = read?;
            let Some(batch) = batch else {
                return Ok(false);
            };
            let end = match (&batch.last, batch.reached_end) {
                (Some(id), false) => doc! {"_id": id.clone()},
                _ => last_end.clone(),
            };
            let logged = self.log_batch(
                number,
                Logged {
                    md5: &batch.md5,
                    start,
                    end: end.clone(),
                    count: batch.count,
                    bytes: batch.bytes,
                    read_at,
                    keys: None,
                },
            )?;
            match logged {
                Logging::Logged => {}
                Logging::Failed => return Ok(true),
                Logging::Killed => return Ok(false),
            }
            count += batch.count;
            bytes += batch.bytes;
            self.run.op.check_progress(count, total);
            if batch.reached_end
                || count >= self.options.max_count
                || bytes >= self.options.max_size
            {
                break;
            }
            start = end;
            at = batch.at;
        }
        Ok(true)
    }

    /// Hash documents from `at` on until the batch is full; `None` when the
    /// server is stopping or the run was killed.
    fn read_batch(
        &self,
        scan: &Scan,
        at: Position,
        throttle: &mut Throttle,
    ) -> Result<Option<Batch>, CommandError> {
        let limit = self.options.docs_per_batch.min(self.options.max_count);
        let deadline =
            Instant::now() + Duration::from_millis(self.options.batch_millis.max(0) as u64);
        let mut md5 = Md5::new();
        let mut batch = Batch {
            count: 0,
            bytes: 0,
            md5: String::new(),
            last: None,
            at,
            reached_end: false,
        };
        let mut next = batch.at.clone();
        'read: loop {
            let rows = scan.rows(self.storage(), self.target, &next)?;
            let Some((_, last)) = rows.last() else {
                batch.reached_end = true;
                break;
            };
            next = last.clone();
            for (raw, position) in rows {
                let d = crate::bsondoc::from_bytes(&raw).map_err(|e| error(1, e.to_string()))?;
                let id = d.get("_id").cloned().unwrap_or(Bson::Null);
                let key = key_bytes(&[(&id, false)], scan.collation.as_ref())?;
                // The start is excluded, and everything that begins with it.
                if key.as_slice() <= scan.low.as_slice() || key.starts_with(&scan.low) {
                    continue;
                }
                if key.as_slice() > scan.end.as_slice() && !key.starts_with(&scan.end) {
                    batch.reached_end = true;
                    break 'read;
                }
                let size = raw.len() as i64;
                if batch.count > 0
                    && (batch.count >= limit
                        || batch.bytes + size > self.options.max_size
                        || Instant::now() >= deadline)
                {
                    break 'read;
                }
                md5.update(&raw);
                batch.count += 1;
                batch.bytes += size;
                batch.last = Some(shown(&id, scan.collation.as_ref()));
                batch.at = position;
                self.run.checked();
                if !throttle.wait(raw.len(), self.run, self.runs) {
                    return Ok(None);
                }
            }
        }
        batch.md5 = hex(md5);
        Ok(Some(batch))
    }
}

/// A scan of one collection's documents in `_id` order, between two bounds.
struct Scan {
    source: Source,
    collation: Option<secantus_core::collation::Collation>,
    start: Option<Document>,
    low: Vec<u8>,
    end: Vec<u8>,
}

impl Scan {
    /// The next documents after `at`, each with its own position; none at
    /// the end.
    fn rows(
        &self,
        storage: &dyn Storage,
        target: &Target,
        at: &Position,
    ) -> Result<Vec<(Vec<u8>, Position)>, CommandError> {
        let Target { db, coll, .. } = target;
        let cannot = || error(1, "this storage backend cannot be read in batches");
        match self.source {
            Source::Index => {
                let first: Vec<Bson> = self
                    .start
                    .iter()
                    .flat_map(|d| d.values().take(1).cloned())
                    .collect();
                let from = match at {
                    Position::Index(resume) => IndexFrom::Resume(resume),
                    // A bound is compared with no collation, so it is no
                    // place in a collated index: that is read from its edge.
                    _ if first.is_empty() || self.collation.is_some() => IndexFrom::Edge,
                    _ => IndexFrom::Values(&first),
                };
                let entries = storage
                    .index_entries_from(db, coll, "_id_", from, None, CHUNK, false)
                    .map_err(command_error)?
                    .ok_or_else(cannot)?;
                let rids: Vec<RecordId> = entries.iter().map(|e| e.rid.clone()).collect();
                let docs = storage
                    .records_by_id(db, coll, &rids)
                    .map_err(command_error)?
                    .ok_or_else(cannot)?;
                entries
                    .into_iter()
                    .zip(docs)
                    .map(|(entry, raw)| {
                        // One snapshot holds both or neither.
                        let raw = raw.ok_or_else(|| {
                            error(
                                1,
                                format!("{db}.{coll}: an _id index entry has no document"),
                            )
                        })?;
                        Ok((raw, Position::Index(entry.resume)))
                    })
                    .collect()
            }
            Source::Records => {
                let after = match at {
                    Position::Record(rid) => Some(rid.clone()),
                    _ => None,
                };
                Ok(storage
                    .records_after(db, coll, after, CHUNK, false)
                    .map_err(command_error)?
                    .ok_or_else(cannot)?
                    .into_iter()
                    .map(|(rid, raw)| (raw, Position::Record(rid)))
                    .collect())
            }
            Source::Sorted => {
                let mut rows = Vec::new();
                for (id, raw) in sorted_rows(storage, db, coll)? {
                    let key = key_bytes(&[(&id, false)], self.collation.as_ref())?;
                    if !matches!(at, Position::Key(after) if key <= *after) {
                        rows.push((raw, key));
                    }
                }
                rows.sort_by(|a, b| a.1.cmp(&b.1));
                Ok(rows
                    .into_iter()
                    .map(|(raw, key)| (raw, Position::Key(key)))
                    .collect())
            }
        }
    }
}

/// A value's KeyString, for an order or a digest.
fn key_bytes(
    values: &[(&Bson, bool)],
    collation: Option<&secantus_core::collation::Collation>,
) -> Result<Vec<u8>, CommandError> {
    crate::key_string::encode_key(values, collation).map_err(|u| {
        error(
            115,
            format!("dbCheck of a key holding {} is not supported", u.0),
        )
    })
}

/// A `start` or `end` as a KeyString prefix: its first field's value,
/// whatever the field is called, with no collation. `{}` is the empty
/// prefix, which every key begins with.
fn bound(d: &Document) -> Result<Vec<u8>, CommandError> {
    let Some(v) = d.values().next() else {
        return Ok(Vec::new());
    };
    let mut b = key_bytes(&[(v, false)], None)?;
    b.pop(); // the bound is a prefix: no kEnd
    Ok(b)
}

/// A value as its index key holds it: a collated string is the collator's
/// sort key.
fn shown(v: &Bson, collation: Option<&secantus_core::collation::Collation>) -> Bson {
    match (v, collation) {
        (Bson::String(s), Some(c)) => {
            let k = secantus_core::collation::sort_key(s, c);
            let k = k.strip_suffix(&[0]).unwrap_or(&k).to_vec();
            crate::bsondoc::string_from_bytes(k)
        }
        _ => v.clone(),
    }
}

/// The collection's documents in `_id` order, each with its `_id`.
fn sorted_rows(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
) -> Result<Vec<(Bson, Vec<u8>)>, CommandError> {
    // The view definitions are catalog rows here, read as mongod stores them.
    if coll == "system.views" {
        let mut defs = crate::ts_buckets::view_definitions(storage, db)?;
        defs.sort_by(|a, b| {
            a.get_str("_id")
                .unwrap_or("")
                .cmp(b.get_str("_id").unwrap_or(""))
        });
        return defs
            .into_iter()
            .map(|d| {
                let raw = crate::bsondoc::to_vec(&d).map_err(|e| error(1, e.to_string()))?;
                Ok((d.get("_id").cloned().unwrap_or(Bson::Null), raw))
            })
            .collect();
    }
    let rows = storage
        .find(db, coll, &Document::new(), Some(&doc! {"_id": 1}), None)
        .map_err(crate::util::command_error)?;
    rows.into_iter()
        .map(|raw| {
            let d = crate::bsondoc::from_bytes(&raw).map_err(|e| error(1, e.to_string()))?;
            Ok((d.get("_id").cloned().unwrap_or(Bson::Null), raw))
        })
        .collect()
}

/// A start or stop record in `local.system.healthlog`.
fn healthlog(
    runs: &DbCheckRuns,
    storage: &Arc<dyn Storage>,
    operation: &str,
    collection: Option<(&Target, &Options)>,
) -> Result<(), CommandError> {
    let mut record = doc! {"_id": secantus_core::oid::new()};
    if let Some((target, _)) = collection {
        record.insert("namespace", target.ns.clone());
        record.insert("collectionUUID", target.uuid());
    }
    record.insert("timestamp", bson::DateTime::now());
    record.insert("severity", "info");
    record.insert("msg", "");
    record.insert("scope", "cluster");
    record.insert("operation", operation);
    if let Some((_, options)) = collection {
        record.insert(
            "data",
            doc! {"dbCheckParameters": options.params.clone().unwrap_or_default()},
        );
    }
    runs.health_log.log(storage, record)
}

/// Write a record that had been buffered. The check it is from may be over,
/// so a failure is the server's to report.
fn write_buffered(next: Buffered) {
    if let Err(e) = insert_healthlog(next.storage.as_ref(), next.record) {
        eprintln!("secantus: dbCheck could not write its health log: {e:?}");
    }
}

fn insert_healthlog(storage: &dyn crate::Storage, record: Document) -> Result<(), CommandError> {
    if !storage
        .collection_exists("local", HEALTHLOG)
        .map_err(crate::util::command_error)?
    {
        storage
            .create_collection_with_options(
                "local",
                HEALTHLOG,
                &doc! {"capped": true, "size": 100_000_000_i64, "autoIndexId": false},
            )
            .map_err(crate::util::command_error)?;
    }
    let bytes = crate::bsondoc::to_vec(&record).map_err(|e| error(1, e.to_string()))?;
    storage
        .insert("local", HEALTHLOG, vec![bytes], true)
        .map_err(crate::util::command_error)?;
    Ok(())
}

/// How many bytes a RecordId adds to the index key it ends (mongod's
/// `KeyString::appendRecordId`).
fn record_id_size(rid: &RecordId) -> i64 {
    match rid {
        // Ten bits in the two end bytes, eight in each byte between them.
        RecordId::Long(n) => {
            let bits = 64 - n.leading_zeros();
            2 + i64::from(bits.saturating_sub(10).div_ceil(8))
        }
        // The bytes, then their length in groups of seven bits.
        RecordId::Bytes(b) => {
            let bits = usize::BITS - b.len().leading_zeros();
            b.len() as i64 + i64::from(bits.div_ceil(7).max(1))
        }
    }
}

/// What mongod adds to an index key's size, RecordId included, and to a
/// looked-up document's when it throttles them (`sizeof` its `Value` and
/// `RecordId`).
const THROTTLE_OVERHEAD: usize = 32;
const EXTRA_KEYS_COLLECTION_GONE: &str =
    "abandoning dbCheck extra index keys check because collection no longer exists";

/// A key's KeyString with its RecordId: its size in mongod.
fn key_size(k: &IndexKeyRow) -> usize {
    k.key.len() + record_id_size(&k.rid) as usize
}

/// The first bytes after every entry of the key `key`, which its end byte
/// closes.
fn past(key: &[u8]) -> Vec<u8> {
    let mut b = key.to_vec();
    if let Some(end) = b.last_mut() {
        *end += 1;
    }
    b
}

/// The index an `extraIndexKeysCheck` checks, and its bounds.
struct CheckedIndex {
    name: String,
    /// As mongod shows it, with no field that is this server's own.
    spec: Document,
    fields: Vec<String>,
    ordering: Ordering,
    /// The KeyString version its keys are in (V0 for a `v: 1` index).
    version: Version,
    /// Where the check starts and ends, as KeyString prefixes and as
    /// documents.
    low: Vec<u8>,
    high: Vec<u8>,
    start: Document,
    end: Document,
}

impl CheckedIndex {
    /// A key as a document of the index's fields; a collated string is the
    /// collator's sort key.
    fn document(&self, key: &IndexKeyRow) -> Document {
        let values = key.values.iter().cloned();
        self.fields.iter().cloned().zip(values).collect()
    }

    /// The bound the hash read makes of a key: its decoded values written
    /// again, as a KeyString prefix. As in mongod 8.2.11 this is not always
    /// the key read: a `Decimal128` between 2**53 and 2**55 with a fraction
    /// can decode as another number (RM-892). A collated string is the
    /// collator's sort key already.
    fn decoded_bound(&self, key: &IndexKeyRow) -> Result<Vec<u8>, CommandError> {
        let mut b = Builder::new(self.version, self.ordering);
        for v in &key.values {
            b.append_bson_element(v)
                .map_err(|e| error(1, format!("a dbCheck bound has no key: {e:?}")))?;
        }
        Ok(b.buffer().to_vec())
    }
}

/// Why a read of an index stopped before its end.
enum Stop {
    /// The server is stopping or the run was killed.
    Interrupted,
    CollectionGone,
    IndexGone,
    Failed(CommandError),
}

impl From<CommandError> for Stop {
    fn from(e: CommandError) -> Self {
        Stop::Failed(e)
    }
}

/// An index's key, and its document when that is looked up and is there.
type Entry = (IndexKeyRow, Option<Vec<u8>>);

/// One snapshot's walk over an index's keys up to the check's end, each
/// paid for as it is reached.
struct Walk<'a> {
    checker: &'a Checker<'a>,
    index: &'a CheckedIndex,
    throttle: &'a RefCell<Throttle>,
    high: &'a [u8],
    from: Vec<u8>,
    past: bool,
    /// The keys read ahead, each with its document when those are looked up.
    page: VecDeque<Entry>,
    lookup: bool,
    /// The table the keys came from.
    table: Option<String>,
}

impl<'a> Walk<'a> {
    fn new(
        checker: &'a Checker<'a>,
        index: &'a CheckedIndex,
        throttle: &'a RefCell<Throttle>,
        high: &'a [u8],
        from: &[u8],
        lookup: bool,
    ) -> Self {
        Walk {
            checker,
            index,
            throttle,
            high,
            from: from.to_vec(),
            past: false,
            page: VecDeque::new(),
            lookup,
            table: None,
        }
    }

    fn pay(&self, size: usize) -> Result<(), Stop> {
        let Checker { run, runs, .. } = self.checker;
        if self.throttle.borrow_mut().wait(size, run, runs) {
            Ok(())
        } else {
            Err(Stop::Interrupted)
        }
    }

    /// Go on from the first key at or after `from`.
    fn seek(&mut self, from: Vec<u8>) {
        self.page.clear();
        self.from = from;
        self.past = false;
    }

    fn next(&mut self) -> Result<Option<Entry>, Stop> {
        if self.page.is_empty() {
            let storage = self.checker.storage();
            let Target { db, coll, .. } = self.checker.target;
            let page = storage
                .index_keys_page(db, coll, &self.index.name, &self.from, self.past, CHUNK)
                .map_err(command_error)?
                .ok_or(Stop::IndexGone)?;
            // The name may be another index's by now.
            if self.table.as_ref().is_some_and(|t| *t != page.table) {
                return Err(Stop::IndexGone);
            }
            self.table = Some(page.table);
            if let Some(last) = page.keys.last() {
                self.from = last.entry.clone();
                self.past = true;
            }
            let docs = if self.lookup {
                let rids: Vec<RecordId> = page.keys.iter().map(|k| k.rid.clone()).collect();
                storage
                    .records_by_id(db, coll, &rids)
                    .map_err(command_error)?
                    .ok_or_else(|| error(1, "this storage backend cannot be read in batches"))?
            } else {
                vec![None; page.keys.len()]
            };
            self.page = page.keys.into_iter().zip(docs).collect();
        }
        let Some((key, doc)) = self.page.pop_front() else {
            return Ok(None);
        };
        if key.key.as_slice() > self.high && !key.key.starts_with(self.high) {
            return Ok(None);
        }
        self.checker.run.checked();
        self.pay(key_size(&key) + THROTTLE_OVERHEAD)?;
        Ok(Some((key, doc)))
    }
}

/// What a batch's first read of its keys found.
#[derive(Default)]
struct LookedUp {
    count: i64,
    /// With each key's RecordId: what `maxSize` counts.
    size: i64,
    last: Option<IndexKeyRow>,
    /// How often a key was followed by one that is the same. As in mongod
    /// 8.2.11, a change of key starts it again only within a snapshot: one
    /// that ends a snapshot leaves it, and the next one counts on.
    same: i64,
    /// The key the next batch starts at; none at the end of the check.
    next: Option<IndexKeyRow>,
}

/// What a batch's second read of its keys hashed.
struct Hashed {
    md5: String,
    count: i64,
    bytes: i64,
    /// How many of the keys are the last one looked up.
    same: i64,
}

impl Checker<'_> {
    /// `validateMode: "extraIndexKeysCheck"` (RM-416, RM-688): the named
    /// index's keys, from `start` to `end` (the first field's MinKey to its
    /// MaxKey), in batches. A batch reads its keys twice, each key under
    /// the throttle:
    /// - first to look up each key's document (unless
    ///   `skipLookupForExtraKeys`) and to find where the batch ends
    ///   ([`Self::look_up`]);
    /// - then on one new snapshot, whose timestamp its oplog entry carries,
    ///   to hash the keys' KeyStrings ([`Self::hash_keys`]), between bounds
    ///   made of the batch's decoded keys
    ///   ([`CheckedIndex::decoded_bound`]).
    ///
    /// `false` when the server is stopping or the run was killed.
    fn extra_index_keys(&self) -> Result<bool, CommandError> {
        let Some(index) = self.checked_index()? else {
            return Ok(true);
        };
        let throttle = RefCell::new(Throttle::new());
        let (mut count, mut size) = (0_i64, 0_i64);
        let mut start = index.start.clone();
        // As the context of a record names it: the first batch's as given.
        let mut first_key = self
            .target
            .info(self.options)
            .get_document("start")
            .cloned()
            .unwrap_or_default();
        let mut from = index.low.clone();
        let mut hash_from = index.low.clone();
        for number in 1.. {
            let mut found = LookedUp::default();
            let hashed = self
                .look_up(&index, &throttle, &from, &mut found)
                .and_then(|()| {
                    let high = match (&found.next, &found.last) {
                        (Some(_), Some(last)) => index.decoded_bound(last)?,
                        _ => index.high.clone(),
                    };
                    let last = found.last.as_ref();
                    self.hash_keys(&index, &throttle, &hash_from, &high, last)
                });
            let (hashed, read_at) = match hashed {
                Ok(hashed) => hashed,
                Err(Stop::Interrupted) => return Ok(false),
                Err(Stop::Failed(e)) => return Err(e),
                Err(stop) => {
                    // A batch that had read no key says nothing of itself.
                    let context = found.last.map_or_else(Document::new, |last| {
                        doc! {
                            "indexSpec": index.spec.clone(),
                            "firstKey": first_key,
                            "lastKey": unnamed(&last),
                        }
                    });
                    if matches!(stop, Stop::CollectionGone)
                        || !self.target.exists(self.storage())?
                    {
                        self.gone(EXTRA_KEYS_COLLECTION_GONE, context)?;
                    } else {
                        self.index_gone(&index.name, context)?;
                    }
                    return Ok(true);
                }
            };
            let last = found
                .last
                .as_ref()
                .map(|k| index.document(k))
                .unwrap_or_default();
            let logged = self.log_batch(
                number,
                Logged {
                    md5: &hashed.md5,
                    start,
                    end: if found.next.is_some() {
                        last.clone()
                    } else {
                        index.end.clone()
                    },
                    count: hashed.count,
                    bytes: hashed.bytes,
                    read_at,
                    keys: Some((last, index.spec.clone(), hashed.same)),
                },
            )?;
            match logged {
                Logging::Logged => {}
                Logging::Failed => return Ok(true),
                Logging::Killed => return Ok(false),
            }
            // These limits count what was looked up, not what was hashed.
            count += found.count;
            size += found.size;
            let Some(next) = found.next else { break };
            if count >= self.options.max_count || size >= self.options.max_size {
                break;
            }
            start = index.document(&next);
            first_key = unnamed(&next);
            hash_from = index.decoded_bound(&next)?;
            from = next.key;
        }
        Ok(true)
    }

    fn index_gone(&self, name: &str, context: Document) -> Result<(), CommandError> {
        self.abandon(
            "warning",
            "cluster",
            "abandoning dbCheck extra index keys check because index no longer exists",
            format!(
                "IndexNotFound: cannot find index {name} for ns {} and uuid {}",
                self.target.ns,
                self.target.uuid_text()
            ),
            context,
        )
    }

    /// The index to check; `None` when the check is abandoned, which the
    /// health log says.
    fn checked_index(&self) -> Result<Option<CheckedIndex>, CommandError> {
        let storage = self.storage();
        let Target { db, coll, ns, .. } = self.target;
        let name = self.options.param("secondaryIndex");
        if !self.target.exists(storage)? {
            self.gone(EXTRA_KEYS_COLLECTION_GONE, Document::new())?;
            return Ok(None);
        }
        let specs = storage.list_indexes(db, coll).map_err(command_error)?;
        let spec = specs.iter().find(|s| s.get_str("name") == Ok(name));
        let clustered = storage
            .get_collection_options(db, coll)
            .map_err(command_error)?
            .contains_key("clusteredIndex");
        if clustered && name == "_id_" {
            self.abandon(
                "warning",
                "cluster",
                "skipping dbCheck extra index keys check on the _id index because the target \
                 collection is a clustered collection that doesn't have an _id index",
                "DbCheckAttemptOnClusteredCollectionIdIndex: Clustered collection doesn't have \
                 an _id index."
                    .into(),
                Document::new(),
            )?;
            return Ok(None);
        }
        let Some(spec) = spec else {
            self.index_gone(name, Document::new())?;
            return Ok(None);
        };
        let (mut fields, mut directions) = (Vec::new(), Vec::new());
        for (path, v) in spec.get_document("key").ok().into_iter().flatten() {
            let descending = match v {
                Bson::String(s) if s == "hashed" => false,
                // mongod 8.2.11 abandons the check of every other kind
                // (text, 2dsphere, 2d, wildcard), writing no batch.
                _ if matches!(v, Bson::String(_)) || path == "$**" || path.ends_with(".$**") => {
                    self.abandon(
                        "warning",
                        "cluster",
                        "abandoning dbCheck extra index keys check because index type is not \
                         supported",
                        format!(
                            "IndexOptionsConflict: index type is not supported, indexName: \
                             {name} for ns {ns} and uuid {}",
                            self.target.uuid_text()
                        ),
                        Document::new(),
                    )?;
                    return Ok(None);
                }
                Bson::Double(n) => *n < 0.0,
                Bson::Decimal128(n) => n.to_string().starts_with('-'),
                other => crate::util::as_i64(other).is_some_and(|n| n < 0),
            };
            fields.push(path.clone());
            directions.push(if descending { -1 } else { 1 });
        }
        let first = fields.first().map_or("_id", String::as_str);
        // A bound's values are the index's fields', whatever it calls them.
        let renamed = |given: &Option<Document>, default: Bson| match given {
            Some(d) => d
                .iter()
                .enumerate()
                .map(|(i, (k, v))| (fields.get(i).unwrap_or(k).clone(), v.clone()))
                .collect::<Document>(),
            None => doc! {first: default},
        };
        let start = renamed(&self.options.start, Bson::MinKey);
        let end = renamed(&self.options.end, Bson::MaxKey);
        if start.is_empty() || end.is_empty() {
            self.abandon(
                "error",
                "index",
                "abandoning dbCheck extra index keys check because of error with batching",
                "NoSuchKey: could not create batch bounds because of error while batching".into(),
                Document::new(),
            )?;
            return Ok(None);
        }
        let collation = spec
            .get_document("collation")
            .ok()
            .and_then(secantus_core::collation::parse);
        let ordering = Ordering::from_directions(&directions);
        let version = match spec.get("v").and_then(crate::util::as_i64) {
            Some(1) => Version::V0,
            _ => Version::V1,
        };
        // A prefix: no end byte.
        let bound = |d: &Document| {
            let mut b = Builder::new(version, ordering);
            let sort_key = |s: &str| {
                collation
                    .as_ref()
                    .map(|c| secantus_core::collation::sort_key(s, c))
            };
            let transform = |s: &str| sort_key(s).unwrap_or_default();
            for v in d.values().take(fields.len()) {
                let appended = if collation.is_some() {
                    b.append_bson_element_with(v, Some(&transform))
                } else {
                    b.append_bson_element(v)
                };
                appended.map_err(|e| error(1, format!("a dbCheck bound has no key: {e:?}")))?;
            }
            Ok::<_, CommandError>(b.buffer().to_vec())
        };
        let (low, high) = (bound(&start)?, bound(&end)?);
        let mut shown_spec = spec.clone();
        for field in crate::admin::INDEX_CATALOG_ONLY {
            shown_spec.remove(field);
        }
        Ok(Some(CheckedIndex {
            name: name.to_string(),
            spec: shown_spec,
            fields,
            ordering,
            version,
            low,
            high,
            start,
            end,
        }))
    }

    /// Read a batch's keys from `from` on, looking up each one's document,
    /// and find where it ends. A snapshot ends after
    /// `dbCheckMaxTotalIndexKeysPerSnapshot` keys; a batch after
    /// `maxDocsPerBatch` keys or `maxBatchTimeMillis`. Both end only where
    /// the key changes, or else after
    /// `dbCheckMaxConsecutiveIdenticalIndexKeysPerSnapshot` keys that are
    /// the same, the rest of which no batch checks.
    fn look_up(
        &self,
        index: &CheckedIndex,
        throttle: &RefCell<Throttle>,
        from: &[u8],
        found: &mut LookedUp,
    ) -> Result<(), Stop> {
        let storage = self.storage();
        let Target { db, coll, .. } = self.target;
        let deadline =
            Instant::now() + Duration::from_millis(self.options.batch_millis.max(0) as u64);
        let mut from = from.to_vec();
        loop {
            if !self.target.exists(storage)? {
                return Err(Stop::CollectionGone);
            }
            let mut extra = Vec::new();
            let mut table = None;
            let round = self.run.round(self.runs, false, Mode::Is)?;
            let round = round.ok_or(Stop::Interrupted)?;
            let (read, _) = at_snapshot(storage, || {
                let lookup = !self.skips_lookup();
                let mut walk = Walk::new(self, index, throttle, &index.high, &from, lookup);
                let read = self.look_up_snapshot(&mut walk, deadline, found, &mut extra);
                table = walk.table;
                Ok(read)
            })?;
            drop(round);
            let more = read?;
            // A collection or index dropped under the read looks like one
            // whose documents are gone: nothing it found is recorded.
            if !extra.is_empty() {
                if !self.target.exists(storage)? {
                    return Err(Stop::CollectionGone);
                }
                let now = storage
                    .index_keys_page(db, coll, &index.name, &[], false, 0)
                    .map_err(command_error)?;
                if now.map(|page| page.table) != table {
                    return Err(Stop::IndexGone);
                }
                for (key, doc) in extra {
                    self.log_extra_key(index, &key, doc)?;
                }
            }
            match more {
                Some(next) => from = next,
                None => return Ok(()),
            }
        }
    }

    fn skips_lookup(&self) -> bool {
        self.options
            .params
            .as_ref()
            .is_some_and(|p| p.get_bool("skipLookupForExtraKeys") == Ok(true))
    }

    /// One snapshot of [`Self::look_up`]: the key the batch goes on from on
    /// the next one, or `None` at the batch's end. `extra` gets each key
    /// its document does not give, with the document.
    fn look_up_snapshot(
        &self,
        walk: &mut Walk<'_>,
        deadline: Instant,
        found: &mut LookedUp,
        extra: &mut Vec<Entry>,
    ) -> Result<Option<Vec<u8>>, Stop> {
        let server = &self.run.server;
        let per_snapshot = server.number("dbCheckMaxTotalIndexKeysPerSnapshot", 1000);
        let most_same = server.number("dbCheckMaxConsecutiveIdenticalIndexKeysPerSnapshot", 1000);
        let Target { db, coll, .. } = self.target;
        let mut in_snapshot = 0_i64;
        let mut at = walk.next()?;
        while let Some((key, doc)) = at {
            if walk.lookup {
                let given = match &doc {
                    Some(raw) => {
                        walk.pay(raw.len() + THROTTLE_OVERHEAD)?;
                        self.storage()
                            .record_gives_index_key(
                                db,
                                coll,
                                &walk.index.name,
                                &key.rid,
                                raw,
                                &key.entry,
                            )
                            .map_err(command_error)?
                            .ok_or(Stop::IndexGone)?
                    }
                    None => false,
                };
                if !given {
                    extra.push((key.clone(), doc));
                }
            }
            found.count += 1;
            found.size += key_size(&key) as i64;
            in_snapshot += 1;
            let this = found.last.insert(key).key.clone();
            let Some((next, next_doc)) = walk.next()? else {
                return Ok(None);
            };
            let batch_full =
                found.count >= self.options.docs_per_batch || Instant::now() >= deadline;
            let full = batch_full || in_snapshot >= per_snapshot;
            if next.key == this {
                found.same += 1;
                if full && found.same >= most_same {
                    walk.seek(past(&this));
                    found.next = walk.next()?.map(|(key, _)| key);
                    return Ok(None);
                }
            } else if batch_full {
                found.next = Some(next);
                return Ok(None);
            } else if full {
                return Ok(Some(next.key));
            } else {
                found.same = 0;
            }
            at = Some((next, next_doc));
        }
        Ok(None)
    }

    /// Hash a batch's keys, from `from` to `high`, on one snapshot, whose
    /// timestamp comes back too. Of the keys that are the `last` one looked
    /// up, only `dbCheckMaxConsecutiveIdenticalIndexKeysPerSnapshot` are.
    fn hash_keys(
        &self,
        index: &CheckedIndex,
        throttle: &RefCell<Throttle>,
        from: &[u8],
        high: &[u8],
        last: Option<&IndexKeyRow>,
    ) -> Result<(Hashed, Timestamp), Stop> {
        let storage = self.storage();
        if !self.target.exists(storage)? {
            return Err(Stop::CollectionGone);
        }
        let most_same = self
            .run
            .server
            .number("dbCheckMaxConsecutiveIdenticalIndexKeysPerSnapshot", 1000);
        let round = self.run.round(self.runs, false, Mode::Is)?;
        let round = round.ok_or(Stop::Interrupted)?;
        let (hashed, read_at) = at_snapshot(storage, || {
            let hash = || -> Result<Hashed, Stop> {
                let mut walk = Walk::new(self, index, throttle, high, from, false);
                let mut md5 = Md5::new();
                let (mut count, mut bytes, mut same) = (0_i64, 0_i64, 0_i64);
                while let Some((key, _)) = walk.next()? {
                    md5.update(&key.key);
                    count += 1;
                    bytes += key.key.len() as i64;
                    if last.is_some_and(|l| l.key == key.key) {
                        same += 1;
                        if same >= most_same {
                            break;
                        }
                    }
                }
                Ok(Hashed {
                    md5: hex(md5),
                    count,
                    bytes,
                    same,
                })
            };
            Ok(hash())
        })?;
        drop(round);
        let hashed = hashed?;
        // A collection dropped under the read looks like one at its end.
        if !self.target.exists(storage)? {
            return Err(Stop::CollectionGone);
        }
        Ok((hashed, read_at))
    }

    /// The record of a key that its document, `raw`, does not give the
    /// index, or that has no document.
    fn log_extra_key(
        &self,
        index: &CheckedIndex,
        key: &IndexKeyRow,
        raw: Option<Vec<u8>>,
    ) -> Result<(), CommandError> {
        let ns = &self.target.ns;
        let name = &index.name;
        let shown = index.document(key);
        let rid = match &key.rid {
            RecordId::Long(n) => n.to_string(),
            RecordId::Bytes(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
        };
        let Some(raw) = raw else {
            return self.abandon(
                "error",
                "index",
                "found extra index key entry without corresponding document",
                format!(
                    "NoSuchKey: cannot find document from recordId {rid} from index {name} for \
                     ns {ns}"
                ),
                doc! {"keyString": shown, "recordId": rid, "indexSpec": index.spec.clone()},
            );
        };
        let record = crate::bsondoc::from_bytes(&raw).map_err(|e| error(1, e.to_string()))?;
        self.abandon(
            "error",
            "index",
            "found index key entry with corresponding document/keystring set that does not \
             contain the expected key string",
            format!(
                "NoSuchKey: found index key entry with corresponding document and key string set \
                 that does not contain expected keystring {} from index {name} for ns {ns}",
                crate::argtypes::render_stage_value(&Bson::Document(shown.clone()))
            ),
            doc! {
                "expectedKeyString": shown,
                "recordId": rid,
                "recordData": record,
                "indexSpec": index.spec.clone(),
            },
        )
    }
}

/// A key as a record's context has it, its fields unnamed. Only one can be
/// in a `Document`: a compound key's first.
fn unnamed(key: &IndexKeyRow) -> Document {
    doc! {"": key.values.first().cloned().unwrap_or(Bson::Null)}
}
