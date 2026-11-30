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
//! (`maxBatchTimeMillis`). All measured 2026-11-30.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bson::{doc, oid::ObjectId, spec::BinarySubtype, Binary, Bson, Document, Timestamp};
use md5::{Digest, Md5};

use crate::ops::{BuildOpGuard, OpRegistry, RunningOp};
use crate::params::ServerParams;
use crate::storage::{IndexFrom, RecordId, Storage};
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
}

#[derive(Default)]
struct RunsState {
    stopping: bool,
    next_id: u64,
    /// Each collection's run by number, the running one first, with what
    /// mongod reports of it.
    queue: VecDeque<(u64, Document)>,
    threads: Vec<JoinHandle<()>>,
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
        let mut state = lock(&self.state);
        loop {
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
        for thread in threads {
            if thread.join().is_err() {
                eprintln!("secantus: a dbCheck thread panicked");
            }
        }
    }

    /// Start `run` on a thread of its own.
    fn start(self: &Arc<Self>, run: Run) -> Result<(), CommandError> {
        let runs = self.clone();
        let mut state = lock(&self.state);
        if state.stopping {
            return Err(error(11600, "interrupted at shutdown"));
        }
        state.threads.retain(|t| !t.is_finished());
        let thread = std::thread::Builder::new()
            .name("dbCheck".to_string())
            .spawn(move || {
                if let Err(e) = run.go(&runs) {
                    run.failed(&e);
                }
            })
            .map_err(|e| error(1, format!("could not start the dbCheck thread: {e}")))?;
        state.threads.push(thread);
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
        let mut state = lock(&self.state);
        loop {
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
                    write_healthlog(
                        storage.as_ref(),
                        doc! {
                            "_id": ObjectId::new(),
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
    let (op, listed) = registry.begin_db_check(Box::new(move || {
        if let Some(runs) = waker.upgrade() {
            runs.wake();
        }
    }));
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

    fn go(&self, runs: &DbCheckRuns) -> Result<(), CommandError> {
        let storage = self.storage.as_ref();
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
                healthlog(storage, "dbCheckStart", Some((target, options)))?;
                append(storage, "admin.$cmd", marker("start"))?;
                let extra_keys = options.param("validateMode") == EXTRA_KEYS;
                let checked = if extra_keys {
                    checker.extra_index_keys()
                } else {
                    checker.documents()
                };
                // The check ends with its stop records however it went.
                let checked = checked.or_else(|e| {
                    self.failed(&e);
                    Ok::<_, CommandError>(true)
                });
                if !checked? {
                    if runs.stopping() {
                        return Ok(());
                    }
                    // A killed run writes no stop entry to the oplog.
                    if extra_keys {
                        checker.killed("cluster", "dbCheck failed with an uncaught exception")?;
                    } else {
                        checker.killed("collection", UNEXPECTED)?;
                    }
                    return healthlog(storage, "dbCheckStop", Some((target, options)));
                }
                append(storage, "admin.$cmd", marker("stop"))?;
                healthlog(storage, "dbCheckStop", Some((target, options)))
            }
            Work::Database(targets) => {
                let options = Options::whole_database();
                let marker = |kind: &str| doc! {"dbCheck": "admin.$cmd", "type": kind};
                healthlog(storage, "dbCheckStart", None)?;
                append(storage, "admin.$cmd", marker("start"))?;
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
                    append(storage, "admin.$cmd", marker("stop"))?;
                }
                healthlog(storage, "dbCheckStop", None)
            }
        }
    }

    /// A run that could not finish says so in the health log, and on
    /// stderr when even that cannot be written.
    fn failed(&self, e: &CommandError) {
        let mut record = doc! {"_id": ObjectId::new()};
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
        if let Err(log) = write_healthlog(self.storage.as_ref(), record) {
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
    ) -> Result<(), CommandError> {
        let mut data = doc! {"success": false, "error": err, "context": {}};
        if let Some(params) = &self.options.params {
            data.insert("dbCheckParameters", params.clone());
        }
        write_healthlog(
            self.storage(),
            doc! {
                "_id": ObjectId::new(),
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
        self.abandon("error", scope, msg, err)
    }

    /// [`Self::abandon`] a collection that was dropped.
    fn gone(&self, msg: &str) -> Result<(), CommandError> {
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
        )
    }

    /// Write a batch's oplog entry; every
    /// `dbCheckHealthLogEveryNBatches`th of a collection's is recorded in
    /// the health log too.
    fn log_batch(&self, number: i64, batch: Logged<'_>) -> Result<(), CommandError> {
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
        let ts = append(self.storage(), ns, entry)?;
        if !record {
            return Ok(());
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
        write_healthlog(
            self.storage(),
            doc! {
                "_id": ObjectId::new(),
                "namespace": ns.clone(),
                "collectionUUID": self.target.uuid(),
                "timestamp": bson::DateTime::now(),
                "severity": "info",
                "msg": "dbCheck batch consistent",
                "scope": "cluster",
                "operation": "dbCheckBatch",
                "data": data,
            },
        )
    }

    /// Check the collection's documents; `false` when the server is
    /// stopping or the run was killed.
    fn documents(&self) -> Result<bool, CommandError> {
        if self.run.interrupted(self.runs) {
            return Ok(false);
        }
        let storage = self.storage();
        let Target { db, coll, .. } = self.target;
        let gone = || self.gone("abandoning dbCheck batch because collection no longer exists");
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
        let source = if coll == "system.views" || collation.is_some() {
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
            let read = at_snapshot(storage, || {
                self.read_batch(&scan, at.clone(), &mut throttle)
            });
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
            self.log_batch(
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
                    _ if first.is_empty() => IndexFrom::Edge,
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
    storage: &dyn Storage,
    operation: &str,
    collection: Option<(&Target, &Options)>,
) -> Result<(), CommandError> {
    let mut record = doc! {"_id": ObjectId::new()};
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
    write_healthlog(storage, record)
}

fn write_healthlog(storage: &dyn crate::Storage, record: Document) -> Result<(), CommandError> {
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

/// One index field: its path, direction, and whether it is hashed.
struct KeyField {
    path: String,
    descending: bool,
    hashed: bool,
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

/// One key of an index: its KeyString, the key mongod reports, and how many
/// bytes its RecordId adds to it.
struct IndexKey {
    bytes: Vec<u8>,
    key: Document,
    rid: RecordId,
}

impl Checker<'_> {
    /// `validateMode: "extraIndexKeysCheck"` (RM-416): the named index's
    /// keys in index order, from `start` to `end` (the first field's MinKey
    /// to its MaxKey), in batches of at least `maxDocsPerBatch` keys that
    /// end only where the key changes, each an oplog `batch` entry carrying
    /// the MD5 of its keys' KeyString bytes. The keys are all read on one
    /// snapshot. `false` when the server is stopping or the run was killed.
    fn extra_index_keys(&self) -> Result<bool, CommandError> {
        let storage = self.storage();
        let Target { db, coll, ns, .. } = self.target;
        let uuid = self.target.uuid_text();
        let index_name = self.options.param("secondaryIndex");
        let gone = || {
            self.gone(
                "abandoning dbCheck extra index keys check because collection no longer exists",
            )
        };
        if !self.target.exists(storage)? {
            gone()?;
            return Ok(true);
        }
        let specs = storage.list_indexes(db, coll).map_err(command_error)?;
        let Some(spec) = specs.iter().find(|s| s.get_str("name") == Ok(index_name)) else {
            self.abandon(
                "warning",
                "cluster",
                "abandoning dbCheck extra index keys check because index no longer exists",
                format!(
                    "IndexNotFound: cannot find index {index_name} for ns {ns} and uuid {uuid}"
                ),
            )?;
            return Ok(true);
        };
        let mut fields = Vec::new();
        for (path, v) in spec.get_document("key").ok().into_iter().flatten() {
            let (descending, hashed) = match v {
                Bson::String(s) if s == "hashed" => (false, true),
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
                             {index_name} for ns {ns} and uuid {uuid}"
                        ),
                    )?;
                    return Ok(true);
                }
                Bson::Double(n) => (*n < 0.0, false),
                Bson::Decimal128(n) => (n.to_string().starts_with('-'), false),
                other => (crate::util::as_i64(other).is_some_and(|n| n < 0), false),
            };
            fields.push(KeyField {
                path: path.clone(),
                descending,
                hashed,
            });
        }
        let first = fields.first().map_or("_id", |f| f.path.as_str());
        // A bound's values are the index's fields', whatever it calls them.
        let renamed = |given: &Option<Document>, default: Bson| match given {
            Some(d) => d
                .iter()
                .enumerate()
                .map(|(i, (k, v))| {
                    let name = fields.get(i).map_or(k, |f| &f.path);
                    (name.clone(), v.clone())
                })
                .collect::<Document>(),
            None => doc! {first: default},
        };
        let start_doc = renamed(&self.options.start, Bson::MinKey);
        let end_doc = renamed(&self.options.end, Bson::MaxKey);
        if start_doc.is_empty() || end_doc.is_empty() {
            self.abandon(
                "error",
                "index",
                "abandoning dbCheck extra index keys check because of error with batching",
                "NoSuchKey: could not create batch bounds because of error while batching".into(),
            )?;
            return Ok(true);
        }
        let collation = spec
            .get_document("collation")
            .ok()
            .and_then(secantus_core::collation::parse);
        let bound = |d: &Document| {
            let vals: Vec<(&Bson, bool)> = d
                .values()
                .zip(fields.iter())
                .map(|(v, f)| (v, f.descending))
                .collect();
            let mut b = key_bytes(&vals, collation.as_ref())?;
            b.pop(); // the bound is a prefix: no kEnd
            Ok::<_, CommandError>(b)
        };
        let (lo, hi) = (bound(&start_doc)?, bound(&end_doc)?);

        let (mut keys, read_at) = at_snapshot(storage, || {
            self.index_keys(spec, &fields, collation.as_ref())
        })?;
        keys.sort_by(|a, b| (&a.bytes, &a.rid).cmp(&(&b.bytes, &b.rid)));
        keys.retain(|k| k.bytes >= lo && (k.bytes <= hi || k.bytes.starts_with(&hi)));

        let mut shown_spec = spec.clone();
        for field in crate::admin::INDEX_CATALOG_ONLY {
            shown_spec.remove(field);
        }
        let per_batch = self.options.docs_per_batch as usize;
        let (mut at, mut checked, mut size) = (0_usize, 0_i64, 0_i64);
        let mut batch_start = start_doc;
        for number in 1.. {
            if self.run.interrupted(self.runs) {
                return Ok(false);
            }
            if !self.target.exists(storage)? {
                gone()?;
                return Ok(true);
            }
            let begin = at;
            while at < keys.len() {
                at += 1;
                if at - begin >= per_batch
                    && (at >= keys.len() || keys[at].bytes != keys[at - 1].bytes)
                {
                    break;
                }
            }
            let batch = &keys[begin..at];
            let reached_end = at >= keys.len();
            let last = batch.last().map(|k| k.key.clone()).unwrap_or_default();
            let mut md5 = Md5::new();
            for k in batch {
                md5.update(&k.bytes);
            }
            let same = batch.last().map_or(0, |last| {
                batch
                    .iter()
                    .rev()
                    .take_while(|k| k.bytes == last.bytes)
                    .count()
            });
            let bytes: i64 = batch.iter().map(|k| k.bytes.len() as i64).sum();
            self.log_batch(
                number,
                Logged {
                    md5: &hex(md5),
                    start: batch_start,
                    end: if reached_end {
                        end_doc.clone()
                    } else {
                        last.clone()
                    },
                    count: batch.len() as i64,
                    bytes,
                    read_at,
                    keys: Some((last, shown_spec.clone(), same as i64)),
                },
            )?;
            checked += batch.len() as i64;
            // `maxSize` counts each key with its RecordId; the health
            // log's `bytes` does not.
            size += batch
                .iter()
                .map(|k| k.bytes.len() as i64 + record_id_size(&k.rid))
                .sum::<i64>();
            if reached_end || checked >= self.options.max_count || size >= self.options.max_size {
                break;
            }
            batch_start = keys[at].key.clone();
        }
        Ok(true)
    }

    /// Every key the collection's documents give the index.
    fn index_keys(
        &self,
        spec: &Document,
        fields: &[KeyField],
        collation: Option<&secantus_core::collation::Collation>,
    ) -> Result<Vec<IndexKey>, CommandError> {
        let sparse = secantus_core::index_keys::spec_flag(spec, "sparse");
        let partial = spec.get_document("partialFilterExpression").ok();
        let mut keys = Vec::new();
        let mut after = None;
        loop {
            if self.run.interrupted(self.runs) {
                return Ok(keys);
            }
            let rows = self
                .storage()
                .records_after(
                    &self.target.db,
                    &self.target.coll,
                    after.take(),
                    CHUNK,
                    false,
                )
                .map_err(command_error)?
                .ok_or_else(|| error(1, "this storage backend cannot be read in batches"))?;
            let Some((last, _)) = rows.last() else {
                return Ok(keys);
            };
            after = Some(last.clone());
            for (rid, raw) in rows {
                let d = crate::bsondoc::from_bytes(&raw).map_err(|e| error(1, e.to_string()))?;
                let mut of_doc = Vec::new();
                doc_keys(&d, fields, sparse, partial, collation, &mut of_doc)?;
                keys.extend(of_doc.into_iter().map(|(bytes, key)| IndexKey {
                    bytes,
                    key,
                    rid: rid.clone(),
                }));
            }
        }
    }
}

/// The keys one document gives the index, each once, as KeyString bytes and
/// as the key document mongod reports (`lastKeyChecked`).
fn doc_keys(
    d: &Document,
    fields: &[KeyField],
    sparse: bool,
    partial: Option<&Document>,
    collation: Option<&secantus_core::collation::Collation>,
    out: &mut Vec<(Vec<u8>, Document)>,
) -> Result<(), CommandError> {
    if let Some(filter) = partial {
        let hit = secantus_core::query::matches(d, filter, &secantus_core::vars::Vars::new(), None)
            .map_err(|_| {
                error(
                    1,
                    "dbCheck could not evaluate the index's partialFilterExpression",
                )
            })?;
        if !hit {
            return Ok(());
        }
    }
    if sparse
        && fields
            .iter()
            .all(|f| secantus_core::get_path_values(d, &f.path).0.is_empty())
    {
        return Ok(());
    }
    // Each field's values; a multikey document gives their product.
    let per_field: Vec<Vec<Bson>> = fields
        .iter()
        .map(|f| {
            let keys = secantus_core::index_keys::field_keys(d, &f.path, sparse).mongod;
            if f.hashed {
                let v = keys.into_iter().next().unwrap_or(Bson::Null);
                vec![Bson::Int64(secantus_core::hashed::hash64(&v, false))]
            } else {
                keys
            }
        })
        .collect();
    let mut combos: Vec<Vec<&Bson>> = vec![Vec::new()];
    for vals in &per_field {
        let mut next = Vec::with_capacity(combos.len() * vals.len());
        for c in &combos {
            for v in vals {
                let mut c = c.clone();
                c.push(v);
                next.push(c);
            }
        }
        combos = next;
    }
    let mut seen: Vec<Vec<u8>> = Vec::new();
    for combo in combos {
        let vals: Vec<(&Bson, bool)> = combo
            .iter()
            .zip(fields)
            .map(|(v, f)| (*v, f.descending))
            .collect();
        let bytes = key_bytes(&vals, collation)?;
        if seen.contains(&bytes) {
            continue;
        }
        seen.push(bytes.clone());
        let mut key = Document::new();
        for (v, f) in combo.iter().zip(fields) {
            key.insert(f.path.clone(), shown(v, collation));
        }
        out.push((bytes, key));
    }
    Ok(())
}
