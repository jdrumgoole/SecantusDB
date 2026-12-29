//! The registry of running operations: what `currentOp` and `$currentOp`
//! list and what `killOp` acts on (RM-216).
//!
//! Every command `dispatch` runs is registered for its duration under an
//! `opid`, mongod's 32-bit operation id. `killOp` marks one killed; the
//! waits that check it (a tailable `getMore`'s await) end it with mongod's
//! 11601 "operation was interrupted". The running operation is also kept in
//! a thread-local, so code with no `CommandContext` -- the `$currentOp`
//! stage, the await loop -- can reach the registry and its own flag.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use bson::{doc, Bson, Document};

use crate::admission::AdmissionContext;
use crate::lock_manager::{LockManager, OperationLockStats, Owner};

/// An id as mongod's `appendNumber` writes it: an int32 while it fits.
/// An operation's `opid` and `connectionId` are int32 on mongod 8.2.11
/// (measured 2026-12-20, `currentOp` and `$currentOp`); they were int64
/// here.
fn number(n: i64) -> Bson {
    i32::try_from(n).map_or(Bson::Int64(n), Bson::Int32)
}

/// The time as a row's `currentOpTime` has it, to the millisecond:
/// `2026-11-30T22:10:39.499+00:00`.
fn current_op_time() -> String {
    op_time(bson::DateTime::now().timestamp_millis())
}

/// The time `now` (milliseconds since the epoch) as a `currentOp` row
/// prints its dates: `2026-11-30T22:10:39.499+00:00`.
pub(crate) fn op_time(now: i64) -> String {
    let whole = bson::DateTime::from_millis(now - now.rem_euclid(1000));
    let text = whole.try_to_rfc3339_string().unwrap_or_default();
    let seconds = text.trim_end_matches('Z');
    format!("{seconds}.{:03}+00:00", now.rem_euclid(1000))
}

/// One running operation.
pub struct RunningOp {
    pub opid: i64,
    pub connection_id: i64,
    /// The client's address, `host:port`.
    pub client: Option<String>,
    pub client_metadata: Option<Document>,
    /// What `currentOp` lists the operation as: the command's own listing,
    /// or, while a `bulkWrite` runs one of its ops, that op's
    /// ([`list_current_as`]).
    listing: Mutex<Listing>,
    /// Set by `killOp`; installed with `deadline` while the operation runs,
    /// so every scan's deadline poll sees it.
    killed: Arc<AtomicBool>,
    /// Killed because its session's transaction outlived
    /// `transactionLifetimeLimitSeconds`, which it answers with a code of
    /// its own.
    expired: AtomicBool,
    /// The session the operation runs on, if any: its `lsid` id and the
    /// user who owns it (`uid`), which the kill-session commands match
    /// (RM-313).
    session: Option<(Vec<u8>, Vec<u8>)>,
    /// The users its client had authenticated, as `(db, user)`: its row's
    /// `effectiveUsers`, and whom `$currentOp` lists it for.
    users: Vec<(String, String)>,
    /// An index build's own operation (mongod's
    /// `IndexBuildsCoordinatorMongod-N`): its `desc`, and what `killOp`
    /// does to it -- asks the build to abort (RM-187).
    build: Option<BuildOp>,
    /// A `dbCheck` run's own operation (RM-688).
    check: Option<CheckOp>,
    /// The command's ingress and execution admissions, which its row
    /// reports as `queues` (RM-355).
    admission: Option<Admissions>,
    /// The database the command runs on, which its plan is made in.
    db: String,
    /// The locks its statements take, which its row reports.
    locker: Mutex<OpLocks>,
    /// The interrupt checks of the thread running it, which its row
    /// reports as `numInterruptChecks` (RM-216).
    checks: Option<Arc<AtomicI64>>,
    /// The yields of the thread running it, which its row's `numYields`
    /// lists as they happen.
    yields: Option<Arc<AtomicI64>>,
    /// The write conflicts it has met, which its row lists once there are
    /// any.
    conflicts: Option<Arc<AtomicI64>>,
    /// The cursor its `getMore` reads, as it was when the `getMore` took it
    /// ([`note_cursor`]).
    cursor: Mutex<Option<crate::cursors::CursorSnapshot>>,
}

/// What a command's row reports of its locks: the lock manager its
/// statements take them in, their latest owners there, and the locks and
/// flow control tickets taken so far (mongod's `lockStats`).
#[derive(Default)]
struct OpLocks {
    manager: Option<Arc<LockManager>>,
    owners: Vec<Owner>,
    taken: OperationLockStats,
}

/// The owners an operation's row keeps: a statement's owner holds its
/// locks only while it runs, so only the latest few can hold any.
const KEPT_OWNERS: usize = 4;

/// An operation's admission contexts: ingress's, then execution's.
type Admissions = (
    Arc<crate::admission::AdmissionContext>,
    Arc<crate::admission::AdmissionContext>,
);

/// How `currentOp` lists an operation: mongod's `op` (`command`, `query`,
/// `getmore`, `insert`, `update`, `remove` or `bulkWrite`), its namespace,
/// its command and when it started.
#[derive(Clone)]
pub struct Listing {
    pub op: &'static str,
    pub ns: String,
    pub command: Document,
    pub started: Instant,
}

impl Listing {
    /// The cursor a `getMore` reads.
    fn cursor_id(&self) -> Option<i64> {
        (self.op == "getmore")
            .then(|| self.command.get("getMore").and_then(crate::util::as_i64))
            .flatten()
    }
}

/// What an index build's operation adds to a running operation.
struct BuildOp {
    desc: String,
    uuid: [u8; 16],
    on_kill: Box<dyn Fn() + Send + Sync>,
}

/// What a `dbCheck` run's operation adds to a running operation.
struct CheckOp {
    state: Mutex<CheckState>,
    /// The interrupt checks it has made.
    interrupt_checks: AtomicI64,
    /// The lock manager its locks are in, and whose they are there.
    locker: Option<(Arc<LockManager>, Owner)>,
    /// Its execution admissions; none is through ingress.
    execution: Arc<AdmissionContext>,
    /// Wakes the run, so that it sees it was killed.
    on_kill: Box<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct CheckState {
    /// Whether its turn has come: until then mongod's row has no clock.
    started: bool,
    /// The documents checked, of how many.
    progress: Option<(i64, i64)>,
    /// The throttle's MB/s, over its last second and on average.
    throughput: Option<(f32, f32)>,
    /// Whether it waits, for its turn or the throttle.
    waiting: bool,
    /// The locks and flow control tickets it has taken.
    taken: OperationLockStats,
}

impl RunningOp {
    /// Whether mongod counts the operation active: a `dbCheck` run is not
    /// while it waits for its turn or the throttle, when only
    /// `idleConnections` (`currentOp`'s `$all`) lists it.
    /// Whether the operation's client and `caller` are co-authorized, as
    /// mongod's `AuthorizationSession::isCoauthorizedWith` has it: both
    /// have authenticated no one, or they share a user. What `$currentOp`
    /// without `allUsers` and `currentOp` with `$ownOps` list.
    pub fn coauthorized_with(&self, caller: &[(String, String)]) -> bool {
        coauthorized(&self.users, caller)
    }

    pub fn active(&self) -> bool {
        self.check_state().is_none_or(|state| !state.waiting)
    }

    /// A `dbCheck` run starts or ends a wait.
    pub fn check_waiting(&self, waiting: bool) {
        if let Some(mut state) = self.check_state() {
            state.waiting = waiting;
        }
    }

    /// A `dbCheck` run, on its own thread, made interrupt checks.
    pub fn check_counted(&self) {
        if let Some(check) = &self.check {
            let checks = secantus_core::deadline::interrupt_checks();
            check.interrupt_checks.store(checks, Ordering::Relaxed);
        }
    }

    /// A `dbCheck` run, on its own thread, took locks.
    pub fn check_locked(&self) {
        self.check_counted();
        if let Some(mut state) = self.check_state() {
            state.taken = crate::lock_manager::operation_lock_stats();
        }
    }

    /// The lock manager a `dbCheck` run's locks are in, and their owner.
    pub fn check_locker(&self) -> Option<(&Arc<LockManager>, Owner)> {
        let (locks, owner) = self.check.as_ref()?.locker.as_ref()?;
        Some((locks, *owner))
    }

    /// What a `dbCheck` run's execution tickets are counted in.
    pub fn check_admission(&self) -> Option<Arc<AdmissionContext>> {
        Some(self.check.as_ref()?.execution.clone())
    }

    /// The operation's kill flag, for a wait to watch.
    pub fn kill_flag(&self) -> Arc<AtomicBool> {
        self.killed.clone()
    }

    fn check_state(&self) -> Option<MutexGuard<'_, CheckState>> {
        let check = self.check.as_ref()?;
        Some(check.state.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// List a `dbCheck` run as checking `ns` with `command`. Its clock
    /// starts at its first collection.
    pub fn check_collection(&self, ns: &str, command: Document) {
        let Some(mut state) = self.check_state() else {
            return;
        };
        let mut listing = self.listing_lock();
        listing.ns = ns.to_string();
        listing.command = command;
        if !state.started {
            state.started = true;
            listing.started = Instant::now();
        }
        state.progress = None;
    }

    pub fn check_progress(&self, done: i64, total: i64) {
        if let Some(mut state) = self.check_state() {
            state.progress = Some((done, total));
        }
    }

    pub fn check_throughput(&self, last_second: f32, average: f32) {
        if let Some(mut state) = self.check_state() {
            state.throughput = Some((last_second, average));
        }
    }

    /// A `dbCheck` run's row, in mongod 8.2.11's field order.
    fn describe_check(&self, host: &str, check: &CheckOp, state: &CheckState) -> Document {
        let Listing {
            op,
            ns,
            command,
            started,
        } = self.listing();
        let mut out = doc! {
            "type": "op",
            "host": host,
            "desc": "dbCheck",
            "active": !state.waiting,
            "currentOpTime": current_op_time(),
            "isFromUserConnection": false,
            "opid": number(self.opid),
        };
        if self.killed() {
            out.insert("killPending", true);
        }
        if state.started {
            let elapsed = started.elapsed();
            out.insert("secs_running", Bson::Int64(elapsed.as_secs() as i64));
            out.insert("microsecs_running", Bson::Int64(elapsed.as_micros() as i64));
        }
        out.insert("op", op);
        out.insert("ns", ns.clone());
        out.insert("redacted", false);
        out.insert("command", command);
        if let Some((done, total)) = state.progress {
            // mongod gives its progress meter's name twice.
            let percent = done.saturating_mul(100) / total.max(1);
            out.insert(
                "msg",
                format!(
                    "Scanning namespace {ns} Scanning namespace {ns}: {done}/{total} {percent}%"
                ),
            );
            out.insert("progress", doc! {"done": done, "total": total});
        }
        // It reads each batch on one snapshot, so it never yields.
        out.insert("numYields", 0_i32);
        if let Some((last, average)) = state.throughput {
            out.insert("dataThroughputLastSecond", f64::from(last));
            out.insert("dataThroughputAverage", f64::from(average));
        }
        if let Some(delinquency) = crate::admission::line_delinquency(&check.execution) {
            out.insert("delinquencyInfo", delinquency);
        }
        out.insert(
            "numInterruptChecks",
            check.interrupt_checks.load(Ordering::Relaxed),
        );
        let (queues, current) =
            crate::admission::current_op_queues(&AdmissionContext::default(), &check.execution);
        out.insert("queues", queues);
        out.insert("currentQueue", current);
        let (held, pending) = match &check.locker {
            Some((locks, owner)) => locks.held_by(*owner),
            None => Default::default(),
        };
        out.insert("locks", held);
        out.insert("waitingForLock", pending.is_some());
        out.insert("lockStats", state.taken.locks(pending));
        // A lone member never lags, so a ticket is never waited for.
        out.insert("waitingForFlowControl", false);
        let mut flow_control = Document::new();
        if state.taken.flow_control() > 0 {
            flow_control.insert("acquireCount", state.taken.flow_control());
        }
        out.insert("flowControlStats", flow_control);
        out
    }

    /// Kill the operation because the transaction it runs in expired. One
    /// killed already keeps its reason, as mongod's `markKilled` does.
    pub fn kill_expired(&self) {
        if !self.killed() {
            self.expired.store(true, Ordering::Release);
            self.killed.store(true, Ordering::Release);
        }
    }

    /// Whether `killOp` has been sent for this operation.
    pub fn killed(&self) -> bool {
        self.killed.load(Ordering::Acquire)
    }

    /// How `currentOp` lists the operation now.
    pub fn listing(&self) -> Listing {
        self.listing_lock().clone()
    }

    fn listing_lock(&self) -> MutexGuard<'_, Listing> {
        self.listing.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The cursor a `getMore` reads.
    pub fn cursor_id(&self) -> Option<i64> {
        self.listing_lock().cursor_id()
    }

    /// The operation as `currentOp` lists it, in mongod 8.2.11's field
    /// order. Its plan is made in `storage`, a `getMore`'s for the command
    /// that opened its cursor.
    pub fn describe(&self, host: &str, storage: Option<&dyn crate::storage::Storage>) -> Document {
        if let (Some(check), Some(state)) = (&self.check, self.check_state()) {
            return self.describe_check(host, check, &state);
        }
        let listing = self.listing();
        let cursor_id = listing.cursor_id();
        let Listing {
            op,
            ns,
            command,
            started,
        } = listing;
        let elapsed = started.elapsed();
        if let Some(build) = &self.build {
            // An index build runs on a thread of its own, from no client
            // (mongod 8.2.11's row for it).
            let mut out = doc! {
                "type": "op",
                "host": host,
                "desc": build.desc.clone(),
                "active": true,
                "isFromUserConnection": false,
                "opid": number(self.opid),
                "secs_running": Bson::Int64(elapsed.as_secs() as i64),
                "microsecs_running": Bson::Int64(elapsed.as_micros() as i64),
                "op": op,
                "ns": ns,
                "redacted": false,
                "command": command,
            };
            if self.killed() {
                out.insert("killPending", true);
            }
            return out;
        }
        let mut out = doc! {
            "type": "op",
            "host": host,
            "desc": format!("conn{}", self.connection_id),
            "connectionId": number(self.connection_id),
        };
        if let Some(client) = &self.client {
            out.insert("client", client.clone());
        }
        if let Some(meta) = &self.client_metadata {
            if let Some(name) = meta
                .get_document("application")
                .ok()
                .and_then(|a| a.get_str("name").ok())
            {
                out.insert("appName", name.to_string());
            }
            out.insert("clientMetadata", meta.clone());
        }
        out.insert("active", true);
        out.insert("currentOpTime", current_op_time());
        if !self.users.is_empty() {
            let users: Vec<Bson> = self
                .users
                .iter()
                .map(|(db, user)| Bson::Document(doc! { "user": user.clone(), "db": db.clone() }))
                .collect();
            out.insert("effectiveUsers", users);
        }
        out.insert("isFromUserConnection", true);
        out.insert("threaded", true);
        out.insert("opid", number(self.opid));
        if let Some(lsid) = self
            .session
            .as_ref()
            .map(|(id, uid)| lsid_document(id, uid))
        {
            out.insert("lsid", lsid);
        }
        out.insert("secs_running", Bson::Int64(elapsed.as_secs() as i64));
        out.insert("microsecs_running", Bson::Int64(elapsed.as_micros() as i64));
        out.insert("op", op);
        out.insert("ns", ns.clone());
        out.insert("redacted", false);
        // A `getMore` runs its cursor's plan, made for the command that
        // opened it.
        let pinned = self
            .cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|snap| Some(snap.cursor_id) == cursor_id);
        let origin = pinned.as_ref().and_then(|snap| snap.listing.origin.clone());
        let planned = origin.as_ref().unwrap_or(&command);
        // An `update` or `delete` statement's row names the plan of its
        // query and nothing else of it: no engine, no shape hash, no
        // interrupt checks (measured 8.2.11, 2026-12-28, RM-216).
        let statement = statement_plan_request(op, &ns, &command);
        let plan = match (storage, &statement) {
            (Some(storage), Some(find)) => crate::explain::summary::PlanInfo {
                summary: crate::explain::summary::plan_info_unhashed(storage, &self.db, find)
                    .summary,
                ..Default::default()
            },
            (Some(storage), None) => {
                crate::explain::summary::plan_info_unhashed(storage, &self.db, planned)
            }
            (None, _) => Default::default(),
        };
        out.insert("command", command.clone());
        if let Some(framework) = plan.framework {
            out.insert("queryFramework", framework);
        } else if command.keys().next().map(String::as_str) == Some("currentOp") {
            // mongod runs `currentOp` as an aggregation of `$currentOp`,
            // which its own row shows (measured 8.2.11, 2026-12-20).
            out.insert("queryFramework", "classic");
        }
        if let Some(summary) = plan.summary {
            out.insert("planSummary", summary);
        }
        // A running `getMore` lists its cursor after the plan: the cursor's
        // dates, counts and the command that opened it, then the operation
        // using it (measured 8.2.11, 2026-12-13). It is the cursor as the
        // `getMore` took it, so it stays whole once the last batch has closed
        // the cursor, and a `getMore` that has taken none yet lists none: of
        // 12,338 rows of mongod's, none had a part of it (2026-12-29).
        if let Some(snap) = &pinned {
            let mut block = cursor_block(snap);
            block.insert("operationUsingCursorId", Bson::Int64(self.opid));
            out.insert("cursor", block);
        }
        let conflicts = self
            .conflicts
            .as_ref()
            .map_or(0, |c| c.load(Ordering::Relaxed));
        if conflicts > 0 {
            out.insert("writeConflicts", crate::opdebug::append_number(conflicts));
        }
        // The yields it has made so far; a thread with none counted lists
        // none made.
        let yields = self
            .yields
            .as_ref()
            .map_or(0, |y| y.load(Ordering::Relaxed));
        out.insert("numYields", yields as i32);
        // The execution tickets it held past their pool's delinquency
        // interval, listed once it has held one (`CurOp::reportState`).
        if let Some(delinquency) = self
            .admission
            .as_ref()
            .and_then(|(_, execution)| crate::admission::line_delinquency(execution))
        {
            out.insert("delinquencyInfo", delinquency);
        }
        if let Some(checks) = self.checks.as_ref().filter(|_| statement.is_none()) {
            out.insert("numInterruptChecks", checks.load(Ordering::Relaxed));
        }
        if let Some((ingress, execution)) = &self.admission {
            let (queues, current) = crate::admission::current_op_queues(ingress, execution);
            out.insert("queues", queues);
            out.insert("currentQueue", current);
        }
        // mongod 8.2.11 lists it after the queues (measured 2026-12-09).
        // (a `getMore`'s row has none: measured 2026-12-13)
        if cursor_id.is_none() && statement.is_none() {
            if let Some(hash) = crate::query_shape::hash(&self.db, planned) {
                out.insert("queryShapeHash", hash);
            }
        }
        let (held, pending, taken) = self.locks_now();
        out.insert("locks", held);
        out.insert("waitingForLock", pending.is_some());
        out.insert("lockStats", taken.locks(pending));
        // A lone member never lags, so a ticket is never waited for.
        out.insert("waitingForFlowControl", false);
        let mut flow_control = Document::new();
        if taken.flow_control() > 0 {
            flow_control.insert("acquireCount", taken.flow_control());
        }
        out.insert("flowControlStats", flow_control);
        if self.killed() {
            out.insert("killPending", true);
        }
        out
    }

    fn op_locks(&self) -> MutexGuard<'_, OpLocks> {
        self.locker.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The locks the operation's statements hold or wait for now, the one
    /// waited for, and what it has taken so far.
    fn locks_now(
        &self,
    ) -> (
        Document,
        Option<(&'static str, crate::lock_manager::Mode)>,
        OperationLockStats,
    ) {
        let (manager, owners, taken) = {
            let locks = self.op_locks();
            (
                locks.manager.clone(),
                locks.owners.clone(),
                locks.taken.clone(),
            )
        };
        let mut held = Document::new();
        let mut pending = None;
        if let Some(manager) = manager {
            // The latest owner first: it is the statement running now.
            for owner in owners.iter().rev() {
                let (locks, waiting) = manager.held_by(*owner);
                if !locks.is_empty() || waiting.is_some() {
                    held = locks;
                    pending = waiting;
                    break;
                }
            }
        }
        (held, pending, taken)
    }
}

/// The server's running operations.
pub struct OpRegistry {
    next_opid: AtomicI64,
    ops: Mutex<BTreeMap<i64, Arc<RunningOp>>>,
    /// Every open client connection, by its id, with the state its row
    /// reads while it runs nothing: where it connected from and what its
    /// driver said of itself.
    connections: Mutex<BTreeMap<i64, Arc<Mutex<crate::auth::ConnectionAuth>>>>,
}

/// Lists a connection for as long as it is open.
#[must_use = "the connection is no longer listed when this guard drops"]
pub struct OpenConnection {
    registry: Arc<OpRegistry>,
    connection_id: i64,
}

impl Drop for OpenConnection {
    fn drop(&mut self) {
        self.registry
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.connection_id);
    }
}

impl Default for OpRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl OpRegistry {
    pub fn new() -> Self {
        OpRegistry {
            next_opid: AtomicI64::new(1),
            ops: Mutex::new(BTreeMap::new()),
            connections: Mutex::new(BTreeMap::new()),
        }
    }

    /// A client connected: `$currentOp`'s `idleConnections` lists it
    /// between its commands, until the guard drops.
    pub fn connection_opened(
        self: &Arc<Self>,
        connection_id: i64,
        auth: Arc<Mutex<crate::auth::ConnectionAuth>>,
    ) -> OpenConnection {
        self.connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(connection_id, auth);
        OpenConnection {
            registry: self.clone(),
            connection_id,
        }
    }

    /// The row of each open connection that runs none of `running`, in
    /// mongod 8.2.11's field order (measured 2026-12-20): what an
    /// operation's row begins with, `active: false`, and nothing of an
    /// operation. No `effectiveUsers`, whoever is logged in on it.
    pub(crate) fn idle_connection_rows(
        &self,
        host: &str,
        running: &[Arc<RunningOp>],
    ) -> Vec<Document> {
        let open: Vec<(i64, Arc<Mutex<crate::auth::ConnectionAuth>>)> = self
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(id, auth)| (*id, auth.clone()))
            .collect();
        open.into_iter()
            .filter(|(id, _)| !running.iter().any(|op| op.connection_id == *id))
            .map(|(id, auth)| {
                let (client, metadata) = {
                    let auth = auth.lock().unwrap_or_else(|e| e.into_inner());
                    (auth.peer_address.clone(), auth.client_metadata.clone())
                };
                let mut out = doc! {
                    "type": "op",
                    "host": host,
                    "desc": format!("conn{id}"),
                    "connectionId": number(id),
                };
                if let Some(client) = client {
                    out.insert("client", client);
                }
                if let Some(meta) = metadata {
                    if let Some(name) = meta
                        .get_document("application")
                        .ok()
                        .and_then(|a| a.get_str("name").ok())
                    {
                        out.insert("appName", name.to_string());
                    }
                    out.insert("clientMetadata", meta);
                }
                out.insert("active", false);
                out.insert("currentOpTime", current_op_time());
                out.insert("isFromUserConnection", true);
                out.insert("threaded", true);
                out
            })
            .collect()
    }

    /// Every running operation, by opid.
    pub fn snapshot(&self) -> Vec<Arc<RunningOp>> {
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Mark the operation `opid` killed. `false` when none is running.
    pub fn kill(&self, opid: i64) -> bool {
        // `on_kill` takes locks of its own: the registry's is let go first.
        let op = self
            .ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&opid)
            .cloned();
        match op {
            Some(op) => {
                op.killed.store(true, Ordering::Release);
                if let Some(build) = &op.build {
                    (build.on_kill)();
                }
                if let Some(check) = &op.check {
                    (check.on_kill)();
                }
                true
            }
            None => false,
        }
    }

    /// Mark every operation running on a session `picks(lsid, uid)`
    /// chooses killed: `killSessions`, `killAllSessions` and
    /// `killAllSessionsByPattern` interrupt the operations of the sessions
    /// they kill, as mongod 8.2.11 does (RM-313). An operation outside any
    /// session is left alone (measured: `killAllSessions: []` does not
    /// interrupt an update sent with no `lsid`).
    pub fn kill_sessions(&self, picks: impl Fn(&[u8], &[u8]) -> bool) {
        for op in self.snapshot() {
            if let Some((lsid, uid)) = &op.session {
                if picks(lsid, uid) {
                    op.killed.store(true, Ordering::Release);
                }
            }
        }
    }

    /// Register an index build's own operation, for as long as the guard
    /// lives: `currentOp` lists it under `desc`, and `killOp` runs
    /// `on_kill`. mongod numbers its build threads from 1 per process.
    pub fn begin_index_build(
        self: &Arc<Self>,
        uuid: [u8; 16],
        ns: String,
        command: Document,
        on_kill: Box<dyn Fn() + Send + Sync>,
    ) -> BuildOpGuard {
        static THREADS: AtomicI64 = AtomicI64::new(1);
        let opid = self.next_opid.fetch_add(1, Ordering::Relaxed);
        let running = Arc::new(RunningOp {
            opid,
            connection_id: 0,
            client: None,
            client_metadata: None,
            listing: Mutex::new(Listing {
                op: "command",
                ns,
                command,
                started: Instant::now(),
            }),
            killed: Arc::new(AtomicBool::new(false)),
            expired: AtomicBool::new(false),
            // The build's thread runs on no session: a kill of the
            // command's session interrupts the command, which aborts the
            // build with it (as `killOp` of the command does).
            session: None,
            users: Vec::new(),
            // The build's thread keeps no admissions of its own here.
            admission: None,
            build: Some(BuildOp {
                desc: format!(
                    "IndexBuildsCoordinatorMongod-{}",
                    THREADS.fetch_add(1, Ordering::Relaxed)
                ),
                uuid,
                on_kill,
            }),
            check: None,
            db: String::new(),
            locker: Mutex::default(),
            checks: None,
            yields: None,
            conflicts: None,
            cursor: Mutex::default(),
        });
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(opid, running);
        BuildOpGuard {
            registry: self.clone(),
            opid,
        }
    }
}

impl OpRegistry {
    /// Register a `dbCheck` run's own operation, for as long as the guard
    /// lives. It names no collection until [`RunningOp::check_collection`].
    pub fn begin_db_check(
        self: &Arc<Self>,
        locks: Option<Arc<LockManager>>,
        on_kill: Box<dyn Fn() + Send + Sync>,
    ) -> (Arc<RunningOp>, BuildOpGuard) {
        let opid = self.next_opid.fetch_add(1, Ordering::Relaxed);
        let running = Arc::new(RunningOp {
            opid,
            connection_id: 0,
            client: None,
            client_metadata: None,
            listing: Mutex::new(Listing {
                op: "none",
                ns: String::new(),
                command: Document::new(),
                started: Instant::now(),
            }),
            killed: Arc::new(AtomicBool::new(false)),
            expired: AtomicBool::new(false),
            session: None,
            users: Vec::new(),
            admission: None,
            build: None,
            check: Some(CheckOp {
                state: Mutex::default(),
                interrupt_checks: AtomicI64::new(0),
                locker: locks.map(|locks| {
                    let owner = locks.statement_owner();
                    (locks, owner)
                }),
                execution: Arc::default(),
                on_kill,
            }),
            db: String::new(),
            locker: Mutex::default(),
            checks: None,
            yields: None,
            conflicts: None,
            cursor: Mutex::default(),
        });
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(opid, running.clone());
        let guard = BuildOpGuard {
            registry: self.clone(),
            opid,
        };
        (running, guard)
    }
}

/// An index build's or a `dbCheck` run's registered operation, unregistered
/// on drop.
#[must_use = "the operation is unregistered when this guard drops"]
pub struct BuildOpGuard {
    registry: Arc<OpRegistry>,
    opid: i64,
}

impl Drop for BuildOpGuard {
    fn drop(&mut self) {
        self.registry
            .ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.opid);
    }
}

impl OpRegistry {
    /// The opid of index build `uuid`'s operation, while it runs.
    pub fn index_build_opid(&self, uuid: &[u8; 16]) -> Option<i64> {
        self.snapshot()
            .iter()
            .find(|op| op.build.as_ref().is_some_and(|b| &b.uuid == uuid))
            .map(|op| op.opid)
    }

    /// Whether a running `getMore` is reading the cursor `id`.
    pub fn cursor_in_use(&self, id: i64) -> bool {
        self.snapshot().iter().any(|op| op.cursor_id() == Some(id))
    }
}

/// Whether two clients' users are co-authorized, as mongod's
/// `AuthorizationSession::isCoauthorizedWith` has it: both have
/// authenticated no one, or they share a user.
fn coauthorized(users: &[(String, String)], caller: &[(String, String)]) -> bool {
    (users.is_empty() && caller.is_empty()) || users.iter().any(|u| caller.contains(u))
}

/// Whether a `currentOp` asks for the caller's operations only. The one
/// reading of `$ownOps`, for the privilege check and for the rows: while each
/// had its own, `0.5` passed the check as true and listed everyone's
/// operations as false.
pub(crate) fn own_ops(command: &Document) -> bool {
    command.get("$ownOps").is_some_and(crate::util::true_value)
}

/// `makeSessionFilterForAuthenticatedUsers`: the sessions of the caller's
/// one user, by the digest their `uid` carries, and with no user a pattern
/// that matches no session. `None` when every session is listed.
pub(crate) fn session_filter(
    own_only: bool,
    caller: &[(String, String)],
) -> Option<Option<Vec<u8>>> {
    own_only.then(|| match caller {
        [user] => Some(crate::session::user_digest(std::slice::from_ref(user))),
        _ => None,
    })
}

/// What the registered operation on this thread needs beside its context.
struct Current {
    registry: Arc<OpRegistry>,
    op: Arc<RunningOp>,
    cursors: Option<Arc<crate::cursors::CursorRegistry>>,
    transactions: Option<Arc<crate::transactions::TransactionRegistry>>,
    host: String,
    /// Whether `--auth` is on: only then are idle cursors and sessions
    /// filtered by their owner.
    auth_enabled: bool,
}

thread_local! {
    static CURRENT: RefCell<Option<Current>> = const { RefCell::new(None) };
}

/// Registers an operation for as long as it lives.
#[must_use = "the operation is unregistered when this guard drops"]
pub struct OpGuard {
    registry: Arc<OpRegistry>,
    opid: i64,
    previous: Option<Current>,
    _interrupt: secantus_core::deadline::InterruptGuard,
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        self.registry
            .ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.opid);
        let previous = self.previous.take();
        CURRENT.with(|c| *c.borrow_mut() = previous);
    }
}

/// The `find` an `update` or `delete` statement's row is planned as: its
/// query, `hint` and `collation` on its collection. `None` for any other
/// row, and for a whole `update` / `delete` command not yet at a statement.
fn statement_plan_request(op: &str, ns: &str, statement: &Document) -> Option<Document> {
    if !matches!(op, "update" | "remove") || !statement.contains_key("q") {
        return None;
    }
    let coll = ns.split_once('.').map_or(ns, |(_, c)| c);
    let mut find = doc! {
        "find": coll,
        "filter": statement.get("q").cloned().unwrap_or_else(|| Bson::Document(Document::new())),
    };
    for key in ["hint", "collation"] {
        if let Some(v) = statement.get(key) {
            find.insert(key, v.clone());
        }
    }
    Some(find)
}

/// The statement an `update` command's row lists while it runs, as mongod's
/// `UpdateOpEntry` serializes it: in its field order, with `multi` and
/// `upsert` spelled out (measured 8.2.11, 2026-12-28).
pub(crate) fn listed_update_statement(spec: &Document) -> Document {
    let mut out = Document::new();
    for key in ["q", "u", "c", "arrayFilters", "hint"] {
        if let Some(v) = spec.get(key) {
            out.insert(key, v.clone());
        }
    }
    out.insert("multi", spec.get_bool("multi").unwrap_or(false));
    out.insert("upsert", spec.get_bool("upsert").unwrap_or(false));
    for key in ["upsertSupplied", "collation", "sampleId"] {
        if let Some(v) = spec.get(key) {
            out.insert(key, v.clone());
        }
    }
    out
}

/// The statement a `delete` command's row lists while it runs, as mongod's
/// `DeleteOpEntry` serializes it (measured 8.2.11, 2026-12-28: `{q, limit}`).
pub(crate) fn listed_delete_statement(spec: &Document) -> Document {
    let mut out = Document::new();
    for key in ["q", "limit", "hint", "collation", "sampleId"] {
        if let Some(v) = spec.get(key) {
            out.insert(key, v.clone());
        }
    }
    out
}

/// mongod's `op` for a command.
fn op_kind(name: &str) -> &'static str {
    match name {
        "find" => "query",
        "getMore" => "getmore",
        "insert" => "insert",
        "update" => "update",
        "delete" => "remove",
        _ => "command",
    }
}

/// Register `doc`, about to run on `ctx`'s connection.
pub fn begin(registry: &Arc<OpRegistry>, doc: &Document, ctx: &crate::CommandContext) -> OpGuard {
    let name = doc.keys().next().map(String::as_str).unwrap_or("");
    let op = op_kind(name);
    let ns = match (op, doc.get(name)) {
        ("getmore", _) => doc
            .get_str("collection")
            .map(|c| format!("{}.{c}", ctx.db_name))
            .unwrap_or_else(|_| format!("{}.$cmd", ctx.db_name)),
        // A command that reads one collection is listed under it (mongod
        // 8.2.11: `count`, `distinct` and `findAndModify` too, 2026-10-27).
        (_, Some(Bson::String(coll)))
            if op != "command"
                || matches!(
                    name,
                    "aggregate" | "count" | "distinct" | "findAndModify" | "findandmodify"
                ) =>
        {
            format!("{}.{coll}", ctx.db_name)
        }
        _ => format!("{}.$cmd", ctx.db_name),
    };
    let (client, client_metadata) = ctx
        .conn_auth
        .as_ref()
        .and_then(|a| a.lock().ok())
        .map(|g| (g.peer_address.clone(), g.client_metadata.clone()))
        .unwrap_or_default();
    let session = crate::session::request_key(doc, ctx).map(|k| crate::session::key_parts(&k));
    let opid = registry.next_opid.fetch_add(1, Ordering::Relaxed);
    let running = Arc::new(RunningOp {
        opid,
        connection_id: ctx.connection_id,
        client,
        client_metadata,
        listing: Mutex::new(Listing {
            op,
            ns,
            command: crate::request_dump::snipped(doc).into_owned(),
            started: Instant::now(),
        }),
        killed: Arc::new(AtomicBool::new(false)),
        expired: AtomicBool::new(false),
        session,
        users: crate::session::authenticated(ctx),
        build: None,
        check: None,
        admission: Some((
            ctx.ingress_admission.clone(),
            ctx.execution_admission.clone(),
        )),
        db: ctx.db_name.clone(),
        locker: Mutex::new(OpLocks {
            manager: ctx.locks.clone(),
            ..OpLocks::default()
        }),
        checks: Some(secantus_core::deadline::interrupt_check_counter()),
        yields: Some(secantus_core::deadline::yield_counter()),
        conflicts: Some(secantus_core::deadline::conflict_counter()),
        cursor: Mutex::default(),
    });
    let killed = running.killed.clone();
    registry
        .ops
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(opid, running.clone());
    let host = match &ctx.server_address {
        Some((h, p)) => format!("{h}:{p}"),
        None => "secantus".to_string(),
    };
    let previous = CURRENT.with(|c| {
        c.borrow_mut().replace(Current {
            registry: registry.clone(),
            op: running,
            cursors: ctx.cursors.clone(),
            transactions: ctx.transactions.clone(),
            host,
            auth_enabled: ctx.require_auth,
        })
    });
    let interrupt = secantus_core::deadline::watch_interrupt(killed);
    OpGuard {
        registry: registry.clone(),
        opid,
        previous,
        _interrupt: interrupt,
    }
}

/// List the operation running on this thread as `op` on `ns`, running
/// `command`, from now until the guard drops, when its own listing comes
/// back. mongod 8.2.11 runs each op of a `bulkWrite` under a CurOp of its
/// own pushed on the command's: `currentOp` lists it as op `bulkWrite`, on
/// the op's namespace, with the op as its `command` and its clock started
/// at the op, under the command's opid (measured 2026-11-07, RM-324).
/// `None` off-server, with no operation registered.
pub fn list_current_as(
    op: &'static str,
    ns: String,
    mut command: Document,
) -> Option<ListingGuard> {
    CURRENT.with(|c| {
        let c = c.borrow();
        let running = c.as_ref()?.op.clone();
        // A statement is listed with its command's `comment` (measured
        // 8.2.11, 2026-12-29: `update`, `delete` and `bulkWrite`).
        if let Some(comment) = running.listing_lock().command.get("comment") {
            command.insert("comment", comment.clone());
        }
        let previous = std::mem::replace(
            &mut *running.listing_lock(),
            Listing {
                op,
                ns,
                command,
                started: Instant::now(),
            },
        );
        Some(ListingGuard { running, previous })
    })
}

/// [`list_current_as`] for a statement of the command running on this
/// thread, only when that command's own listing is op `parent`: an `update`
/// command's statements, not the writes `$merge` makes through the same
/// code (RM-216).
pub fn list_statement_of(
    parent: &str,
    op: &'static str,
    ns: String,
    command: Document,
) -> Option<ListingGuard> {
    let current_is_parent = CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|cur| cur.op.listing_lock().op == parent)
    });
    if !current_is_parent {
        return None;
    }
    list_current_as(op, ns, command)
}

/// Puts an operation's own listing back on drop.
#[must_use = "the listing is put back when this guard drops"]
pub struct ListingGuard {
    running: Arc<RunningOp>,
    previous: Listing,
}

impl Drop for ListingGuard {
    fn drop(&mut self) {
        // Swapped, not copied: the command's own listing holds every
        // statement it was sent, and this runs once for each of them.
        std::mem::swap(&mut *self.running.listing_lock(), &mut self.previous);
    }
}

/// A session's `lsid` as a `currentOp` row has it: its id and its owner's
/// digest.
pub(crate) fn lsid_document(id: &[u8], uid: &[u8]) -> Document {
    doc! {
        "id": bson::Binary { subtype: bson::spec::BinarySubtype::Uuid, bytes: id.to_vec() },
        "uid": bson::Binary { subtype: bson::spec::BinarySubtype::Generic, bytes: uid.to_vec() },
    }
}

/// The `lsid` of `request`, run on `ctx`'s connection, as a `currentOp` row
/// has it.
pub(crate) fn request_lsid(request: &Document, ctx: &crate::CommandContext) -> Option<Document> {
    crate::session::request_key(request, ctx).map(|k| crate::session::logical_session_id(&k))
}

/// A statement of the operation running on this thread asks `locks` for a
/// lock as `owner`: its row reports what that owner holds.
pub(crate) fn note_lock_owner(locks: &LockManager, owner: Owner) {
    CURRENT.with(|c| {
        let Ok(c) = c.try_borrow() else { return };
        let Some(cur) = c.as_ref() else { return };
        let mut kept = cur.op.op_locks();
        if !kept
            .manager
            .as_ref()
            .is_some_and(|m| std::ptr::eq(m.as_ref(), locks))
        {
            return;
        }
        if kept.owners.last() != Some(&owner) {
            kept.owners.retain(|o| *o != owner);
            if kept.owners.len() >= KEPT_OWNERS {
                kept.owners.remove(0);
            }
            kept.owners.push(owner);
        }
    });
}

/// The `getMore` running on this thread took its cursor: its row lists the
/// cursor as it is now until the operation ends, as mongod's `CurOp` keeps
/// the `GenericCursor` it is given once the cursor is pinned.
pub(crate) fn note_cursor(cursor: Option<crate::cursors::CursorSnapshot>) {
    if let Some(op) = current_op() {
        *op.cursor.lock().unwrap_or_else(|e| e.into_inner()) = cursor;
    }
}

/// The operation running on this thread took a lock: its row's
/// `lockStats` count it.
pub(crate) fn note_locks_taken() {
    CURRENT.with(|c| {
        let Ok(c) = c.try_borrow() else { return };
        if let Some(cur) = c.as_ref() {
            cur.op.op_locks().taken = crate::lock_manager::operation_lock_stats();
        }
    });
}

/// The operation running on this thread.
pub(crate) fn current_op() -> Option<Arc<RunningOp>> {
    CURRENT.with(|c| c.borrow().as_ref().map(|cur| cur.op.clone()))
}

/// What the operation running on this thread answers for having been
/// killed: 290 when its transaction expired under it (measured 8.2.11,
/// 2026-12-29, with no `TransientTransactionError` label), else 11601.
pub(crate) fn kill_reason() -> (i32, &'static str, &'static str) {
    let expired = CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|cur| cur.op.expired.load(Ordering::Acquire))
    });
    if expired {
        (
            290,
            "TransactionExceededLifetimeLimitSeconds",
            "operation was interrupted because the transaction exceeded the configured \
             'transactionLifetimeLimitSeconds'",
        )
    } else {
        (11601, "Interrupted", "operation was interrupted")
    }
}

/// [`kill_reason`] as the command's error.
pub(crate) fn kill_error() -> crate::CommandError {
    let (code, name, message) = kill_reason();
    crate::CommandError::new(code, name, message)
}

/// Whether the operation running on this thread has been killed.
pub fn current_killed() -> bool {
    CURRENT.with(|c| c.borrow().as_ref().is_some_and(|cur| cur.op.killed()))
}

/// The rows `$currentOp` lists: every active operation and, asked for, the
/// inactive ones (`idleConnections`: running `dbCheck`s), every idle
/// cursor -- one no running `getMore` is reading -- and, unless
/// `idleSessions: false`, every session idle in a transaction. `None` when no
/// registry is in place (an off-server context).
pub fn current_op_rows(
    all_users: bool,
    idle_connections: bool,
    idle_cursors: bool,
    idle_sessions: bool,
    storage: Option<&dyn crate::storage::Storage>,
) -> Option<Vec<Document>> {
    CURRENT.with(|c| {
        let c = c.borrow();
        let cur = c.as_ref()?;
        let ops = cur.registry.snapshot();
        let mut rows: Vec<Document> = ops
            .iter()
            .filter(|op| all_users || op.coauthorized_with(&cur.op.users))
            .filter(|op| idle_connections || op.active())
            .map(|op| op.describe(&cur.host, storage))
            .collect();
        // With auth on and not every user's operations asked for, an idle
        // cursor is listed to the user who opened it, and an idle session to
        // the user whose digest its `uid` is (mongod's
        // `CursorManager::getIdleCursors` and
        // `_reportCurrentOpsForIdleSessions`).
        let own_only = cur.auth_enabled && !all_users;
        // A connection between commands. With access control on it is
        // listed only when every user's operations are asked for: mongod
        // 8.2.11 gave a user's own second connection no row (measured
        // 2026-12-20, `$currentOp: {idleConnections: true}` and
        // `currentOp` with `$all` and `$ownOps`).
        if idle_connections && !own_only {
            rows.extend(cur.registry.idle_connection_rows(&cur.host, &ops));
        }
        if idle_cursors {
            if let Some(cursors) = &cur.cursors {
                for snap in cursors.snapshot() {
                    if ops.iter().any(|op| op.cursor_id() == Some(snap.cursor_id)) {
                        continue;
                    }
                    if own_only && !coauthorized(&snap.users, &cur.op.users) {
                        continue;
                    }
                    rows.push(idle_cursor_row(&cur.host, &snap, storage));
                }
            }
        }
        if idle_sessions {
            if let Some(transactions) = &cur.transactions {
                let owned_by = session_filter(own_only, &cur.op.users);
                rows.extend(transactions.idle_session_rows(&cur.host, owned_by));
            }
        }
        Some(rows)
    })
}

/// An idle cursor's `$currentOp` row, in mongod 8.2.11's field order: its
/// session, the plan of the command that opened it, and what it has
/// returned.
fn idle_cursor_row(
    host: &str,
    snap: &crate::cursors::CursorSnapshot,
    storage: Option<&dyn crate::storage::Storage>,
) -> Document {
    let listing = &snap.listing;
    let mut out = doc! {
        "type": "idleCursor",
        "host": host,
        "ns": snap.namespace.clone(),
    };
    if let Some(lsid) = &listing.lsid {
        out.insert("lsid", lsid.clone());
    }
    let db = snap.namespace.split('.').next().unwrap_or("");
    if let (Some(origin), Some(storage)) = (&listing.origin, storage) {
        let plan = crate::explain::summary::plan_info_unhashed(storage, db, origin);
        if let Some(summary) = plan.summary {
            out.insert("planSummary", summary);
        }
    }
    out.insert("cursor", cursor_block(snap));
    out
}

/// A cursor's `cursor` block of a `$currentOp` row, in mongod 8.2.11's field
/// order: its id, dates and counts, its flags and the command that opened it.
fn cursor_block(snap: &crate::cursors::CursorSnapshot) -> Document {
    let listing = &snap.listing;
    let mut cursor = doc! {
        "cursorId": Bson::Int64(snap.cursor_id),
        "createdDate": listing.created,
        "lastAccessDate": listing.last_access,
        "nDocsReturned": listing.docs_returned,
        "nBatchesReturned": listing.batches_returned,
        "noCursorTimeout": snap.no_cursor_timeout,
        "tailable": snap.tailable,
        "awaitData": snap.await_data,
    };
    if let Some(origin) = &listing.origin {
        cursor.insert("originatingCommand", origin.clone());
    }
    cursor
}
