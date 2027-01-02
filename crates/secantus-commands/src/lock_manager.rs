//! mongod's lock manager: hierarchical resource locks with acquisition
//! counting, the substrate for `serverStatus.locks` (RM-034) and for
//! transaction-held collection locks that `drop` / `createIndexes` /
//! `renameCollection` / `collMod` wait on (RM-084).
//!
//! The model is mongod's (mongo/db/concurrency): resources are `Global`,
//! `Database` and `Collection` (plus the special ones mongod reports,
//! `Mutex`, `Metadata`, `oplog`, `ReplicationStateTransition`,
//! `MultiDocumentTransactionsBarrier`), and a lock is taken in one of four
//! modes — intent-shared (`r`), intent-exclusive (`w`), shared (`R`) or
//! exclusive (`W`). A request waits while a holder has a mode the conflict
//! table rejects; intent modes exist so a hierarchy is locked top-down (a
//! collection `w` is taken holding the database's and the global's `w`).
//! Every acquisition is counted per resource and mode, and a wait also
//! counts `acquireWaitCount` and `timeAcquiringMicros` — exactly what
//! `serverStatus.locks` reports. The section is generated from these
//! counters, never a table of plausible counts.
//!
//! Locks are held either for one statement (a `find` takes `Global.r`,
//! `Database.r`, `Collection.r` and lets them go at the end) or to the end
//! of a transaction (a statement inside a transaction keeps the
//! collection's `r` or `w` until commit/abort — what a concurrent `drop`
//! then waits on, answering 50 at its `maxTimeMS`). Waits poll the
//! request's deadline (`secantus_core::deadline`), so a spent budget ends
//! the wait with `MaxTimeMsExpired`; with no budget armed the wait is
//! unbounded, as mongod's is without `maxTimeMS`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use secantus_core::deadline::MaxTimeMsExpired;

/// The four lock modes, mongod's letters for them, weakest first.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub enum Mode {
    /// Intent shared — mongod's `r`.
    Is,
    /// Intent exclusive — mongod's `w`.
    Ix,
    /// Shared — mongod's `R`.
    S,
    /// Exclusive — mongod's `W`.
    X,
}

impl Mode {
    /// mongod's name for the mode in a lock error (`IX`).
    pub fn name(self) -> &'static str {
        match self {
            Mode::Is => "IS",
            Mode::Ix => "IX",
            Mode::S => "S",
            Mode::X => "X",
        }
    }

    /// mongod's one-letter name, as `serverStatus.locks` shows it.
    pub fn letter(self) -> &'static str {
        match self {
            Mode::Is => "r",
            Mode::Ix => "w",
            Mode::S => "R",
            Mode::X => "W",
        }
    }

    /// mongod's conflict table (`lock_manager_defs.h`): a request of
    /// `self` cannot be granted while a holder has `held`. It is
    /// symmetric: IS goes with all but X, IX with IS and IX, S with IS and
    /// S, X with nothing. A read outside a transaction takes only the
    /// global IS (`statement_rounds`), so it never meets a collection's X.
    pub fn conflicts_with(self, held: Mode) -> bool {
        use Mode::*;
        matches!(
            (self, held),
            (Is, X) | (S, Ix) | (S, X) | (X, Is) | (X, Ix) | (X, S) | (X, X) | (Ix, S) | (Ix, X)
        )
    }
}

/// What a lock is taken on. `Database` and `Collection` carry the name;
/// `serverStatus.locks` groups the counts under the resource kind, as
/// mongod does.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Resource {
    Global,
    Database(String),
    Collection(String),
    Mutex,
    Metadata,
    Oplog,
    ReplicationStateTransition,
    MdtBarrier,
}

impl Resource {
    /// The resource as mongod names it in a lock error: `{Collection :
    /// db.c}` (measured 8.2.11).
    pub fn described(&self) -> String {
        match self {
            Resource::Collection(ns) => format!("{{Collection : {ns}}}"),
            Resource::Database(db) => format!("{{Database : {db}}}"),
            // mongod names the global lock by its id: "Unable to acquire IX
            // lock on '{Global : 0}'" (measured 8.2.11, 2026-10-20).
            Resource::Global => "{Global : 0}".to_string(),
            other => format!("{{{} : {}}}", other.kind(), other.kind()),
        }
    }

    /// The resource kind, as `serverStatus.locks` keys it.
    pub fn kind(&self) -> &'static str {
        match self {
            Resource::Global => "Global",
            Resource::Database(_) => "Database",
            Resource::Collection(_) => "Collection",
            Resource::Mutex => "Mutex",
            Resource::Metadata => "Metadata",
            Resource::Oplog => "oplog",
            Resource::ReplicationStateTransition => "ReplicationStateTransition",
            Resource::MdtBarrier => "MultiDocumentTransactionsBarrier",
        }
    }
}

/// Who holds a lock: a transaction (held to its end) or one statement.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Owner {
    /// A multi-document transaction; its locks release at commit/abort.
    Transaction(u64),
    /// One statement; released when the statement ends.
    Statement(u64),
}

#[derive(Default)]
struct Head {
    /// Every hold, to release precisely and to tell whom a waiter blocks on.
    holders: Vec<(Owner, Mode)>,
    /// The requests waiting, first come first: `(ticket, owner, mode)`.
    queue: std::collections::VecDeque<(u64, Owner, Mode)>,
}

impl Head {
    fn blocks(&self, owner: Owner, mode: Mode) -> bool {
        self.holders
            .iter()
            .any(|(o, m)| *o != owner && mode.conflicts_with(*m))
    }

    fn holds(&self, owner: Owner) -> bool {
        self.holders.iter().any(|(o, _)| *o == owner)
    }

    /// Whether the waiter with `ticket` would be granted now, as mongod's
    /// lock head grants its conflict queue: in order, each request
    /// compatible with the holds and with those granted before it, up to
    /// the first that is not, which every later request waits behind.
    fn grantable(&self, ticket: u64) -> bool {
        let mut granted: Vec<(Owner, Mode)> = Vec::new();
        for (t, owner, mode) in &self.queue {
            let blocked = self.blocks(*owner, *mode)
                || granted
                    .iter()
                    .any(|(o, m)| o != owner && mode.conflicts_with(*m));
            if blocked {
                return false;
            }
            if *t == ticket {
                return true;
            }
            granted.push((*owner, *mode));
        }
        false
    }
}

/// Per-resource, per-mode counters, the shape `serverStatus.locks` shows.
#[derive(Default)]
struct Stats {
    acquire_count: HashMap<Mode, u64>,
    acquire_wait_count: HashMap<Mode, u64>,
    time_acquiring_micros: HashMap<Mode, u64>,
}

/// Per-mode counter values, `(mode letter, count)` pairs — mongod's letters.
pub type ModeCounts = Vec<(&'static str, u64)>;

/// One resource kind's counters, the `serverStatus.locks` shape.
pub struct ResourceReport {
    pub kind: &'static str,
    pub acquire_count: ModeCounts,
    pub acquire_wait_count: ModeCounts,
    pub time_acquiring_micros: ModeCounts,
}

#[derive(Default)]
struct Inner {
    heads: HashMap<Resource, Head>,
    stats: HashMap<&'static str, Stats>,
    /// The owners waiting for a lock now, and the mode each waits for:
    /// mongod's `Locker::hasLockPending`.
    pending: HashMap<Owner, Mode>,
}

/// The server-wide lock manager, one per server: built into the server's
/// `Shared` and reached from handlers through `CommandContext`, like the
/// transaction registry. (`OnceLock` process-wide singletons are the other
/// convention; this one is per-server because its counters ARE the
/// server's `serverStatus.locks`, and two servers in one process — the
/// gauges run them embedded — must not count each other's locks.)
pub struct LockManager {
    inner: Mutex<Inner>,
    /// Waiters sleep on this; a release broadcasts. One condvar for every
    /// resource: lock waits are rare, broadcasts are cheap, and the
    /// backlog's lock-fairness item is the place queue order would come
    /// from if a workload ever needs it.
    changed: Condvar,
    next_owner: AtomicU64,
    next_ticket: AtomicU64,
    /// `fsync: {lock: true}`'s hold: how many locks are outstanding, and the
    /// owner holding the global lock in S while any are.
    fsync: Mutex<(u32, Option<Owner>)>,
    /// mongod's execution admission control, once the server wires it
    /// (`admission::execution`): an owner takes a ticket from its read or
    /// write pool as it takes the global lock (RM-355).
    execution: std::sync::OnceLock<std::sync::Arc<ExecutionControl>>,
    /// The execution ticket each owner holds, and whether from the read
    /// pool: mongod's `Locker::_ticket`, one per owner.
    tickets: Mutex<HashMap<Owner, (crate::admission::Ticket, bool)>>,
}

use crate::admission::execution::ExecutionControl;

impl Default for LockManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LockManager {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            changed: Condvar::new(),
            next_owner: AtomicU64::new(1),
            next_ticket: AtomicU64::new(1),
            fsync: Mutex::new((0, None)),
            execution: std::sync::OnceLock::new(),
            tickets: Mutex::new(HashMap::new()),
        }
    }

    /// Wire in the server's execution control (once).
    pub fn set_execution(&self, control: std::sync::Arc<ExecutionControl>) -> bool {
        self.execution.set(control).is_ok()
    }

    /// The server's execution control, when wired.
    pub fn execution(&self) -> Option<&std::sync::Arc<ExecutionControl>> {
        self.execution.get()
    }

    /// `fsync: {lock: true}`: the first lock takes the global lock in S under
    /// an owner of its own, waiting out the writers that hold it, so later
    /// writes (global IX) wait while reads (global IS) go on; each further
    /// lock only counts. Answers the new count. mongod 8.2.11's mechanism,
    /// nested locks included.
    pub fn fsync_lock(&self) -> u32 {
        let mut held = self.fsync.lock().unwrap_or_else(|e| e.into_inner());
        if held.0 == 0 {
            let owner = self.statement_owner();
            // No deadline: the lock waits as long as the writers it follows.
            let _ = self.acquire(owner, &Resource::Global, Mode::S);
            held.1 = Some(owner);
        }
        held.0 += 1;
        held.0
    }

    /// `fsyncUnlock`: one lock fewer, and the global lock let go with the
    /// last. `None` when no lock is held.
    pub fn fsync_unlock(&self) -> Option<u32> {
        let mut held = self.fsync.lock().unwrap_or_else(|e| e.into_inner());
        if held.0 == 0 {
            return None;
        }
        held.0 -= 1;
        if held.0 == 0 {
            if let Some(owner) = held.1.take() {
                self.release(owner);
            }
        }
        Some(held.0)
    }

    /// A fresh statement owner.
    pub fn statement_owner(&self) -> Owner {
        Owner::Statement(self.next_owner.fetch_add(1, Ordering::Relaxed))
    }

    /// A fresh transaction owner (a transaction keeps its locks to its
    /// end; the registry hands one out per open transaction).
    pub fn transaction_owner(&self) -> Owner {
        Owner::Transaction(self.next_owner.fetch_add(1, Ordering::Relaxed))
    }

    /// Take `mode` on `resource` for `owner`, waiting out conflicts until
    /// they clear or the request's deadline spends. Counts the acquisition,
    /// and the wait when there was one; a wait that ends on the deadline
    /// counts as a wait but leaves no hold.
    ///
    /// The global lock is taken with an execution ticket, before it, as
    /// mongod's `Locker::lockGlobal` takes one (RM-355): an owner without
    /// one takes one from the read pool for IS or S and from the write pool
    /// for IX, waiting for it when the pool has none free, and holds it
    /// until it lets the global lock go. X takes none. An error that ends
    /// the ticket's wait other than the deadline is kept for
    /// [`take_ticket_error`].
    /// Whether `owner` already holds `resource` in a mode that covers
    /// `mode`: the same mode, any mode over an intent shared request, or
    /// exclusive. A transaction re-uses such a lock, held by its unit of
    /// work to its end, without a new acquisition (RM-715).
    pub fn holds_covering(&self, owner: Owner, resource: &Resource, mode: Mode) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.heads.get(resource).is_some_and(|h| {
            h.holders
                .iter()
                .any(|(o, m)| *o == owner && (*m == mode || *m == Mode::X || mode == Mode::Is))
        })
    }

    pub fn acquire(
        &self,
        owner: Owner,
        resource: &Resource,
        mode: Mode,
    ) -> Result<(), MaxTimeMsExpired> {
        let ticketed = if matches!(resource, Resource::Global) {
            self.take_ticket(owner, mode)?
        } else {
            false
        };
        // The running operation's `currentOp` row reports this owner's
        // locks, waited for or held (RM-216).
        crate::ops::note_lock_owner(self, owner);
        let taken = self.acquire_lock(owner, resource, mode);
        crate::ops::note_locks_taken();
        if taken.is_err() && ticketed {
            self.drop_ticket(owner);
        }
        taken
    }

    /// Take a lock for a write made inside `owner`'s statement, under the
    /// locks it holds. One that holds the global lock asks for no execution
    /// ticket: it may have returned its own to wait and gone on without one
    /// (see [`without_ticket`]), and would be refused another while a
    /// request is queued on one of its locks.
    fn acquire_within(
        &self,
        owner: Owner,
        resource: &Resource,
        mode: Mode,
    ) -> Result<(), MaxTimeMsExpired> {
        let inside = holds_global(&self.inner.lock().unwrap_or_else(|e| e.into_inner()), owner);
        if !inside {
            return self.acquire(owner, resource, mode);
        }
        crate::ops::note_lock_owner(self, owner);
        let taken = self.acquire_lock(owner, resource, mode);
        crate::ops::note_locks_taken();
        taken
    }

    fn acquire_lock(
        &self,
        owner: Owner,
        resource: &Resource,
        mode: Mode,
    ) -> Result<(), MaxTimeMsExpired> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let began = Instant::now();
        let ticket_first = takes_flow_control_ticket(&inner, owner, resource, mode);
        // First come first served (RM-138): a request that finds others
        // waiting queues behind them, so a `drop` waiting on live writers is
        // not overtaken by every writer that comes after it. An owner that
        // already holds the resource converts in place, as mongod's do, and
        // never queues behind a waiter that waits on it.
        {
            let head = inner.heads.entry(resource.clone()).or_default();
            if !head.blocks(owner, mode) && (head.queue.is_empty() || head.holds(owner)) {
                head.holders.push((owner, mode));
                drop(inner);
                if ticket_first {
                    note_flow_control_ticket();
                }
                self.count(resource, mode, None);
                note_taken(resource, mode);
                // mongod's `Locker::_lockBegin`: a lock granted at once is
                // not granted to an operation that was killed or ran out of
                // time, and the check counts (RM-360) -- a re-take by the
                // owner already holding it (`recursiveCount` > 1) too, as
                // its acquisition counts in the line's `locks` (r8.2.11
                // `locker.cpp`: only a lock its unit of work still holds to
                // its end is re-used without either).
                if let Err(e) = secantus_core::deadline::check_for_interrupt() {
                    self.release_one(owner, resource);
                    return Err(e);
                }
                return Ok(());
            }
        }
        let converting = inner
            .heads
            .get(resource)
            .is_some_and(|head| head.holds(owner));
        let ticket = self.next_ticket.fetch_add(1, Ordering::Relaxed);
        // mongod checks for interrupt each time a waiting request wakes
        // (`CondVarLockGrantNotification::wait`), which its timing decides;
        // this wait polls on its own clock, so the count is not mongod's.
        secantus_core::deadline::unmatched();
        if !converting {
            if let Some(head) = inner.heads.get_mut(resource) {
                head.queue.push_back((ticket, owner, mode));
            }
        }
        inner.pending.insert(owner, mode);
        loop {
            let head = inner.heads.entry(resource.clone()).or_default();
            let ready = if converting {
                !head.blocks(owner, mode)
            } else {
                head.grantable(ticket)
            };
            if ready {
                head.queue.retain(|(t, _, _)| *t != ticket);
                head.holders.push((owner, mode));
                inner.pending.remove(&owner);
                drop(inner);
                if ticket_first {
                    note_flow_control_ticket();
                }
                // Those queued behind may now be grantable beside it.
                self.changed.notify_all();
                self.count(resource, mode, Some(began.elapsed()));
                note_taken(resource, mode);
                return Ok(());
            }
            // A kill ends the wait as a spent budget does: mongod 8.2.11
            // interrupts a `drop` or `createIndexes` waiting on a
            // transaction's lock with 11601 (RM-313).
            if secantus_core::deadline::expired() || secantus_core::deadline::interrupted() {
                head.queue.retain(|(t, _, _)| *t != ticket);
                inner.pending.remove(&owner);
                drop(inner);
                self.changed.notify_all();
                self.count(resource, mode, Some(began.elapsed()));
                return Err(MaxTimeMsExpired);
            }
            let (guard, _) = self
                .changed
                .wait_timeout(inner, Duration::from_millis(5))
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
    }

    /// Release `owner`'s latest hold on `resource`, waking waiters.
    fn release_one(&self, owner: Owner, resource: &Resource) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(head) = inner.heads.get_mut(resource) {
            if let Some(at) = head.holders.iter().rposition(|(o, _)| *o == owner) {
                head.holders.remove(at);
            }
        }
        let global_gone = matches!(resource, Resource::Global) && !holds_global(&inner, owner);
        drop(inner);
        if global_gone {
            self.drop_ticket(owner);
        }
        self.changed.notify_all();
    }

    /// Release every hold `owner` has, waking waiters, and its execution
    /// ticket with its global lock.
    pub fn release(&self, owner: Owner) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut any = false;
        for head in inner.heads.values_mut() {
            let before = head.holders.len();
            head.holders.retain(|(o, _)| *o != owner);
            any |= head.holders.len() != before;
        }
        inner
            .heads
            .retain(|_, h| !h.holders.is_empty() || !h.queue.is_empty());
        drop(inner);
        self.drop_ticket(owner);
        if any {
            self.changed.notify_all();
        }
    }

    /// Take `owner`'s execution ticket for the global lock in `mode` ahead
    /// of the lock itself, when `resource` is the global lock and it needs
    /// one: a caller that bounds the lock's wait does not bound the
    /// ticket's.
    pub fn take_global_ticket(
        &self,
        owner: Owner,
        resource: &Resource,
        mode: Mode,
    ) -> Result<(), MaxTimeMsExpired> {
        if matches!(resource, Resource::Global) {
            self.take_ticket(owner, mode)?;
        }
        Ok(())
    }

    /// The locks `owner` holds or waits for now, each kind in the strongest
    /// mode, as the `locks` of a `currentOp` row has them, and the kind and
    /// mode of the one it waits for (`waitingForLock`).
    pub fn held_by(&self, owner: Owner) -> (bson::Document, Option<(&'static str, Mode)>) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let pending = inner.heads.iter().find_map(|(resource, head)| {
            let (_, _, mode) = head.queue.iter().find(|(_, o, _)| *o == owner)?;
            Some((resource.kind(), *mode))
        });
        let mut out = bson::Document::new();
        for kind in KIND_ORDER {
            let mode = inner
                .heads
                .iter()
                .filter(|(resource, _)| resource.kind() == kind)
                .flat_map(|(_, head)| &head.holders)
                .filter(|(o, _)| *o == owner)
                .map(|(_, mode)| *mode)
                .chain(pending.filter(|(k, _)| *k == kind).map(|(_, mode)| mode))
                .max();
            if let Some(mode) = mode {
                out.insert(kind, mode.letter());
            }
        }
        (out, pending)
    }

    /// `globalLock.currentQueue`'s readers and writers: the operations
    /// waiting for an execution ticket, and those holding one with a lock
    /// request pending (mongod's `Locker::getClientState`), each a reader
    /// or a writer by the pool its ticket is from, or by the mode it waits
    /// for when it holds none.
    pub fn current_queue(&self) -> (i64, i64) {
        let (mut readers, mut writers) = match self.execution.get() {
            Some(control) => (
                control.holder(true).queued(),
                control.holder(false).queued(),
            ),
            None => (0, 0),
        };
        let pending: Vec<(Owner, Mode)> = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.pending.iter().map(|(o, m)| (*o, *m)).collect()
        };
        let tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        for (owner, mode) in pending {
            let reader = tickets
                .get(&owner)
                .map_or(matches!(mode, Mode::Is | Mode::S), |(_, r)| *r);
            if reader {
                readers += 1;
            } else {
                writers += 1;
            }
        }
        (readers, writers)
    }

    /// Return `owner`'s execution ticket while it keeps its locks (mongod's
    /// `Locker::releaseTicket`): what a transaction does between its
    /// statements, taking one again with its next statement's global lock.
    pub fn release_ticket(&self, owner: Owner) {
        self.drop_ticket(owner);
    }

    fn drop_ticket(&self, owner: Owner) {
        if KEEPS_TICKET.with(std::cell::Cell::get) {
            return;
        }
        let ticket = self
            .tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&owner);
        // Returned outside the map's lock: a release may wake a waiter.
        drop(ticket);
    }

    fn has_ticket(&self, owner: Owner) -> bool {
        self.tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&owner)
    }

    /// Whether this thread's operation holds an execution ticket under
    /// another owner, which a global lock it takes now rides on: mongod
    /// keeps one locker per operation, and its global locks after the
    /// first take no ticket of their own.
    fn rides(&self) -> bool {
        let me = self as *const LockManager as usize;
        TICKETED.with(|t| {
            let mut t = t.borrow_mut();
            let tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
            t.retain(|(lm, o)| *lm != me || tickets.contains_key(o));
            t.iter().any(|(lm, _)| *lm == me)
        })
    }

    /// Take `owner`'s execution ticket for a global lock in `mode`, when it
    /// needs one (see [`acquire`](Self::acquire)): `true` when it took one.
    fn take_ticket(&self, owner: Owner, mode: Mode) -> Result<bool, MaxTimeMsExpired> {
        let Some(control) = self.execution.get() else {
            return Ok(false);
        };
        if mode == Mode::X || self.has_ticket(owner) || self.rides() {
            return Ok(false);
        }
        let reader = matches!(mode, Mode::Is | Mode::S);
        let holder = control.holder(reader);
        let ctx = EXEC_ADMISSION
            .with(|c| c.borrow().clone())
            .unwrap_or_default();
        let mut interrupted = || {
            // mongod's waiter checks its operation each time it wakes.
            secantus_core::deadline::count_check();
            if secantus_core::deadline::interrupted() {
                return Err(crate::ops::kill_error());
            }
            if secantus_core::deadline::expired() {
                return Err(crate::CommandError::max_time_expired());
            }
            Ok(())
        };
        // An owner that already holds locks takes its ticket again (a
        // transaction's next statement): mongod's `reacquireTicket`, which
        // gives up rather than wait on a ticket that a request queued on
        // one of its locks may hold.
        let reacquiring = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.heads.values().any(|h| h.holds(owner))
        };
        // The whole acquisition is the operation's wait for execution
        // admission (`storageExecutionMicros`), a ticket that was free at
        // once included.
        let started = std::time::Instant::now();
        let taken = if reacquiring {
            self.reacquire(owner, mode, holder, &ctx, &mut interrupted)
        } else {
            holder.wait_for_ticket(&ctx, &mut interrupted)
        };
        ctx.record_acquiring(started.elapsed());
        match taken {
            Ok(ticket) => {
                self.tickets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(owner, (ticket, reader));
                let me = self as *const LockManager as usize;
                TICKETED.with(|t| t.borrow_mut().push((me, owner)));
                Ok(true)
            }
            Err(e) => {
                if e.code != MaxTimeMsExpired::CODE {
                    TICKET_ERROR.with(|t| *t.borrow_mut() = Some(e));
                }
                Err(MaxTimeMsExpired)
            }
        }
    }

    /// mongod's `Locker::reacquireTicket`: a ticket at once if one is free;
    /// else, while none of `owner`'s locks has a request queued on it,
    /// waiting for one 100 ms at a time; and when one has, 24 LockTimeout.
    fn reacquire(
        &self,
        owner: Owner,
        mode: Mode,
        holder: &std::sync::Arc<crate::admission::TicketHolder>,
        ctx: &std::sync::Arc<crate::admission::AdmissionContext>,
        interrupted: &mut dyn FnMut() -> Result<(), crate::CommandError>,
    ) -> Result<crate::admission::Ticket, crate::CommandError> {
        if let Some(ticket) = holder.try_acquire(ctx) {
            return Ok(ticket);
        }
        loop {
            let contended = {
                let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner
                    .heads
                    .iter()
                    .find(|(_, h)| h.holds(owner) && !h.queue.is_empty())
                    .map(|(r, _)| r.described())
            };
            interrupted()?;
            if let Some(resource) = contended {
                // mongod prints the lock mode's number (`LockMode`).
                let number = match mode {
                    Mode::Is => 1,
                    Mode::Ix => 2,
                    Mode::S => 3,
                    Mode::X => 4,
                };
                return Err(crate::CommandError::new(
                    LOCK_TIMEOUT,
                    "LockTimeout",
                    format!(
                        "Unable to acquire ticket with mode '{number}' due to detected lock \
                         conflict for resource {resource}"
                    ),
                ));
            }
            let until = Some(std::time::Instant::now() + Duration::from_millis(100));
            if let Some(ticket) = holder.wait_for_ticket_until(ctx, until, interrupted)? {
                return Ok(ticket);
            }
        }
    }

    /// The `serverStatus.locks` document: per resource kind, its per-mode
    /// counts. Modes with no acquisitions are omitted, and
    /// `acquireWaitCount` / `timeAcquiringMicros` appear only for modes
    /// that waited — mongod's rendering.
    pub fn server_status_locks(&self) -> Vec<ResourceReport> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // mongod's `ResourceType` order, which `serverStatus.locks` keeps.
        const ORDER: [&str; 8] = [
            "MultiDocumentTransactionsBarrier",
            "ReplicationStateTransition",
            "Global",
            "Database",
            "Collection",
            "Metadata",
            "Mutex",
            "oplog",
        ];
        let mut kinds: Vec<&'static str> = inner.stats.keys().copied().collect();
        kinds.sort_by_key(|k| ORDER.iter().position(|o| o == k).unwrap_or(ORDER.len()));
        kinds
            .into_iter()
            .map(|kind| {
                let s = &inner.stats[kind];
                let mut modes: Vec<Mode> = s.acquire_count.keys().copied().collect();
                modes.sort();
                let acquire_count = modes
                    .iter()
                    .map(|m| (m.letter(), s.acquire_count[m]))
                    .collect();
                let acquire_wait_count = modes
                    .iter()
                    .filter_map(|m| s.acquire_wait_count.get(m).map(|n| (m.letter(), *n)))
                    .collect();
                let time_acquiring_micros = modes
                    .iter()
                    .filter_map(|m| s.time_acquiring_micros.get(m).map(|n| (m.letter(), *n)))
                    .collect();
                ResourceReport {
                    kind,
                    acquire_count,
                    acquire_wait_count,
                    time_acquiring_micros,
                }
            })
            .collect()
    }

    fn count(&self, resource: &Resource, mode: Mode, waited: Option<Duration>) {
        // An index build's locks are counted by its own locker
        // ([`note_server_grant`]).
        if UNCOUNTED.with(std::cell::Cell::get) {
            return;
        }
        note_operation_lock(resource.kind(), mode, waited.is_some());
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let s = inner.stats.entry(resource.kind()).or_default();
        *s.acquire_count.entry(mode).or_default() += 1;
        if let Some(d) = waited {
            *s.acquire_wait_count.entry(mode).or_default() += 1;
            *s.time_acquiring_micros.entry(mode).or_default() += d.as_micros() as u64;
        }
    }
}

/// What a statement does to the data, read from the command name the way
/// mongod's dispatch classifies it: reads take intent-shared, writes
/// intent-exclusive, and DDL takes the collection exclusively.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    Read,
    Write,
    Ddl,
}

/// mongod's class for a command (mongo/db/commands / the lock-taking
/// patterns in each command's implementation).
pub fn classify(name: &str) -> Class {
    match name {
        "find" | "getMore" | "count" | "distinct" | "aggregate" | "collStats" | "dbStats"
        | "listCollections" | "listIndexes" | "indexStats" | "dataSize" | "storageDetails" => {
            Class::Read
        }
        // `createIndexes` takes the collection exclusively: mongod's
        // non-concurrent build blocks writers, and an open transaction's
        // collection lock must block the build (RM-084's decision names it
        // among the waiters; an `IX` would be compatible with the `IX` a
        // writing transaction holds and never wait).
        "drop" | "create" | "collMod" | "renameCollection" | "dropDatabase" | "dropIndexes"
        | "dropIndexesForUUID" | "convertToCapped" | "createIndexes" => Class::Ddl,
        _ => Class::Write,
    }
}

/// The lock chain a statement takes: mongod's hierarchy, global first, then
/// the database, then the collection when the command names one — reads
/// intent-shared all the way, writes intent-exclusive, DDL's collection lock
/// exclusive. `renameCollection` names a second namespace in `to`. Commands
/// that address no database (the pure-global admin family: `hello`,
/// `serverStatus`, `isMaster`, `ping`, …) take the global level alone, as
/// mongod's Global lock is the one every operation passes through.
pub fn statement_chain(doc: &bson::Document, db: &str) -> Vec<(Resource, Mode)> {
    use Mode::*;
    let Some(name) = doc.keys().next().map(String::as_str) else {
        return vec![(Resource::Global, Is)];
    };
    let class = classify(name);
    let intent = match class {
        Class::Read => Is,
        Class::Write | Class::Ddl => Ix,
    };
    // The pure-global family: no $db addressing beyond the administrative.
    const GLOBAL_ONLY: &[&str] = &[
        "hello",
        "isMaster",
        "ismaster",
        "serverStatus",
        "ping",
        "whatsmyuri",
        "features",
        "hostInfo",
        "connectionStatus",
        "logout",
        "saslStart",
        "saslContinue",
        "authenticate",
        "listDatabases",
        "replSetGetStatus",
        "replSetGetConfig",
    ];
    let mut chain = vec![(Resource::Global, intent)];
    if GLOBAL_ONLY.contains(&name) {
        return chain;
    }
    let coll = doc.get_str(name).ok().filter(|s| !s.is_empty());
    // `renameCollection` (an admin command) names QUALIFIED namespaces in
    // its arguments — the source in the command name, the target in `to`;
    // every other collection-taking command names one in the `$db` it runs
    // against.
    let ns_of = |c: &str| {
        if name == "renameCollection" {
            c.to_string()
        } else {
            format!("{db}.{c}")
        }
    };
    let db_mode = if matches!(name, "createDatabase" | "dropDatabase") {
        X
    } else {
        intent
    };
    let db_level = coll
        .map(|c| ns_of(c).split('.').next().unwrap_or(db).to_string())
        .unwrap_or_else(|| db.to_string());
    chain.push((Resource::Database(db_level), db_mode));
    if let Some(coll) = coll {
        let mode = if class == Class::Ddl { X } else { intent };
        chain.push((Resource::Collection(ns_of(coll)), mode));
    }
    if name == "renameCollection" {
        if let Ok(to) = doc.get_str("to") {
            // The target's database is locked too when it is another, and
            // each pair in one order whichever way the rename goes, as
            // mongod orders its two collection locks: renames of `a` to `b`
            // and of `b` to `a` each took the first and waited for the
            // other's, for ever (#2075).
            let to_db = Resource::Database(to.split('.').next().unwrap_or(db).to_string());
            let to = Resource::Collection(to.to_string());
            for (resource, mode) in [(to_db, db_mode), (to, X)] {
                if !chain.iter().any(|(held, _)| *held == resource) {
                    chain.push((resource, mode));
                }
            }
            chain[1..].sort_by_key(|(resource, _)| match resource {
                Resource::Database(name) => (0, name.clone()),
                Resource::Collection(name) => (1, name.clone()),
                _ => (2, String::new()),
            });
        }
    }
    chain
}

/// What the rounds of a statement depend on, read from the store before
/// it runs.
pub trait Facts {
    /// The collection exists (a view counts).
    fn exists(&self, coll: &str) -> bool;
    /// The collection holds no document.
    fn is_empty(&self, coll: &str) -> bool;
    /// The key patterns of the collection's indexes.
    fn index_keys(&self, coll: &str) -> Vec<bson::Document>;
    /// The names of the database's collections and views.
    fn collections(&self) -> Vec<String>;
    /// The names of the server's databases.
    fn databases(&self) -> Vec<String>;
    /// The names of `db`'s collections as mongod's catalog holds them: its
    /// views left out, and `system.views` in when it has one.
    fn collections_of(&self, db: &str) -> Vec<String>;
    /// The server runs as a replica set's primary, not a standalone.
    fn replica_set(&self) -> bool {
        false
    }
    /// The command names a time-series collection and runs on its buckets:
    /// mongod looks the collection up under a global IS of its own first.
    fn raw_data(&self) -> bool {
        false
    }
    /// The collection is a view.
    fn is_view(&self, _coll: &str) -> bool {
        false
    }
    /// The collection is a time-series one, which mongod reads as a view
    /// over its buckets.
    fn is_time_series(&self, _coll: &str) -> bool {
        false
    }
}

/// [`Facts`] off a server's storage; with none (unit tests), every
/// collection exists and is empty.
pub struct StorageFacts<'a> {
    pub storage: Option<&'a std::sync::Arc<dyn crate::storage::Storage>>,
    pub db: &'a str,
    /// The server runs as a replica set's primary (`--replSet`).
    pub replica_set: bool,
    /// The command named a time-series collection and runs on its buckets
    /// (`rawData`).
    pub raw_data: bool,
}

impl Facts for StorageFacts<'_> {
    fn raw_data(&self) -> bool {
        self.raw_data
    }
    fn replica_set(&self) -> bool {
        self.replica_set
    }
    fn is_view(&self, coll: &str) -> bool {
        self.storage
            .is_some_and(|s| crate::views::is_view(s.as_ref(), self.db, coll))
    }
    fn is_time_series(&self, coll: &str) -> bool {
        self.storage.is_some_and(|s| {
            s.get_collection_options(self.db, coll)
                .is_ok_and(|o| o.contains_key("timeseries"))
        })
    }
    fn exists(&self, coll: &str) -> bool {
        self.storage
            .is_none_or(|s| s.collection_exists(self.db, coll).unwrap_or(true))
    }

    fn is_empty(&self, coll: &str) -> bool {
        self.storage
            .is_none_or(|s| matches!(s.collection_count_at_most(self.db, coll, 0), Ok(Some(0))))
    }

    fn index_keys(&self, coll: &str) -> Vec<bson::Document> {
        self.storage
            .and_then(|s| s.list_indexes(self.db, coll).ok())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|ix| ix.get_document("key").ok().cloned())
            .collect()
    }

    fn collections(&self) -> Vec<String> {
        self.storage
            .and_then(|s| s.list_collections(self.db).ok())
            .unwrap_or_default()
    }

    fn databases(&self) -> Vec<String> {
        self.storage
            .and_then(|s| s.list_databases().ok())
            .unwrap_or_default()
    }

    fn collections_of(&self, db: &str) -> Vec<String> {
        self.storage
            .and_then(|s| crate::views::catalog_collections(s.as_ref(), db).ok())
            .unwrap_or_default()
    }
}

/// The rounds a statement OUTSIDE a transaction takes, where mongod 8.2.11
/// was measured (2026-10-17, `serverStatus.locks` around one run of each);
/// `None` for a command not measured, which takes [`statement_chain`].
/// mongod lets a round go before it takes the next, and holds the last
/// while the statement runs:
///
/// - a read (`find`, `getMore`, `aggregate` without `$out` / `$merge`,
///   `count`, `distinct`, `listCollections`, `listIndexes`,
///   `listDatabases`, `collStats`) takes the global IS alone -- reads are
///   lock-free below it;
/// - `insert` a round of IX on the state transition, global, database and
///   collection locks, three when it creates the collection; `update` and
///   `delete` a round per statement; `findAndModify` a round without the
///   collection, and a full one inside it;
/// - `create` a write round, and a round that reads the collection when it
///   exists already; `drop` / `dropIndexes` a write round and then one with
///   the collection in X, or the database round alone when there is no
///   collection; `dropDatabase` the database in X;
/// - `hello`, `ping`, `serverStatus` and `killCursors` take nothing.
pub fn statement_rounds(
    doc: &bson::Document,
    db: &str,
    facts: &dyn Facts,
) -> Option<Vec<Vec<(Resource, Mode)>>> {
    let exists = |c: &str| facts.exists(c);
    use Mode::*;
    let name = doc.keys().next().map(String::as_str)?;
    let coll = doc.get_str(name).ok().filter(|s| !s.is_empty());
    let write_round = |coll: Option<&str>| {
        let mut r = vec![
            (Resource::ReplicationStateTransition, Ix),
            (Resource::Global, Ix),
            (Resource::Database(db.to_string()), Ix),
        ];
        if let Some(c) = coll {
            r.push((Resource::Collection(format!("{db}.{c}")), Ix));
        }
        r
    };
    let statements = |key: &str| match doc.get(key) {
        Some(bson::Bson::Array(items)) => items.len().max(1),
        _ => 1,
    };
    let read = || Some(vec![vec![(Resource::Global, Is)]]);
    match name {
        // `fsync` and `fsyncUnlock` manage the global lock themselves.
        "hello" | "isMaster" | "ismaster" | "ping" | "serverStatus" | "killCursors" | "fsync"
        | "fsyncUnlock" => Some(Vec::new()),
        // The server's own state, no data: no lock at all (measured 8.2.11,
        // 2026-10-24, in valid forms).
        "buildInfo"
        | "buildinfo"
        | "connPoolStats"
        | "connectionStatus"
        | "dropConnections"
        | "features"
        | "getClusterParameter"
        | "getCmdLineOpts"
        | "getDefaultRWConcern"
        | "getLog"
        | "getParameter"
        | "hostInfo"
        | "listCommands"
        | "top"
        | "whatsmyuri" => Some(Vec::new()),
        // Nor do these, so under `fsyncLock` a client can close and an
        // operation be found and killed (measured 8.2.11, 2026-11-30).
        "currentOp"
        | "endSessions"
        | "killAllSessions"
        | "killAllSessionsByPattern"
        | "killOp"
        | "killSessions"
        | "lockInfo"
        | "logout"
        | "refreshSessions"
        | "replSetFreeze"
        | "replSetGetConfig"
        | "rotateCertificates"
        | "setParameter"
        | "startSession" => Some(Vec::new()),
        "replSetGetStatus" => read(),
        // Reading the level; setting one was not measured.
        "profile" if doc.get("profile").and_then(crate::util::as_i64) == Some(-1) => {
            Some(vec![vec![
                (Resource::Global, Is),
                (Resource::Database(db.to_string()), Is),
                (Resource::Collection(format!("{db}.system.profile")), Is),
            ]])
        }
        // `listDatabases` takes one more global IS for each database whose
        // size it reads, as it reads it (`global_reads`).
        "find" | "count" | "distinct" => {
            // Of a view or a time-series collection: the command's own locks
            // find out that it is one, then the aggregation that answers it
            // takes the rounds it takes alone (measured 8.2.11, 2027-01-01).
            let of_view = coll.is_some_and(|c| facts.is_view(c) || facts.is_time_series(c));
            Some(vec![
                vec![(Resource::Global, Is)];
                if of_view { 3 } else { 1 }
            ])
        }
        "getMore" | "listCollections" | "listIndexes" | "listDatabases" | "collStats"
        | "rolesInfo" | "usersInfo" => read(),
        // The older read path: the replication state transition lock first.
        "dataSize"
        | "planCacheClear"
        | "planCacheClearFilters"
        | "planCacheListFilters"
        | "planCacheSetFilter" => {
            let ns = if name == "dataSize" {
                // A name that is no collection's is refused before any lock.
                let names_one = |ns: &&str| {
                    ns.split_once('.')
                        .is_some_and(|(d, c)| !d.is_empty() && !c.is_empty())
                };
                if coll.filter(names_one).is_none() {
                    return Some(Vec::new());
                }
                coll.map(str::to_string)
            } else {
                coll.map(|c| format!("{db}.{c}"))
            };
            let mut round = vec![
                (Resource::ReplicationStateTransition, Ix),
                (Resource::Global, Is),
            ];
            if let Some(ns) = ns {
                let in_db = ns.split('.').next().unwrap_or(db).to_string();
                round.push((Resource::Database(in_db), Is));
                round.push((Resource::Collection(ns), Is));
            }
            Some(vec![round])
        }
        // So does `dbCheck`, the collection or each of the database's; its
        // run takes locks of its own (measured 8.2.11, 2026-11-30).
        "dbCheck" => {
            let colls = match coll {
                Some(c) => vec![c.to_string()],
                None => facts.collections_of(db),
            };
            let mut round = vec![
                (Resource::ReplicationStateTransition, Ix),
                (Resource::Global, Is),
                (Resource::Database(db.to_string()), Is),
            ];
            let names = colls.iter().map(|c| format!("{db}.{c}"));
            round.extend(names.map(|ns| (Resource::Collection(ns), Is)));
            Some(vec![round])
        }
        // `filemd5` reads `<root>.chunks` the same way.
        "filemd5" => {
            let root = doc.get_str("root").unwrap_or("fs");
            Some(vec![vec![
                (Resource::ReplicationStateTransition, Ix),
                (Resource::Global, Is),
                (Resource::Database(db.to_string()), Is),
                (Resource::Collection(format!("{db}.{root}.chunks")), Is),
            ]])
        }
        // What the explained command reads with, or one write round for a
        // write, which is planned and not run.
        "explain" => {
            let inner = doc.get_document("explain").ok()?;
            let verb = inner.keys().next().map(String::as_str)?;
            let target = inner.get_str(verb).ok().filter(|s| !s.is_empty());
            match verb {
                // One of several statements is refused before it locks.
                "update" | "delete"
                    if ["updates", "deletes"]
                        .iter()
                        .any(|k| inner.get_array(k).is_ok_and(|s| s.len() != 1)) =>
                {
                    Some(Vec::new())
                }
                "update" | "delete" | "findAndModify" | "findandmodify" => {
                    Some(vec![write_round(target)])
                }
                // The locks the read itself takes: a view's and a
                // time-series collection's are found out first, and so are
                // the buckets of one read raw (measured 8.2.11, 2027-01-02).
                "find" | "count" | "distinct" | "aggregate" => {
                    if crate::raw_data::asked(inner)
                        && target.is_some_and(|c| facts.is_time_series(c))
                    {
                        return Some(vec![vec![(Resource::Global, Is)]; 2]);
                    }
                    if verb == "aggregate" && ends_in_write(inner) {
                        return read();
                    }
                    statement_rounds(inner, db, facts)
                }
                _ => read(),
            }
        }
        // Twice the transition and global locks, then the database in S
        // with each of its collections in IS.
        "dbHash" => {
            let opening = vec![
                (Resource::ReplicationStateTransition, Ix),
                (Resource::Global, Is),
            ];
            let mut hashing = opening.clone();
            hashing.push((Resource::Database(db.to_string()), S));
            hashing.extend(
                facts
                    .collections()
                    .into_iter()
                    .map(|c| (Resource::Collection(format!("{db}.{c}")), Is)),
            );
            Some(vec![opening, hashing])
        }
        "aggregate" => {
            if !ends_in_write(doc) {
                // A collectionless aggregate (`aggregate: 1`: `$documents`,
                // `$currentOp`, `$listLocalSessions`) takes no lock of its
                // own (measured 8.2.11, 2026-11-09).
                if collectionless_without_reads(doc) {
                    return Some(Vec::new());
                }
                // A view, and a time-series collection is one over its buckets:
                // `runAggregate` takes the view's locks, finds the view,
                // lets them go and runs the resolved pipeline over the
                // collection beneath under locks of its own
                // (`runAggregateOnView`; measured 8.2.11, 2026-12-13 and
                // 2027-01-01: the global IS twice, however deep the views).
                if coll.is_some_and(|c| facts.is_view(c) || facts.is_time_series(c)) {
                    return Some(vec![vec![(Resource::Global, Is)]; 2]);
                }
                return read();
            }
            let merges = matches!(doc.get("pipeline"), Some(bson::Bson::Array(stages))
                if stages.last().and_then(bson::Bson::as_document)
                    .is_some_and(|d| d.contains_key("$merge")));
            if merges {
                // The global IS, and again for the first buffer its cursor
                // stage loads, which one over a collection that is not
                // there does not (measured 8.2.11, 2027-01-02); the writes
                // take their rounds as they go (`write_rounds`).
                let loads = usize::from(coll.is_none_or(exists));
                return Some(vec![vec![(Resource::Global, Is)]; 1 + loads]);
            }
            out_rounds(doc, db, coll, facts)
        }
        "insert" => {
            let c = coll?;
            let n = if exists(c) { 1 } else { 3 };
            Some((0..n).map(|_| write_round(Some(c))).collect())
        }
        "update" | "delete" => {
            let c = coll?;
            let key = if name == "update" {
                "updates"
            } else {
                "deletes"
            };
            Some((0..statements(key)).map(|_| write_round(Some(c))).collect())
        }
        // The full round is taken inside the first, which it holds: the
        // write takes one flow control ticket where `drop`'s two rounds
        // take two (measured 8.2.11).
        // One that removes takes a single write round, whether or not it
        // finds a document, retryable or not (measured 8.2.11, 2026-11-17).
        "findAndModify" | "findandmodify" => {
            let c = coll?;
            if doc.get("remove").is_some_and(crate::util::truthy) {
                return Some(vec![write_round(Some(c))]);
            }
            let mut nested = write_round(None);
            nested.extend(write_round(Some(c)));
            Some(vec![nested])
        }
        "create" => {
            let c = coll?;
            let mut r = vec![write_round(Some(c))];
            if exists(c) {
                r.push(vec![
                    (Resource::ReplicationStateTransition, Ix),
                    (Resource::Global, Is),
                    (Resource::Database(db.to_string()), Is),
                    (Resource::Collection(format!("{db}.{c}")), Is),
                ]);
            }
            Some(r)
        }
        "drop" | "dropIndexes" | "deleteIndexes" => {
            let c = coll?;
            if !exists(c) {
                return Some(vec![write_round(None)]);
            }
            let mut exclusive = write_round(None);
            exclusive.push((Resource::Collection(format!("{db}.{c}")), X));
            Some(vec![write_round(Some(c)), exclusive])
        }
        // A global IS alone, then one write round that takes the
        // collection in X twice, the second nested in the first, so one
        // flow control ticket (measured 8.2.11, 2026-11-16: transition w 1,
        // global r 1 w 1, database w 1, collection W 2). A collection that
        // is not there takes the same rounds, and its entry point then
        // reads the latest optime as for any write that logged nothing
        // (measured 8.2.11, 2026-11-28: transition w 2, global r 2 w 1).
        "collMod" => {
            let c = coll?;
            let mut x = write_round(None);
            x.push((Resource::Collection(format!("{db}.{c}")), X));
            x.push((Resource::Collection(format!("{db}.{c}")), X));
            Some(vec![vec![(Resource::Global, Is)], x])
        }
        "dropDatabase" => Some(vec![vec![
            (Resource::ReplicationStateTransition, Ix),
            (Resource::Global, Ix),
            (Resource::Database(db.to_string()), X),
        ]]),
        // The command's own locker, measured on mongod 8.2.11 (2026-12-10):
        // a collection that is not there is created beneath one write round
        // (transition w 3, global r 2 w 2, database w 2, collection w 2,
        // one flow control ticket); an index already there takes a read and a
        // write round (transition w 3, global r 3 w 1, flow control 1); and a
        // build, of an empty collection or of one with documents, the same
        // locks (transition w 6, global r 4 w 2, database w 2, collection w 1
        // W 1, two tickets). A build's own locks are its thread's, which
        // `index_build_locker` counts for its line (RM-1104).
        "createIndexes" => {
            let c = coll?;
            let global = || vec![(Resource::Global, Is)];
            let rstl = || vec![(Resource::ReplicationStateTransition, Ix)];
            if !exists(c) {
                // It creates the collection, in one round that takes the
                // write locks twice.
                let mut both = write_round(Some(c));
                both.extend(write_round(Some(c)));
                return Some(vec![global(), both]);
            }
            let have = facts.index_keys(c);
            let asked: Vec<bson::Document> = match doc.get("indexes") {
                Some(bson::Bson::Array(specs)) => specs
                    .iter()
                    .filter_map(|s| s.as_document()?.get_document("key").ok().cloned())
                    .collect(),
                _ => Vec::new(),
            };
            if !asked.is_empty() && asked.iter().all(|k| have.contains(k)) {
                // Every index is there already: nothing is built.
                // (A standalone's: as before, its line's global read one
                // more than mongod's.)
                if !facts.replica_set() {
                    return Some(vec![global(), write_round(Some(c))]);
                }
                return Some(vec![global(), global(), rstl(), write_round(Some(c))]);
            }
            // A build: the collection in X while it is set up, a write
            // round, and what a build leaves of the command's own. A
            // standalone's takes one global read and one transition round
            // fewer (measured, transition w 4, global r 1 beside the log's).
            let mut x = write_round(None);
            x.push((Resource::Collection(format!("{db}.{c}")), X));
            let reps = if facts.replica_set() { 3 } else { 1 };
            let mut rounds: Vec<Vec<(Resource, Mode)>> = (0..reps).map(|_| global()).collect();
            rounds.extend((0..reps).map(|_| rstl()));
            if !facts.replica_set() {
                rounds.push(rstl());
            }
            rounds.push(x);
            if facts.is_empty(c) {
                rounds.push(write_round(Some(c)));
            } else {
                // Over documents the command holds no collection lock
                // while the build scans, so the collection takes writes
                // (RM-187): the round held through the build is the
                // hierarchy above the collection, its collection IX counted
                // in a round of its own. (A held collection lock would
                // block a second `createIndexes` on the collection, which
                // takes it exclusively first.)
                rounds.push(vec![(Resource::Collection(format!("{db}.{c}")), Ix)]);
                rounds.push(write_round(None));
            }
            Some(rounds)
        }
        // A round on each database it reads, and inside it one on each of
        // the database's collections -- or the one named, whether or not it
        // exists -- as it validates it (measured 8.2.11: a view takes none
        // and `system.views` one; a database that does not exist takes its
        // own round alone). The request has parsed (`parse_before_locks`).
        "validateDBMetadata" => {
            let named = |key: &str| doc.get_str(key).ok().map(str::to_string);
            let dbs = match named("db") {
                Some(db) => vec![db],
                None => facts.databases(),
            };
            let existing = facts.databases();
            let read = |db: &str, coll: Option<&str>| {
                let mut r = vec![
                    (Resource::ReplicationStateTransition, Ix),
                    (Resource::Global, Is),
                    (Resource::Database(db.to_string()), Is),
                ];
                if let Some(c) = coll {
                    r.push((Resource::Collection(format!("{db}.{c}")), Is));
                }
                r
            };
            let mut rounds = Vec::new();
            for db in &dbs {
                rounds.push(read(db, None));
                if !existing.contains(db) {
                    continue;
                }
                let colls = match named("collection") {
                    Some(c) => vec![c],
                    None => facts.collections_of(db),
                };
                rounds.extend(colls.iter().map(|c| read(db, Some(c))));
            }
            Some(rounds)
        }
        "dbStats" => {
            let mut round = vec![
                (Resource::ReplicationStateTransition, Ix),
                (Resource::Global, Is),
                (Resource::Database(db.to_string()), Is),
            ];
            // IS on each collection and view.
            round.extend(
                facts
                    .collections()
                    .into_iter()
                    .map(|c| (Resource::Collection(format!("{db}.{c}")), Is)),
            );
            Some(vec![round])
        }
        _ => None,
    }
}

/// Whether an `aggregate` writes what it reads (`$out`, `$merge`).
fn ends_in_write(doc: &bson::Document) -> bool {
    matches!(doc.get("pipeline"), Some(bson::Bson::Array(stages))
    if stages.iter().any(|s| s.as_document().is_some_and(|d| {
        d.contains_key("$out") || d.contains_key("$merge")
    })))
}

/// Stages that read a collection or the oplog, at any depth of a pipeline.
const READING_STAGES: [&str; 6] = [
    "$lookup",
    "$unionWith",
    "$graphLookup",
    "$out",
    "$merge",
    "$changeStream",
];

/// Whether `doc` is an `aggregate` on no collection whose pipeline reads
/// none either: mongod's `runAggregate` takes no collection or global lock
/// for a collectionless namespace (`<db>.$cmd.aggregate`), only what its
/// stages read.
fn collectionless_without_reads(doc: &bson::Document) -> bool {
    fn reads(value: &bson::Bson) -> bool {
        match value {
            bson::Bson::Document(d) => d
                .iter()
                .any(|(k, v)| READING_STAGES.contains(&k.as_str()) || reads(v)),
            bson::Bson::Array(items) => items.iter().any(reads),
            _ => false,
        }
    }
    !matches!(doc.get("aggregate"), Some(bson::Bson::String(_)))
        && doc.get("pipeline").is_some_and(|p| !reads(p))
}

/// An `aggregate` that ends in `$out` (mongod 8.2.12 on Linux x86-64, the
/// exemplar build): a round that reads the source, six of the global IS
/// while the pipeline and its target are checked, the temporary collection
/// and the target in X twice -- three times when the target exists and is
/// replaced -- and two write rounds. The macOS arm64 build reads one more
/// global IS: a time-based plan yield that its Linux build does not make
/// (with `internalQueryExecYieldPeriodMS` off, macOS reads six too; RM-185).
/// A replica set's primary checks with four of the global IS instead, each
/// under the transition lock, and takes the transition lock alone once
/// more for each X round after the first (mongod 8.2.11, one-member
/// replica set with that period off, measured 2026-11-18: `{w: 10}` and
/// global `{r: 5, w: 4}`, `{w: 12}` and `{r: 5, w: 5}` replacing; RM-357).
/// `$merge` writes a round per document, which is not known before the
/// pipeline runs: it takes them as it writes (`write_rounds`).
fn out_rounds(
    doc: &bson::Document,
    db: &str,
    source: Option<&str>,
    facts: &dyn Facts,
) -> Option<Vec<Vec<(Resource, Mode)>>> {
    use Mode::*;
    let stages = doc.get_array("pipeline").ok()?;
    let last = stages.last()?.as_document()?;
    let (out_db, target) = match last.get("$out")? {
        bson::Bson::String(t) => (db.to_string(), t.clone()),
        bson::Bson::Document(d) => (
            d.get_str("db").unwrap_or(db).to_string(),
            d.get_str("coll").ok()?.to_string(),
        ),
        _ => return None,
    };
    let src = source?;
    let target_res = Resource::Collection(format!("{out_db}.{target}"));
    let write = |mode: Mode| {
        vec![
            (Resource::ReplicationStateTransition, Ix),
            (Resource::Global, Ix),
            (Resource::Database(out_db.clone()), Ix),
            (target_res.clone(), mode),
        ]
    };
    let mut rounds = vec![vec![
        (Resource::ReplicationStateTransition, Ix),
        (Resource::Global, Is),
        (Resource::Database(db.to_string()), Is),
        (Resource::Collection(format!("{db}.{src}")), Is),
    ]];
    let replica_set = facts.replica_set();
    // No cursor stage reads a source that is not there (measured 8.2.11,
    // 2027-01-02).
    let there = usize::from(facts.exists(src));
    if replica_set {
        rounds.extend((0..3 + there).map(|_| {
            vec![
                (Resource::ReplicationStateTransition, Ix),
                (Resource::Global, Is),
            ]
        }));
    } else {
        rounds.extend((0..5 + there).map(|_| vec![(Resource::Global, Is)]));
    }
    let replaced = out_db == db && facts.exists(&target);
    for i in 0..if replaced { 3 } else { 2 } {
        if replica_set && i > 0 {
            rounds.push(vec![(Resource::ReplicationStateTransition, Ix)]);
        }
        rounds.push(write(X));
    }
    // The round its insert takes is taken as it writes (`write_rounds`).
    rounds.push(write(Ix));
    Some(rounds)
}

/// Whether `owner` holds the global lock in any mode.
fn holds_global(inner: &Inner, owner: Owner) -> bool {
    inner
        .heads
        .get(&Resource::Global)
        .is_some_and(|h| h.holds(owner))
}

thread_local! {
    /// The running operation's execution admissions (mongod's
    /// `ExecutionAdmissionContext`), which its tickets are counted in.
    static EXEC_ADMISSION: std::cell::RefCell<Option<std::sync::Arc<crate::admission::AdmissionContext>>> =
        const { std::cell::RefCell::new(None) };
    /// Whether a ticket of this thread's operation is kept where it would be
    /// returned (see `LockManager::count_yield`).
    static KEEPS_TICKET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The owners whose execution tickets this thread's operation took,
    /// by lock manager (see `LockManager::rides`).
    static TICKETED: std::cell::RefCell<Vec<(usize, Owner)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Why the last ticket wait failed, when it was not the deadline.
    static TICKET_ERROR: std::cell::RefCell<Option<crate::CommandError>> =
        const { std::cell::RefCell::new(None) };
}

const LOCK_TIMEOUT: i32 = 24;

/// The error that ended this thread's last ticket wait, when it was not
/// the deadline (a kill's 11601, a full queue's 433, a transaction's
/// LockTimeout): what a failed [`LockManager::acquire`] answers instead of
/// 50.
pub fn take_ticket_error() -> Option<crate::CommandError> {
    TICKET_ERROR.with(|t| t.borrow_mut().take())
}

/// Returns a transaction's execution ticket when its statement ends, the
/// transaction keeping its locks.
pub struct TicketStash {
    lm: std::sync::Arc<LockManager>,
    owner: Owner,
}

impl TicketStash {
    pub fn new(lm: std::sync::Arc<LockManager>, owner: Owner) -> Self {
        TicketStash { lm, owner }
    }
}

impl Drop for TicketStash {
    fn drop(&mut self) {
        self.lm.release_ticket(self.owner);
    }
}

/// The running operation's execution admissions, when a command runs on
/// this thread.
pub fn execution_admission() -> Option<std::sync::Arc<crate::admission::AdmissionContext>> {
    EXEC_ADMISSION.with(|c| c.borrow().clone())
}

/// Makes `ctx` the running operation's execution admissions until dropped.
pub struct AdmissionScope(Option<std::sync::Arc<crate::admission::AdmissionContext>>);

/// Count the tickets this thread's operation takes in `ctx`.
pub fn admission_scope(ctx: std::sync::Arc<crate::admission::AdmissionContext>) -> AdmissionScope {
    AdmissionScope(EXEC_ADMISSION.with(|c| c.replace(Some(ctx))))
}

impl Drop for AdmissionScope {
    fn drop(&mut self) {
        let previous = self.0.take();
        EXEC_ADMISSION.with(|c| *c.borrow_mut() = previous);
    }
}

/// Admit the running operation to execution at exempt priority until the
/// scope drops.
pub(crate) fn exempt_admission() -> Option<crate::admission::ScopedPriority> {
    let ctx = EXEC_ADMISSION.with(|c| c.borrow().clone())?;
    Some(ctx.scoped_priority(crate::admission::Priority::Exempt))
}

/// Run `wait` with the running statement's execution ticket returned, and
/// take one again after: what mongod's `getMore` does while it waits for
/// data to arrive, its locks and ticket let go. A ticket that cannot be had again
/// (a kill, a spent budget) leaves the statement without one, which its own
/// interrupt checks then end.
pub fn without_ticket<R>(wait: impl FnOnce() -> R) -> R {
    let held = CURRENT
        .with(|c| c.borrow().clone())
        .zip(STATEMENT_OWNER.with(std::cell::Cell::get));
    let Some((lm, owner)) = held else {
        return wait();
    };
    let mode = match lm
        .tickets
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&owner)
    {
        Some((_, true)) => Mode::Is,
        Some((_, false)) => Mode::Ix,
        None => return wait(),
    };
    lm.drop_ticket(owner);
    let out = wait();
    if lm.retake_ticket(owner, mode).is_err() {
        take_ticket_error();
    }
    out
}

thread_local! {
    /// Whether the operation this thread runs has been granted the global
    /// lock, in any mode: mongod's `Locker::wasGlobalLockTaken`.
    static TOOK_GLOBAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether it has been granted the global lock in IX or X: mongod's
    /// `GlobalLockAcquisitionTracker::getGlobalWriteLocked` (RM-357).
    static GLOBAL_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn note_taken(resource: &Resource, mode: Mode) {
    if matches!(resource, Resource::Global) {
        TOOK_GLOBAL.with(|t| t.set(true));
        if matches!(mode, Mode::Ix | Mode::X) {
            GLOBAL_WRITE.with(|t| t.set(true));
        }
    }
}

thread_local! {
    /// The flow control tickets the operation running on this thread has
    /// taken: mongod's per-operation `flowControl.acquireCount` (RM-357).
    static FLOW_CONTROL: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// Whether `owner`'s request for `mode` on `resource` takes a flow control
/// ticket, as mongod's `Locker::getFlowControlTicket` decides: the global
/// lock in IX, by an owner not holding it already (a nested acquisition
/// takes none), outside a multi-document transaction (whose one ticket its
/// first statement counts: `note_transaction_begun`). This server is always a replica set's primary, and
/// mongod's flow control is on there by default. Its lag is a single
/// member's, never past the threshold, so a ticket is always free: each
/// one is counted and none is waited for.
fn takes_flow_control_ticket(inner: &Inner, owner: Owner, resource: &Resource, mode: Mode) -> bool {
    matches!(resource, Resource::Global)
        && mode == Mode::Ix
        && matches!(owner, Owner::Statement(_))
        && !inner.heads.get(resource).is_some_and(|h| h.holds(owner))
}

/// Keeps the flow control tickets of the operation on this thread as they
/// stand until dropped: a nested read the operation makes for its session
/// (`refresh_session_reads`) takes tickets of its own, which mongod's
/// transaction does not count among its own (RM-355, measured 8.2.11: the
/// nested `find` of a first statement prints `flowControl: 1` itself, and
/// the transaction's commit counts 2 whatever the nested read took).
pub(crate) struct FlowControlKept(i64);

pub(crate) fn keep_flow_control() -> FlowControlKept {
    FlowControlKept(flow_control_tickets())
}

impl Drop for FlowControlKept {
    fn drop(&mut self) {
        FLOW_CONTROL.with(|n| n.set(self.0));
    }
}

fn note_flow_control_ticket() {
    if UNCOUNTED.with(std::cell::Cell::get) {
        return;
    }
    FLOW_CONTROL.with(|n| n.set(n.get() + 1));
}

thread_local! {
    /// Set while this thread takes locks that mongod takes on another
    /// thread's locker: an index build's, whose own line counts them
    /// ([`crate::index_build_locker`]), not the command's.
    static UNCOUNTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// One grant of the index build thread's locker, counted in the server's
/// statistics (`serverStatus.locks`), which count every thread's.
pub(crate) fn note_server_grant(kind: &'static str, mode: Mode) {
    let Some(lm) = CURRENT.with(|c| c.borrow().clone()) else {
        return;
    };
    let mut inner = lm.inner.lock().unwrap_or_else(|e| e.into_inner());
    let s = inner.stats.entry(kind).or_default();
    *s.acquire_count.entry(mode).or_default() += 1;
}

/// Keeps the locks taken while it lives out of the running operation's
/// statistics, which are the operation's own.
pub(crate) struct Uncounted(bool);

impl Uncounted {
    pub(crate) fn new() -> Self {
        Uncounted(UNCOUNTED.with(|u| u.replace(true)))
    }
}

impl Drop for Uncounted {
    fn drop(&mut self) {
        UNCOUNTED.with(|u| u.set(self.0));
    }
}

/// The flow control tickets the operation running on this thread has taken
/// so far: what mongod prints as `flowControl: {acquireCount: n}` on a
/// write's line and entry (measured 8.2.11: an insert's 1, one more for
/// each write round it takes apart -- 3 for an insert that creates its
/// collection, one per statement of an `update`).
pub fn flow_control_tickets() -> i64 {
    FLOW_CONTROL.with(std::cell::Cell::get)
}

thread_local! {
    /// The locks the operation running on this thread has taken, by
    /// resource kind and mode, and how many of them waited: mongod's
    /// per-operation `lockStats`, which its `Slow query` line and profile
    /// entry print as `locks` (RM-023).
    static OP_LOCKS: std::cell::RefCell<Vec<(&'static str, Mode, u64, u64)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn note_operation_lock(kind: &'static str, mode: Mode, waited: bool) {
    if UNCOUNTED.with(std::cell::Cell::get) {
        return;
    }
    OP_LOCKS.with(|l| {
        let mut l = l.borrow_mut();
        match l.iter_mut().find(|(k, m, _, _)| *k == kind && *m == mode) {
            Some(row) => {
                row.2 += 1;
                row.3 += u64::from(waited);
            }
            None => l.push((kind, mode, 1, u64::from(waited))),
        }
    });
}

/// What an operation has counted of its locks and flow control tickets,
/// kept by a multi-document transaction between its statements: mongod's
/// statements of a transaction run on its stashed locker, whose statistics
/// add up from its first statement (RM-715).
#[derive(Clone, Debug, Default)]
pub struct OperationLockStats {
    rows: Vec<(&'static str, Mode, u64, u64)>,
    flow_control: i64,
}

impl OperationLockStats {
    /// The locks, as an operation's `lockStats` shows them: `pending`, the
    /// one it waits for, is counted as it is asked for.
    pub fn locks(&self, pending: Option<(&'static str, Mode)>) -> bson::Document {
        let mut rows = self.rows.clone();
        if let Some((kind, mode)) = pending {
            match rows.iter_mut().find(|r| r.0 == kind && r.1 == mode) {
                Some(row) => {
                    row.2 += 1;
                    row.3 += 1;
                }
                None => rows.push((kind, mode, 1, 1)),
            }
        }
        render_locks(rows)
    }

    /// The flow control tickets taken.
    pub fn flow_control(&self) -> i64 {
        self.flow_control
    }
}

/// What the operation running on this thread has counted so far.
pub fn operation_lock_stats() -> OperationLockStats {
    OperationLockStats {
        rows: OP_LOCKS.with(|l| l.borrow().clone()),
        flow_control: flow_control_tickets(),
    }
}

/// The operation running on this thread goes on from `stats`: a
/// transaction's statement counts on from its transaction's earlier ones.
pub fn resume_operation_lock_stats(stats: &OperationLockStats) {
    OP_LOCKS.with(|l| *l.borrow_mut() = stats.rows.clone());
    FLOW_CONTROL.with(|n| n.set(stats.flow_control));
}

/// A transaction's command resumes from `stats`, as
/// `resume_operation_lock_stats`, and its profile entries count from them.
pub fn resume_transaction_lock_stats(stats: &OperationLockStats) {
    resume_operation_lock_stats(stats);
    begin_txn_command();
}

pub(crate) type LockRows = Vec<(&'static str, Mode, u64, u64)>;

thread_local! {
    /// A multi-document transaction's command on this thread: its
    /// transaction's counts when it began, and when its last statement's
    /// profile entry was taken. mongod's profiler reports a statement of a
    /// transaction by the counts its stashed locker gained meanwhile.
    static TXN_BASELINE: std::cell::RefCell<Option<(LockRows, LockRows)>> =
        const { std::cell::RefCell::new(None) };
}

fn begin_txn_command() {
    let rows = OP_LOCKS.with(|l| l.borrow().clone());
    TXN_BASELINE.with(|b| *b.borrow_mut() = Some((rows.clone(), rows)));
}

/// Whether the command on this thread is a statement of a multi-document
/// transaction (one whose locks the transaction keeps).
pub fn in_transaction_command() -> bool {
    TXN_BASELINE.with(|b| b.borrow().is_some())
}

fn rows_since(base: &LockRows, keep: impl Fn(&str) -> bool) -> LockRows {
    OP_LOCKS.with(|l| {
        l.borrow()
            .iter()
            .filter(|r| keep(r.0))
            .filter_map(|&(k, m, n, w)| {
                let (bn, bw) = base
                    .iter()
                    .find(|r| r.0 == k && r.1 == m)
                    .map_or((0, 0), |r| (r.2, r.3));
                (n > bn).then_some((k, m, n - bn, w.saturating_sub(bw)))
            })
            .collect()
    })
}

/// The locks the operation on this thread has taken so far, as a base a
/// statement's own locks are counted from ([`operation_locks_since`]).
#[derive(Clone, Default)]
pub struct OperationLockBase(LockRows);

/// The operation's locks as they stand: where a statement starts.
pub fn operation_lock_base() -> OperationLockBase {
    OperationLockBase(OP_LOCKS.with(|l| l.borrow().clone()))
}

thread_local! {
    /// The operation's locks before an `update` or `delete` took its first
    /// statement's round ([`Guard::statement`]).
    static FIRST_STATEMENT_BASE: std::cell::RefCell<Option<LockRows>> =
        const { std::cell::RefCell::new(None) };
}

/// Where an `update` or `delete` command's first statement starts: before
/// the round its lock guard took for it, or the locks as they stand.
pub fn first_statement_lock_base() -> OperationLockBase {
    FIRST_STATEMENT_BASE
        .with(|b| b.borrow_mut().take())
        .map_or_else(operation_lock_base, OperationLockBase)
}

/// What the operation took since `base`, rendered as `locks`: an update
/// or delete statement's profile entry, which counts its own statement's
/// locks and none of its command's before it (measured 8.2.11 2026-12-06,
/// RM-1083: each statement of a retryable three-statement update counts
/// `ReplicationStateTransition: {w: 2}` and the global, database and
/// collection IX twice when it matched, once when it did not; the
/// command's transition lock at its session's checkout, and the earlier
/// statements' rounds and profile writes, in none of them).
pub fn operation_locks_since(base: &OperationLockBase) -> bson::Document {
    render_locks(rows_since(&base.0, |_| true))
}

/// A transaction command's profile entry's `locks`: what its transaction
/// took since the command began, the transaction's own locks for its first
/// (measured 8.2.11 2026-11-28, RM-357: a transaction's first `insert`
/// counts `MultiDocumentTransactionsBarrier`, `ReplicationStateTransition`
/// and the global, database and collection IX; a second `insert` of the
/// same collection `{}`, of another `Collection: {w: 1}`). `None` outside
/// a transaction.
pub fn transaction_command_locks() -> Option<bson::Document> {
    TXN_BASELINE.with(|b| {
        b.borrow()
            .as_ref()
            .map(|(command, _)| render_locks(rows_since(command, |_| true)))
    })
}

/// A transaction's update or delete statement's profile entry's `locks`:
/// the database and collection locks its transaction took since the
/// command's previous statement (or its start). mongod takes the
/// transaction's barrier, transition and global locks at the command, and
/// a statement re-uses what its transaction holds (measured 8.2.11
/// 2026-11-28, RM-357: a transaction's first `update`'s statement counts
/// `Database: {w: 1}, Collection: {w: 1}`; one after a `find` of its
/// collection `{}`). `None` outside a transaction.
pub fn transaction_statement_locks() -> Option<bson::Document> {
    TXN_BASELINE.with(|b| {
        let mut b = b.borrow_mut();
        let (_, statement) = b.as_mut()?;
        let rows = rows_since(statement, |k| {
            !matches!(
                k,
                "MultiDocumentTransactionsBarrier" | "ReplicationStateTransition" | "Global"
            )
        });
        *statement = OP_LOCKS.with(|l| l.borrow().clone());
        Some(render_locks(rows))
    })
}

/// A transaction's next statement's entry counts from here: mongod's
/// profiler writes a statement's entry after its line, and that write's
/// locks are the line's of the statements after it, not the entry's.
pub fn rebase_transaction_statement() {
    TXN_BASELINE.with(|b| {
        if let Some((_, statement)) = b.borrow_mut().as_mut() {
            *statement = OP_LOCKS.with(|l| l.borrow().clone());
        }
    });
}

/// What a multi-document transaction's first statement counts beside its
/// own locks: the `MultiDocumentTransactionsBarrier` in IX, the
/// replication state transition lock in IX three times, and one flow
/// control ticket (measured 8.2.11, 2026-11-27, RM-715: a transaction's
/// first `update` counts `MultiDocumentTransactionsBarrier: {w: 1}`,
/// `ReplicationStateTransition: {w: 3}` and `flowControl: {acquireCount:
/// 1}`, and its later statements none of them again).
///
/// The command's own transition lock is taken once by its operation: when the
/// statement first read its session's history (`refresh_session_reads`), the
/// nested `find` ran on the same operation and took it, so the statement
/// counts two more, not three (measured 8.2.11, 2026-12-11: a first
/// statement of a new session's transaction counts transition `w` 6, the
/// nested `find`'s line 4).
///
/// Each of those grants is a `Locker::lock`, which checks for interrupt as
/// it succeeds (`locker.cpp` `_lockBegin`): the first statement counts them
/// among its `numInterruptChecks` (RM-355, measured 8.2.11 2026-12-11: five
/// more than the same statement counts after its transaction's first).
pub fn note_transaction_begun() -> Result<(), MaxTimeMsExpired> {
    begin_txn_command();
    note_operation_lock("MultiDocumentTransactionsBarrier", Mode::Ix, false);
    secantus_core::deadline::check_for_interrupt()?;
    let own_command_took_it = COMMAND_TRANSITION_TAKEN.with(std::cell::Cell::get);
    for _ in 0..(if own_command_took_it { 2 } else { 3 }) {
        note_operation_lock("ReplicationStateTransition", Mode::Ix, false);
        secantus_core::deadline::check_for_interrupt()?;
    }
    note_flow_control_ticket();
    Ok(())
}

/// A transaction's `findAndModify` that updates (not removes) takes the
/// database lock again inside its collection acquisition, `performUpdate`'s
/// `AutoGetDb`: the collection's `GlobalLock`, global and database locks are
/// held by then, so this is no re-use of the unit of work's pending locks but
/// a nested request, a grant (and a check) of the barrier, the transition
/// lock, the global lock and the database (RM-355, measured 8.2.11
/// 2026-12-11: `MultiDocumentTransactionsBarrier`, `Global` and `Database`
/// `w` 1 and `ReplicationStateTransition` `w` 1 more than an update's, in
/// every statement of the transaction; `write_ops_exec.cpp`).
pub fn note_nested_db_lock(db: &str) -> Result<(), MaxTimeMsExpired> {
    let _ = db;
    for (kind, mode) in [
        ("MultiDocumentTransactionsBarrier", Mode::Ix),
        ("ReplicationStateTransition", Mode::Ix),
        ("Global", Mode::Ix),
        ("Database", Mode::Ix),
    ] {
        note_operation_lock(kind, mode, false);
        secantus_core::deadline::check_for_interrupt()?;
    }
    Ok(())
}

/// A `createIndexes` of a collection that is not there, in a transaction,
/// creates it with `createCollection`'s helper, whose locks are not the
/// statement's own: a second set of the barrier, transition, global and
/// database grants and the new collection's (RM-355, measured 8.2.11
/// 2026-12-11 as `serverStatus.locks` deltas: `MultiDocumentTransactions
/// Barrier`, `Global` and `Database` `w` 1, `ReplicationStateTransition`
/// `w` 1 and `Collection` `w` 1 beyond a `create` statement's, and 5 more
/// interrupt checks, as many as grants).
pub fn note_nested_collection_create_lock(db: &str) -> Result<(), MaxTimeMsExpired> {
    note_nested_db_lock(db)?;
    note_operation_lock("Collection", Mode::Ix, false);
    secantus_core::deadline::check_for_interrupt()
}

thread_local! {
    /// The collections the running transaction statement's transaction has
    /// locked so far, which a later statement of it locks again without a
    /// grant (`Locker::_lockBegin` finds the lock held).
    static HELD_COLLECTIONS: std::cell::RefCell<Option<std::collections::HashSet<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// A transaction statement starts on this thread, the transaction having
/// locked `held` (`db.coll` names) in its earlier statements.
pub fn begin_held_collections(held: std::collections::HashSet<String>) {
    HELD_COLLECTIONS.with(|h| *h.borrow_mut() = Some(held));
}

/// The statement ends: what its transaction has locked now, `primary`
/// (the collection the statement itself named) included.
pub fn end_held_collections(primary: Option<String>) -> std::collections::HashSet<String> {
    let mut held = HELD_COLLECTIONS
        .with(|h| h.borrow_mut().take())
        .unwrap_or_default();
    held.extend(primary);
    held
}

/// A transaction's read of a second collection (a slot-based `$lookup`'s
/// foreign one) locks it in IS beside the first: a grant, and the check it
/// makes (RM-355). One the transaction locked in an earlier statement is
/// held still, and takes neither (measured 8.2.11, 2026-12-11).
pub fn note_secondary_collection_lock(db: &str, from: &str) -> Result<(), crate::CommandError> {
    let ns = format!("{db}.{from}");
    let held = HELD_COLLECTIONS.with(|h| {
        h.borrow_mut()
            .as_mut()
            .is_some_and(|set| !set.insert(ns.clone()))
    });
    if held {
        return Ok(());
    }
    note_operation_lock("Collection", Mode::Is, false);
    secantus_core::deadline::check_for_interrupt()?;
    Ok(())
}

/// The check a transaction statement's line counts whose operation took no
/// global lock of its own (RM-355).
pub fn note_statement_finished() {
    secantus_core::deadline::count_check();
}

/// A transaction's later statement runs on the transaction's stashed
/// locker, which keeps every lock the transaction took: the global,
/// database and collection locks the statement asks for again are the
/// unit of work's own, re-used without a grant or a check
/// (`Locker::_lockBegin`, `unlockPending`). The replication state
/// transition lock is not one of them: each of the statement's two
/// `GlobalLock`s takes it afresh, a grant in `serverStatus.locks` and a
/// check (RM-355, measured 8.2.11 2026-12-11: an insert after the first
/// counts 4 checks and `ReplicationStateTransition: {w: 2}`).
pub fn note_restored_statement() -> Result<(), MaxTimeMsExpired> {
    for _ in 0..2 {
        secantus_core::deadline::check_for_interrupt()?;
    }
    Ok(())
}

/// What `commitTransaction` takes before it commits, as mongod 8.2.11
/// does (RM-355; each grant below is a `Locker::_lockBegin` that checks for
/// interrupt, traced with a debugger on `_lockBegin` and
/// `checkForInterruptNoAssert`, 2026-12-11):
///
/// - the command's own `ReplicationStateTransitionLockGuard`
///   (`handleRequest`), and the session's checkout, which checks once;
/// - the transaction's resources unstashed: its flow control ticket and an
///   execution admission (`unstashTransactionResources`, exempt priority),
///   and no lock grant, the transaction's own being re-used;
/// - `beginOrContinue`'s `ReplicationStateTransitionLockGuard`.
///
/// `stats` are the locks the transaction's statements counted, which the
/// commit's line prints on from.
pub fn commit_begin(
    lm: &std::sync::Arc<LockManager>,
    owner: Option<Owner>,
    stats: Option<&OperationLockStats>,
) -> Result<(), MaxTimeMsExpired> {
    COMMITTING.with(|c| c.set(true));
    // The two guards lock on the operation's own locker, before the
    // transaction's replaces it: the server counts them and the line's
    // `locks` do not.
    let guard = lm.statement_owner();
    let taken = lm
        .acquire(guard, &Resource::ReplicationStateTransition, Mode::Ix)
        .and_then(|()| secantus_core::deadline::check_for_interrupt())
        .and_then(|()| lm.acquire(guard, &Resource::ReplicationStateTransition, Mode::Ix));
    lm.release(guard);
    taken?;
    if let Some(stats) = stats {
        resume_operation_lock_stats(stats);
    }
    note_flow_control_ticket();
    if let Some(owner) = owner {
        lm.take_global_ticket(owner, &Resource::Global, Mode::Ix)?;
    }
    Ok(())
}

/// The wait of `waitForReadConcern` for a read carrying
/// `readConcern.afterClusterTime`: the oplog's earlier writes must be
/// visible (`waitForAllEarlierOplogWritesToBeVisible`), under a
/// `GlobalLock` in IS, which on a primary takes the transition lock first,
/// and an execution ticket of its own, let go before the read takes its
/// locks (RM-355, traced on mongod 8.2.11: two grants, a check for each,
/// and one for the wait; 7 checks and 3 admissions on a `find`'s line).
pub fn wait_for_visible_oplog(lm: &std::sync::Arc<LockManager>) -> Result<(), MaxTimeMsExpired> {
    let owner = lm.statement_owner();
    let taken = acquire_chain(
        lm,
        owner,
        &[
            (Resource::ReplicationStateTransition, Mode::Ix),
            (Resource::Global, Mode::Is),
        ],
    )
    .and_then(|()| secantus_core::deadline::check_for_interrupt());
    lm.release(owner);
    taken
}

/// What `commitTransaction` takes once its storage transaction commits.
/// A transaction that wrote wrote its session's row under the
/// transaction's own global, barrier and transition locks, taking only the
/// row's database and collection (`updateSessionEntry`'s
/// `acquireCollection`). One that only read writes a no-op to the oplog,
/// on a locker of its own: the barrier, the transition lock and the global
/// lock in IX, and so its own ticket (`performNoopWrite`).
pub fn commit_wrote(lm: &std::sync::Arc<LockManager>, wrote: bool) -> Result<(), MaxTimeMsExpired> {
    let owner = lm.statement_owner();
    let chain: Vec<(Resource, Mode)> = if wrote {
        vec![
            (Resource::Database("config".to_string()), Mode::Ix),
            (
                Resource::Collection("config.transactions".to_string()),
                Mode::Ix,
            ),
        ]
    } else {
        vec![
            (Resource::MdtBarrier, Mode::Ix),
            (Resource::ReplicationStateTransition, Mode::Ix),
            (Resource::Global, Mode::Ix),
        ]
    };
    let taken = acquire_chain(lm, owner, &chain);
    lm.release(owner);
    taken
}

/// The locks mongod's profiler takes to write a write statement's own
/// profile entry, which it does on the statement's command's locker, after
/// the statement's line: the global, database and `system.profile` IX and
/// the profile collection's `Metadata` X (`profile()` in `introspect.cpp`;
/// measured 8.2.11, RM-357: an update's line counts one `Metadata: {W: 1}`
/// and one more global, database and collection IX per profiled statement,
/// with no transition lock and no flow control ticket).
pub fn note_statement_profile_write() {
    for (kind, mode) in [
        ("Global", Mode::Ix),
        ("Database", Mode::Ix),
        ("Collection", Mode::Ix),
        ("Metadata", Mode::X),
    ] {
        note_operation_lock(kind, mode, false);
    }
}

/// A write to a capped collection that inserts a record or removes one (an
/// update that changes a document's size does both) takes the collection's
/// `Metadata` lock exclusively (mongod 8.2.11, measured 2026-12-10: an
/// insert, a remove, an upsert that inserts and an update that grows its
/// document each count one `Metadata: {W: 1}` and one interrupt check more;
/// an update in place and a write that finds nothing count none).
pub fn note_capped_record_lock() -> Result<(), MaxTimeMsExpired> {
    note_operation_lock("Metadata", Mode::X, false);
    secantus_core::deadline::check_for_interrupt()
}

/// mongod's `ResourceType` order, which `serverStatus.locks` and an
/// operation's `locks` keep.
const KIND_ORDER: [&str; 8] = [
    "MultiDocumentTransactionsBarrier",
    "ReplicationStateTransition",
    "Global",
    "Database",
    "Collection",
    "Metadata",
    "Mutex",
    "oplog",
];

/// The locks the operation running on this thread has taken so far, as
/// mongod prints an operation's `locks`: per resource kind, in its order,
/// `acquireCount` by mode (`r`, `w`, `R`, `W`), and `acquireWaitCount` for
/// the modes that waited. `extra_global_is`: the global IS mongod takes
/// after the line, to read the operation's storage statistics, which its
/// profile entry counts.
pub fn operation_locks(extra_global_is: bool) -> bson::Document {
    let mut rows = OP_LOCKS.with(|l| l.borrow().clone());
    if extra_global_is {
        match rows
            .iter_mut()
            .find(|(k, m, _, _)| *k == "Global" && *m == Mode::Is)
        {
            Some(row) => row.2 += 1,
            None => rows.push(("Global", Mode::Is, 1, 0)),
        }
    }
    render_locks(rows)
}

pub(crate) fn render_locks(rows: LockRows) -> bson::Document {
    let mut kinds: Vec<&'static str> = rows.iter().map(|r| r.0).collect();
    kinds.sort_by_key(|k| {
        KIND_ORDER
            .iter()
            .position(|o| o == k)
            .unwrap_or(KIND_ORDER.len())
    });
    kinds.dedup();
    let mut out = bson::Document::new();
    for kind in kinds {
        let mut modes: Vec<&(&'static str, Mode, u64, u64)> =
            rows.iter().filter(|r| r.0 == kind).collect();
        modes.sort_by_key(|r| r.1);
        let mut acquire = bson::Document::new();
        let mut waits = bson::Document::new();
        for (_, mode, n, waited) in modes {
            acquire.insert(mode.letter(), *n as i64);
            if *waited > 0 {
                waits.insert(mode.letter(), *waited as i64);
            }
        }
        let mut stats = bson::doc! { "acquireCount": acquire };
        if !waits.is_empty() {
            stats.insert("acquireWaitCount", waits);
        }
        out.insert(kind, stats);
    }
    out
}

thread_local! {
    /// The operation on this thread has taken its command's replication
    /// state transition lock already, for a nested read of its session's
    /// history.
    static COMMAND_TRANSITION_TAKEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The command on this thread is a `commitTransaction` that takes
    /// mongod's commit locks ([`commit_begin`]).
    static COMMITTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the command on this thread commits a transaction, taking the
/// locks of mongod's `commitTransaction` (RM-355).
pub fn committing() -> bool {
    COMMITTING.with(std::cell::Cell::get)
}

/// A transaction's first statement read its session's history on its own
/// operation, whose command-level transition lock the nested `find` took.
pub fn note_command_transition_taken() {
    COMMAND_TRANSITION_TAKEN.with(|t| t.set(true));
}

/// An operation starts on this thread: it has taken no global lock yet.
pub fn begin_operation() {
    COMMAND_TRANSITION_TAKEN.with(|t| t.set(false));
    COMMITTING.with(|t| t.set(false));
    secantus_core::deadline::begin_operation();
    crate::explain::begin_operation();
    TOOK_GLOBAL.with(|t| t.set(false));
    GLOBAL_WRITE.with(|t| t.set(false));
    TICKETED.with(|t| t.borrow_mut().clear());
    TICKET_ERROR.with(|t| *t.borrow_mut() = None);
    OP_LOCKS.with(|l| l.borrow_mut().clear());
    FLOW_CONTROL.with(|n| n.set(0));
    TXN_BASELINE.with(|b| *b.borrow_mut() = None);
}

/// Whether the operation this thread runs has taken the global lock.
pub fn took_global() -> bool {
    TOOK_GLOBAL.with(std::cell::Cell::get)
}

/// Whether the operation this thread runs has taken the global lock in a
/// write mode (IX or X), which is what makes mongod's entry point move a
/// write's unchanged last op to the system's before its write concern
/// waits (RM-357).
pub fn global_write_locked() -> bool {
    GLOBAL_WRITE.with(std::cell::Cell::get)
}

/// The global lock in IS that mongod takes to read an operation's storage
/// statistics for its `Slow query` line (`CurOp::completeAndLogOperation`),
/// for an operation that took the global lock: taken and let go, one more
/// global IS in `serverStatus.locks` per line (measured 8.2.11, 2026-10-24;
/// RM-299).
pub fn log_lock(lm: &LockManager) {
    let owner = lm.statement_owner();
    // Refused only by a spent deadline behind a conflicting holder; mongod
    // likewise gives up on this lock (after 500 ms) and writes the line
    // without the statistics, so there is nothing to report.
    // A statement of a transaction does not count it among the locks the
    // transaction keeps (measured 8.2.11 2026-11-27, RM-715: a second
    // `update`'s line counts no global IS for the first's); outside one,
    // the command's line counts its statements' (RM-357).
    let counted = IN_TXN_STATEMENT
        .with(std::cell::Cell::get)
        .then(operation_lock_stats);
    // The ticket it takes is not the statement's own admission either: a
    // first statement of a transaction counts the history read's three and
    // its own, 4 (mongod 8.2.11, measured 2026-12-11), not a fifth for the
    // line's read, which a later statement's line takes none for.
    let _unadmitted = in_transaction_command().then(|| admission_scope(Default::default()));
    // A read on a transaction's operation takes the barrier in IS beside
    // the global lock (`GlobalLock::GlobalLock`): the nested `find` of a
    // transaction's first statement reads its line's statistics so, a
    // barrier `r` 1 and a global `r` 1 of its operation (RM-355, measured
    // 8.2.11 2026-12-11).
    let barrier = NESTED_IN_TXN
        .with(std::cell::Cell::get)
        .then(|| lm.acquire(owner, &Resource::MdtBarrier, Mode::Is));
    if barrier.is_none_or(|taken| taken.is_ok()) {
        // Refused only by a spent deadline (above).
        let _ = lm.acquire(owner, &Resource::Global, Mode::Is);
    }
    lm.release(owner);
    drop(_unadmitted);
    if let Some(counted) = counted {
        resume_operation_lock_stats(&counted);
    }
}

thread_local! {
    static IN_TXN_STATEMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static NESTED_IN_TXN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The command this thread runs reads on behalf of a transaction's
/// operation until dropped: its lines' statistics reads take the
/// transaction barrier too (`log_lock`).
pub struct NestedInTxnScope(bool);

pub fn nested_in_txn(in_txn: bool) -> NestedInTxnScope {
    NestedInTxnScope(NESTED_IN_TXN.with(|f| f.replace(in_txn)))
}

impl Drop for NestedInTxnScope {
    fn drop(&mut self) {
        let previous = self.0;
        NESTED_IN_TXN.with(|f| f.set(previous));
    }
}

/// A statement of a multi-document transaction runs on this thread until
/// dropped: its lines' global IS is not counted (`log_lock`).
pub struct TxnStatementScope(bool);

pub fn txn_statement() -> TxnStatementScope {
    TxnStatementScope(IN_TXN_STATEMENT.with(|f| f.replace(true)))
}

impl Drop for TxnStatementScope {
    fn drop(&mut self) {
        let previous = self.0;
        IN_TXN_STATEMENT.with(|f| f.set(previous));
    }
}

thread_local! {
    /// The lock manager of the statement this thread is running, for the
    /// writes a statement makes partway through (`$merge`'s, a round per
    /// document), which the rounds taken before it runs cannot know.
    static CURRENT: std::cell::RefCell<Option<std::sync::Arc<LockManager>>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes `lm` the running statement's lock manager until dropped.
pub struct CurrentScope(Option<std::sync::Arc<LockManager>>);

/// Enter a statement: [`write_rounds`] takes its locks from `lm`.
pub fn enter(lm: Option<&std::sync::Arc<LockManager>>) -> CurrentScope {
    secantus_core::deadline::set_unticketed(Some(|wait| without_ticket(wait)));
    CurrentScope(CURRENT.with(|c| c.replace(lm.cloned())))
}

impl Drop for CurrentScope {
    fn drop(&mut self) {
        let previous = self.0.take();
        CURRENT.with(|c| *c.borrow_mut() = previous);
    }
}

/// `n` global IS from the running statement's lock manager, each taken and
/// let go: what `listDatabases` takes reading each database's size.
pub fn global_reads(n: usize) {
    let Some(lm) = CURRENT.with(|c| c.borrow().clone()) else {
        return;
    };
    for _ in 0..n {
        let owner = lm.statement_owner();
        if lm.acquire(owner, &Resource::Global, Mode::Is).is_err() {
            return;
        }
        lm.release(owner);
    }
}

thread_local! {
    /// The reads made take no lock and let none go ([`untaken`]).
    static UNTAKEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `read`, a read mongod does not make, for what it examines: it takes
/// no global lock and keeps the statement's ticket.
pub(crate) fn untaken<R>(read: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            UNTAKEN.with(|u| u.set(self.0));
        }
    }
    let _restore = Restore(UNTAKEN.with(|u| u.replace(true)));
    read()
}

/// One global IS from the running statement's lock manager, taken and let
/// go: what mongod's aggregation cursor stage takes for each buffer it
/// fills (`DocumentSourceCursor::loadBatch`, RM-360). Refused -- killed,
/// out of time, or no ticket -- the read fails as mongod's does.
pub fn global_read() -> Result<(), crate::CommandError> {
    // A transaction's statement holds its global lock to the end: the
    // acquisition is recursive, no grant and no check (`Locker::_lockBegin`,
    // measured 8.2.11, 2026-12-11).
    if in_transaction_command() || UNTAKEN.with(std::cell::Cell::get) {
        return Ok(());
    }
    let Some(lm) = CURRENT.with(|c| c.borrow().clone()) else {
        return Ok(());
    };
    let owner = lm.statement_owner();
    lm.acquire(owner, &Resource::Global, Mode::Is)
        .map_err(|e| take_ticket_error().unwrap_or_else(|| e.into()))?;
    lm.release(owner);
    Ok(())
}

/// Return the running statement's execution ticket for good, keeping its
/// locks: mongod's `aggregate` lets its collection lock go once its
/// pipeline is built, so each buffer its cursor stage fills takes the
/// global IS and a ticket of its own (`DocumentSourceCursor::loadBatch`,
/// RM-579) rather than riding the command's.
pub fn let_statement_ticket_go() {
    // A transaction's ticket is the transaction's, kept between its
    // statements, not the statement's to return.
    if in_transaction_command() || UNTAKEN.with(std::cell::Cell::get) {
        return;
    }
    let held = CURRENT
        .with(|c| c.borrow().clone())
        .zip(STATEMENT_OWNER.with(std::cell::Cell::get));
    if let Some((lm, owner)) = held {
        lm.drop_ticket(owner);
    }
}

/// The running statement's lock manager, if one is wired.
pub fn current() -> Option<std::sync::Arc<LockManager>> {
    CURRENT.with(|c| c.borrow().clone())
}

/// `n` write rounds on `db.coll` from the running statement's lock manager,
/// as mongod takes one per document a `$merge` writes: all but the last
/// taken and let go, the last held until the returned guard drops. `None`
/// when `n` is 0 or no statement is running.
pub fn write_rounds(db: &str, coll: &str, n: usize) -> Option<Guard> {
    let lm = CURRENT.with(|c| c.borrow().clone())?;
    if n == 0 {
        return None;
    }
    let round = vec![
        (Resource::ReplicationStateTransition, Mode::Ix),
        (Resource::Global, Mode::Ix),
        (Resource::Database(db.to_string()), Mode::Ix),
        (Resource::Collection(format!("{db}.{coll}")), Mode::Ix),
    ];
    for _ in 1..n {
        let owner = lm.statement_owner();
        if acquire_chain(&lm, owner, &round).is_err() {
            return None;
        }
        lm.release(owner);
    }
    let owner = lm.statement_owner();
    acquire_chain(&lm, owner, &round).ok()?;
    Some(Guard {
        lm,
        owner,
        // Not the statement's own chain: whose the statement is stays as it was.
        previous_owner: STATEMENT_OWNER.with(std::cell::Cell::get),
        previous_round: None,
        previous_running: RUNNING.with(|r| r.borrow().clone()),
        yield_chain: round.clone(),
        chain: round,
        releases_at_yield: false,
    })
}

/// The round mongod takes before it finds that the collection a
/// `findAndModify` names is a view: a write round on the view's namespace,
/// held until the returned guard drops, as an `update` of a view takes it.
/// The line's other locks (transition `w` 3, global `r` 2) are the write's
/// last-op waits (`lastop`); its 12 interrupt checks outside a retryable
/// write, 14 in one, are the grants of these (measured 8.2.11, 2026-12-10,
/// RM-1103). `None` when no statement is running.
pub fn view_find_and_modify_rounds(db: &str, coll: &str) -> Option<Guard> {
    write_rounds(db, coll, 1)
}

/// One read round on `db.coll` from the running statement's lock manager,
/// taken and let go: the transition lock in IX, and the global, database
/// and collection locks in IS, as mongod's `acquireCollection(MODE_IS)`.
/// Nothing when no statement is running; an error when the deadline
/// spends while it waits.
pub fn read_round(db: &str, coll: &str) -> Result<(), MaxTimeMsExpired> {
    let Some(lm) = CURRENT.with(|c| c.borrow().clone()) else {
        return Ok(());
    };
    let round = [
        (Resource::ReplicationStateTransition, Mode::Ix),
        (Resource::Global, Mode::Is),
        (Resource::Database(db.to_string()), Mode::Is),
        (Resource::Collection(format!("{db}.{coll}")), Mode::Is),
    ];
    let owner = lm.statement_owner();
    acquire_chain(&lm, owner, &round)?;
    lm.release(owner);
    Ok(())
}

/// The grants of a [`read_round`] that a statement holding its collection's
/// write lock makes of the same collection, counted and not waited for: a
/// second owner would queue behind a `drop` that waits for the first.
/// A transaction's statement has every one of them already.
pub(crate) fn note_read_round_within() {
    if in_transaction_command() {
        return;
    }
    for (kind, mode) in [
        ("ReplicationStateTransition", Mode::Ix),
        ("Global", Mode::Is),
        ("Database", Mode::Is),
        ("Collection", Mode::Is),
    ] {
        note_operation_lock(kind, mode, false);
    }
    secantus_core::deadline::count_checks(4);
}

/// Take a chain in order; a link that fails (the deadline spent mid-chain)
/// releases what the chain took, leaving no stray holds.
pub fn acquire_chain(
    lm: &LockManager,
    owner: Owner,
    chain: &[(Resource, Mode)],
) -> Result<(), secantus_core::deadline::MaxTimeMsExpired> {
    for (res, mode) in chain {
        if lm.acquire(owner, res, *mode).is_err() {
            lm.release(owner);
            return Err(secantus_core::deadline::MaxTimeMsExpired);
        }
    }
    Ok(())
}

thread_local! {
    /// The owner of the running statement's locks (`Guard::statement`).
    static STATEMENT_OWNER: std::cell::Cell<Option<Owner>> = const { std::cell::Cell::new(None) };
}

/// Holds taken by the running statement on top of its own chain, let go
/// (and only they) on drop.
pub struct ExtraHold {
    lm: std::sync::Arc<LockManager>,
    owner: Owner,
    chain: Vec<(Resource, Mode)>,
}

impl Drop for ExtraHold {
    fn drop(&mut self) {
        self.lm.release_holds(self.owner, &self.chain);
    }
}

/// mongod's exclusive round on `db.coll`, taken by the running statement
/// on top of its own locks and let go when the hold drops: what an index
/// build takes to set up and to commit (RM-187), waiting out the writers
/// and the open transactions that hold the collection. `None` when no
/// statement lock manager is in place; an error when the deadline spends
/// while it waits.
pub fn exclusive_round(
    db: &str,
    coll: &str,
) -> Option<Result<ExtraHold, secantus_core::deadline::MaxTimeMsExpired>> {
    let lm = CURRENT.with(|c| c.borrow().clone())?;
    let owner = STATEMENT_OWNER.with(std::cell::Cell::get)?;
    let chain = vec![
        (Resource::ReplicationStateTransition, Mode::Ix),
        (Resource::Global, Mode::Ix),
        (Resource::Database(db.to_string()), Mode::Ix),
        (Resource::Collection(format!("{db}.{coll}")), Mode::X),
    ];
    // An index build's locks, which its own line counts.
    let _uncounted = Uncounted::new();
    let taken = secantus_core::deadline::without_counting(|| {
        for (i, (res, mode)) in chain.iter().enumerate() {
            if lm.acquire(owner, res, *mode).is_err() {
                lm.release_holds(owner, &chain[..i]);
                return Err(secantus_core::deadline::MaxTimeMsExpired);
            }
        }
        Ok(())
    });
    Some(taken.map(|()| ExtraHold { lm, owner, chain }))
}

impl LockManager {
    /// Let go of one hold of each `(resource, mode)` in `chain` by `owner`
    /// -- the latest taken -- leaving its other holds as they are.
    pub fn release_holds(&self, owner: Owner, chain: &[(Resource, Mode)]) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (res, mode) in chain {
            if let Some(head) = inner.heads.get_mut(res) {
                if let Some(i) = head
                    .holders
                    .iter()
                    .rposition(|(o, m)| *o == owner && m == mode)
                {
                    head.holders.remove(i);
                }
            }
        }
        inner
            .heads
            .retain(|_, h| !h.holders.is_empty() || !h.queue.is_empty());
        let global_gone = chain.iter().any(|(r, _)| matches!(r, Resource::Global))
            && !holds_global(&inner, owner);
        drop(inner);
        if global_gone {
            self.drop_ticket(owner);
        }
        self.changed.notify_all();
    }
}

/// A statement's holds, released on drop (the statement's end — every path,
/// error replies included).
pub struct Guard {
    lm: std::sync::Arc<LockManager>,
    owner: Owner,
    previous_owner: Option<Owner>,
    /// The enclosing statement's round, restored on drop; `None` for a
    /// guard that did not replace it ([`write_rounds`]).
    previous_round: Option<Option<StatementRound>>,
    /// The enclosing running statement, restored on drop.
    previous_running: Option<(std::sync::Arc<LockManager>, Owner)>,
    chain: Vec<(Resource, Mode)>,
    /// A yield lets the statement's locks go and takes them again, as
    /// mongod's plan executor does for a write (`update` and `delete`).
    releases_at_yield: bool,
    /// The locks a yield returns: the statement's own chain, where the
    /// rounds of its session's rows (`config.transactions`, the retryable
    /// images) are taken for the write and not yet held at a yield of the
    /// read.
    yield_chain: Vec<(Resource, Mode)>,
}

/// The round an `update` or `delete` statement holds while it runs, taken
/// again for each statement (mongod's `performUpdates` / `performDeletes`
/// acquire the collection per statement).
struct StatementRound {
    lm: std::sync::Arc<LockManager>,
    owner: Owner,
    chain: Vec<(Resource, Mode)>,
    held: bool,
}

thread_local! {
    /// The running statement's lock manager and owner.
    static RUNNING: std::cell::RefCell<Option<(std::sync::Arc<LockManager>, Owner)>> =
        const { std::cell::RefCell::new(None) };
    static PER_STATEMENT: std::cell::RefCell<Option<StatementRound>> =
        const { std::cell::RefCell::new(None) };
}

/// The running `update` or `delete` statement is done: its round, and with
/// it its execution ticket, is let go before its `Slow query` line reads
/// its statistics under a global IS (and a ticket) of their own, as
/// mongod's statement does (measured 8.2.11, RM-355).
pub fn statement_done() {
    PER_STATEMENT.with(|p| {
        if let Some(round) = p.borrow_mut().as_mut().filter(|r| r.held) {
            round.lm.release(round.owner);
            round.held = false;
        }
    });
}

/// The next statement of an `update` or `delete` starts: it takes its own
/// round (letting go of the last statement's, if that one never finished).
pub fn next_statement() -> Result<(), crate::CommandError> {
    let taken = PER_STATEMENT.with(|p| {
        let mut p = p.borrow_mut();
        let Some(round) = p.as_mut() else {
            return Ok(());
        };
        if round.held {
            round.lm.release(round.owner);
            round.held = false;
        }
        acquire_chain(&round.lm, round.owner, &round.chain)?;
        round.held = true;
        // The statement's executor is made under the round: its yield
        // clock starts here, not before the wait for it.
        secantus_core::deadline::start_yield_clock();
        Ok(())
    });
    taken.map_err(|_: MaxTimeMsExpired| {
        take_ticket_error().unwrap_or_else(crate::CommandError::max_time_expired)
    })
}

impl Guard {
    /// Take the statement's chain for one request; `None` when the server
    /// has no lock manager wired (unit tests, off-server contexts) — locking
    /// is best-effort there, as the other `Option<Arc<_>>` services are.
    pub fn statement(
        lm: Option<&std::sync::Arc<LockManager>>,
        doc: &bson::Document,
        db: &str,
        facts: &dyn Facts,
    ) -> Option<Result<Self, crate::CommandError>> {
        let lm = lm?;
        let mut rounds =
            statement_rounds(doc, db, facts).unwrap_or_else(|| vec![statement_chain(doc, db)]);
        // mongod's `insert` and `findAndModify` look it up under none.
        let looks_up = !matches!(
            doc.keys().next().map(String::as_str),
            Some("insert" | "findAndModify" | "findandmodify")
        );
        if facts.raw_data() && looks_up {
            rounds.insert(0, vec![(Resource::Global, Mode::Is)]);
        }
        let chain = rounds.pop().unwrap_or_default();
        // mongod's `update` and `delete` take each statement's round as the
        // statement runs and let it go before its line is written
        // ([`next_statement`], [`statement_done`]): only the first is taken
        // here. A retryable statement keeps its session's row under its own
        // round before letting it go (`session::keep_statement_row`, RM-357).
        let per_statement = matches!(
            doc.keys().next().map(String::as_str),
            Some("update" | "delete")
        ) && !chain.is_empty();
        if per_statement {
            rounds.clear();
        }
        // The rounds before the last are taken and let go, as mongod does.
        let refused = || take_ticket_error().unwrap_or_else(crate::CommandError::max_time_expired);
        for round in &rounds {
            let owner = lm.statement_owner();
            if acquire_chain(lm, owner, round).is_err() {
                return Some(Err(refused()));
            }
            lm.release(owner);
        }
        // The first statement's profile entry counts its round: the
        // statements count from before it (RM-1083).
        FIRST_STATEMENT_BASE.with(|b| {
            *b.borrow_mut() = per_statement.then(|| OP_LOCKS.with(|l| l.borrow().clone()))
        });
        let modifies = matches!(
            doc.keys().next().map(|k| k.to_ascii_lowercase()).as_deref(),
            Some("findandmodify")
        ) && !doc.contains_key("autocommit");
        let owner = lm.statement_owner();
        match acquire_chain(lm, owner, &chain) {
            Ok(()) => {
                // As at each statement's round ([`next_statement`]): no
                // yield for the wait for its locks.
                secantus_core::deadline::start_yield_clock();
                let previous_round = PER_STATEMENT.with(|p| {
                    p.replace(per_statement.then(|| StatementRound {
                        lm: lm.clone(),
                        owner,
                        chain: chain.clone(),
                        held: true,
                    }))
                });
                Some(Ok(Self {
                    lm: lm.clone(),
                    owner,
                    previous_owner: STATEMENT_OWNER.with(|o| o.replace(Some(owner))),
                    previous_round: Some(previous_round),
                    previous_running: RUNNING.with(|r| r.replace(Some((lm.clone(), owner)))),
                    // A `findAndModify`'s plan executor yields as an
                    // `update`'s and a `delete`'s does: the locks go, and
                    // with the global lock the ticket, and one admission
                    // takes them again (two yields move a command of 4
                    // admissions to 6; measured 8.2.11, 2026-12-16, RM-355).
                    releases_at_yield: per_statement || modifies,
                    yield_chain: if modifies {
                        // The first grant of each lock of the plan's own:
                        // the transition lock, the global lock, the database
                        // and the collection (a retryable one's rows come
                        // after).
                        let own = statement_chain(doc, db);
                        let mut seen: Vec<&Resource> = Vec::new();
                        chain
                            .iter()
                            .filter(|(r, _)| {
                                let plan = matches!(
                                    r,
                                    Resource::ReplicationStateTransition | Resource::Global
                                ) || own.iter().any(|(o, _)| o == r);
                                let fresh = plan && !seen.contains(&r);
                                if fresh {
                                    seen.push(r);
                                }
                                fresh
                            })
                            .cloned()
                            .collect()
                    } else {
                        chain.clone()
                    },
                    chain,
                }))
            }
            Err(_) => Some(Err(refused())),
        }
    }
}

impl Guard {
    /// Let the statement yield (`deadline::check`): at each yield mongod
    /// releases the statement's locks and takes them again, each grant
    /// counted and checked for interrupt (RM-360). The re-take is counted
    /// and checked here; the locks stay held across it, so a request
    /// waiting on them is not let in by the yield as mongod's is (RM-360).
    pub fn yields(&self) -> Option<secantus_core::deadline::YieldGuard> {
        if self.chain.is_empty() {
            return None;
        }
        let lm = self.lm.clone();
        let (chain, yielded) = (self.chain.clone(), self.yield_chain.clone());
        let (owner, release) = (self.owner, self.releases_at_yield);
        Some(secantus_core::deadline::yield_with(std::rc::Rc::new(
            move || {
                if release && !secantus_core::deadline::storage_lock_held() {
                    lm.yield_locks(owner, &chain, &yielded)
                } else {
                    lm.count_yield(Some(owner), &yielded)
                }
            },
        )))
    }
}

/// The yields of a statement that takes no lock of its own and reads under
/// the global IS it takes for each read ([`global_read`]): a `getMore` of
/// mongod's pipeline cursor, whose plan yields that lock and takes it again
/// (RM-360).
pub fn read_yields(
    lm: Option<&std::sync::Arc<LockManager>>,
) -> Option<secantus_core::deadline::YieldGuard> {
    let lm = lm?.clone();
    let chain = vec![(Resource::Global, Mode::Is)];
    Some(secantus_core::deadline::yield_with(std::rc::Rc::new(
        move || lm.count_yield(None, &chain),
    )))
}

impl LockManager {
    /// [`count_retake`](Self::count_retake), the statement keeping its
    /// execution ticket when it holds a storage lock: the requests that
    /// would get the ticket may wait for that lock, and with every ticket
    /// theirs the statement would wait for one for ever. A `create` of a
    /// time-series collection did, in the writes that record its index, and
    /// no client could write again.
    fn count_yield(
        &self,
        owner: Option<Owner>,
        chain: &[(Resource, Mode)],
    ) -> Result<(), MaxTimeMsExpired> {
        struct Before(bool);
        impl Drop for Before {
            fn drop(&mut self) {
                KEEPS_TICKET.with(|k| k.set(self.0));
            }
        }
        let keeps = secantus_core::deadline::storage_lock_held();
        let _before = Before(KEEPS_TICKET.with(|k| k.replace(keeps)));
        self.count_retake(owner, chain)
    }

    /// A write's yield (`PlanYieldPolicy::performYield`): the statement lets
    /// its locks go, and its execution ticket with the global lock, so a
    /// request waiting on them is admitted, then takes them again, each
    /// grant counted and checked for interrupt (RM-843, RM-360). The write's
    /// flow control ticket is let go with its global lock and taken with it
    /// again: a statement that yielded ten times took eleven (measured on
    /// mongod 8.2.11, 2026-12-15, `internalQueryExecYieldIterations`: 100,
    /// a 1,000-document `update_many`).
    ///
    /// `chain` is all the statement holds and `yielded` the locks of its
    /// plan, which are the ones mongod's yield takes again and counts: a
    /// retryable `findAndModify` holds its session's rows from its start
    /// here, where mongod takes them for its write, after the yields, so
    /// those are put back uncounted (RM-355).
    fn yield_locks(
        &self,
        owner: Owner,
        chain: &[(Resource, Mode)],
        yielded: &[(Resource, Mode)],
    ) -> Result<(), MaxTimeMsExpired> {
        self.release_holds(owner, chain);
        secantus_core::deadline::yield_pause();
        let mut taken = Ok(());
        for (resource, mode) in yielded {
            taken = self.acquire(owner, resource, *mode);
            if taken.is_err() {
                break;
            }
        }
        if taken.is_ok() && chain.len() > yielded.len() {
            let mut rest: Vec<(Resource, Mode)> = chain.to_vec();
            for held in yielded {
                if let Some(i) = rest.iter().position(|r| r == held) {
                    rest.remove(i);
                }
            }
            let _quiet = Uncounted::new();
            taken = secantus_core::deadline::without_counting(|| {
                for (resource, mode) in &rest {
                    self.acquire(owner, resource, *mode)?;
                }
                Ok(())
            });
        }
        if taken.is_err() {
            // What the failed re-take got is let go with the statement.
            self.release(owner);
        }
        taken
    }

    /// Take again the ticket a statement let go while it kept its locks.
    ///
    /// mongod's yield lets the locks go as well, so it can wait for a ticket
    /// as long as it takes. Here a request queued on one of those locks may
    /// hold the ticket waited for. The statement then goes on without one,
    /// rather than fail or wait for ever.
    fn retake_ticket(&self, owner: Owner, mode: Mode) -> Result<(), MaxTimeMsExpired> {
        let taken = self.take_ticket(owner, mode);
        if taken.is_err() {
            let error = take_ticket_error();
            if error.as_ref().is_some_and(|e| e.code == LOCK_TIMEOUT) {
                return Ok(());
            }
            TICKET_ERROR.with(|t| *t.borrow_mut() = error);
        }
        taken.map(|_| ())
    }

    /// Count a re-take of `chain` as a yield's (see [`Guard::yields`]).
    /// mongod's yield returns the operation's execution ticket with its
    /// global lock and takes one again, a second admission for each yield
    /// (RM-355): `owner`'s, when it holds one here, and otherwise the one a
    /// cursor stage's buffer load holds while the plan it reads yields (the
    /// statement's own was let go, or it has none: a `getMore`).
    fn count_retake(
        &self,
        owner: Option<Owner>,
        chain: &[(Resource, Mode)],
    ) -> Result<(), MaxTimeMsExpired> {
        for (resource, mode) in chain {
            if matches!(resource, Resource::Global) {
                // A plan that yields inside the cursor stage's buffer load
                // holds the global IS and a ticket the statement as a whole
                // does not: the yield returns that ticket and takes another
                // all the same (RM-355).
                let who = owner.unwrap_or_else(|| self.statement_owner());
                let held = self.has_ticket(who);
                if held {
                    self.drop_ticket(who);
                }
                secantus_core::deadline::yield_pause();
                self.retake_ticket(who, *mode)?;
                if !held {
                    self.drop_ticket(who);
                }
            }
            self.count(resource, *mode, None);
            note_taken(resource, *mode);
            secantus_core::deadline::check_for_interrupt()?;
        }
        Ok(())
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        FIRST_STATEMENT_BASE.with(|b| b.borrow_mut().take());
        STATEMENT_OWNER.with(|o| o.set(self.previous_owner));
        RUNNING.with(|r| *r.borrow_mut() = self.previous_running.take());
        if let Some(previous) = self.previous_round.take() {
            PER_STATEMENT.with(|p| *p.borrow_mut() = previous);
        }
        let kept = HELD_TO_END.with(|h| match h.borrow_mut().as_mut() {
            Some(held) => {
                held.push((self.lm.clone(), self.owner));
                true
            }
            None => false,
        });
        if !kept {
            self.lm.release(self.owner);
        }
    }
}

/// Statement holds kept past their statement's end: whose, by which owner.
type KeptHolds = Vec<(std::sync::Arc<LockManager>, Owner)>;

thread_local! {
    /// The statement holds a [`HeldToEnd`] scope keeps past their
    /// statement's end, latest last.
    static HELD_TO_END: std::cell::RefCell<Option<KeptHolds>> =
        const { std::cell::RefCell::new(None) };
}

/// While alive, a statement's locks outlast the statement: they are let go
/// when this drops. A retryable write keeps its session's row in
/// `config.transactions` in the write's own unit of work, under the write's
/// locks, as mongod's `onWriteOpCompletedOnPrimary` does.
pub struct HeldToEnd {
    previous: Option<KeptHolds>,
}

/// Keep the statement locks taken from here until the scope drops.
pub fn hold_to_end() -> HeldToEnd {
    HeldToEnd {
        previous: HELD_TO_END.with(|h| h.replace(Some(Vec::new()))),
    }
}

impl HeldToEnd {
    /// A write round on `db.coll` inside the held statement's locks, kept
    /// with them: the write of the session's row. The transition and global
    /// locks are taken again by their holder, so the round takes no flow
    /// control ticket of its own (measured 8.2.11: a retryable insert takes
    /// one, as any insert). Nothing when no statement lock is held.
    pub fn write_round(&self, db: &str, coll: &str) -> Result<(), MaxTimeMsExpired> {
        held_write_round(db, coll)
    }
}

/// [`HeldToEnd::write_round`], from code that runs inside the scope without
/// a handle to it: an `update` or `delete` statement keeping its session's
/// row under its own locks (RM-357).
pub fn held_write_round(db: &str, coll: &str) -> Result<(), MaxTimeMsExpired> {
    {
        // The running statement's locks if one runs, else the last kept.
        let running = RUNNING.with(|r| r.borrow().clone());
        let Some((lm, owner)) = running
            .filter(|_| HELD_TO_END.with(|h| h.borrow().is_some()))
            .or_else(|| HELD_TO_END.with(|h| h.borrow().as_ref()?.last().cloned()))
        else {
            return Ok(());
        };
        let round = [
            (Resource::ReplicationStateTransition, Mode::Ix),
            (Resource::Global, Mode::Ix),
            (Resource::Database(db.to_string()), Mode::Ix),
            (Resource::Collection(format!("{db}.{coll}")), Mode::Ix),
        ];
        for (res, mode) in &round {
            lm.acquire_within(owner, res, *mode)?;
        }
        Ok(())
    }
}

/// The rounds `n` pre-images take, written to `config.system.preimages`
/// inside the running write statement's locks: one each of the transition,
/// global, `config` database and collection locks in IX per pre-image, as
/// mongod 8.2.11 takes them (measured 2026-12-05, RM-976: a deleteMany or
/// updateMany of 5 documents takes each lock in IX 6 times, 1 without
/// pre-images). A retryable write's statement, which keeps its session's
/// row under `config` in the same unit of work, takes no `config` database
/// lock of its own for them (a retryable deleteOne: 3, 3, 2, 3 where it
/// takes 2 of each without). Nothing when no statement lock is held.
pub fn pre_image_rounds(n: usize, retryable: bool) -> Result<(), MaxTimeMsExpired> {
    if n == 0 {
        return Ok(());
    }
    let running = RUNNING.with(|r| r.borrow().clone());
    let Some((lm, owner)) =
        running.or_else(|| HELD_TO_END.with(|h| h.borrow().as_ref()?.last().cloned()))
    else {
        return Ok(());
    };
    let mut round = vec![
        (Resource::ReplicationStateTransition, Mode::Ix),
        (Resource::Global, Mode::Ix),
    ];
    if !retryable {
        round.push((Resource::Database("config".to_string()), Mode::Ix));
    }
    round.push((
        Resource::Collection("config.system.preimages".to_string()),
        Mode::Ix,
    ));
    for _ in 0..n {
        for (res, mode) in &round {
            lm.acquire_within(owner, res, *mode)?;
        }
    }
    Ok(())
}

impl HeldToEnd {
    /// The round a retryable `findAndModify`'s image is written in, inside
    /// the held statement's locks: the transition, global and
    /// `config.image_collection` locks in IX, with no database lock of its
    /// own (measured 8.2.11, 2026-11-17: the image adds one transition, one
    /// global and one collection IX to the line, and no database IX).
    /// Nothing when no statement lock is held.
    pub fn image_round(&self) -> Result<(), MaxTimeMsExpired> {
        let Some((lm, owner)) = HELD_TO_END.with(|h| h.borrow().as_ref()?.last().cloned()) else {
            return Ok(());
        };
        let round = [
            (Resource::ReplicationStateTransition, Mode::Ix),
            (Resource::Global, Mode::Ix),
            (
                Resource::Collection("config.image_collection".to_string()),
                Mode::Ix,
            ),
        ];
        for (res, mode) in &round {
            lm.acquire_within(owner, res, *mode)?;
        }
        Ok(())
    }
}

impl Drop for HeldToEnd {
    fn drop(&mut self) {
        let held = HELD_TO_END.with(|h| h.replace(self.previous.take()));
        for (lm, owner) in held.into_iter().flatten().rev() {
            lm.release(owner);
        }
    }
}

/// The replication state transition lock in IX, taken and let go, that a
/// retryable write takes beside its rounds: one per command, whether or not
/// it writes, with no global lock (measured 8.2.11: a retryable insert
/// counts three of it to the two global IX of its write and its session's
/// row; an `update` matching nothing two to its one).
pub fn retryable_write_transition_lock(lm: Option<&std::sync::Arc<LockManager>>) {
    let Some(lm) = lm else { return };
    let owner = lm.statement_owner();
    // Refused only by a spent deadline behind a stepdown's X, which this
    // server never takes.
    if lm
        .acquire(owner, &Resource::ReplicationStateTransition, Mode::Ix)
        .is_ok()
    {
        lm.release(owner);
    }
}

/// The locks a write's wait for its journal takes: the transition lock in
/// IX and the global lock in IS, held while the journal is flushed and let
/// go (measured 8.2.11: `j: true` and `w: "majority"` each add one of each
/// to a write's `locks`, `w: 1` none). Taken whether or not the write wrote,
/// as mongod's are for a duplicate key.
pub fn journal_wait(lm: Option<&std::sync::Arc<LockManager>>) -> Option<JournalWait> {
    let lm = lm?;
    let owner = lm.statement_owner();
    // A commit's operation is still the transaction's, whose `GlobalLock`
    // takes the barrier in IS beside the others (RM-355, `d_concurrency.cpp`).
    let barrier = committing().then_some((Resource::MdtBarrier, Mode::Is));
    let chain: Vec<(Resource, Mode)> = barrier
        .into_iter()
        .chain([
            (Resource::ReplicationStateTransition, Mode::Ix),
            (Resource::Global, Mode::Is),
        ])
        .collect();
    acquire_chain(lm, owner, &chain).ok()?;
    Some(JournalWait {
        lm: lm.clone(),
        owner,
    })
}

/// The locks mongod's `ReplicationCoordinatorImpl::getLatestWriteOpTime`
/// reads the oplog's latest entry under: the global lock in IS, with the
/// transition lock in IX beside it -- the same pair as a journal wait's,
/// one more of each in the line's `locks` per read (measured 8.2.11: an
/// `update` that matched nothing reads it twice; RM-360).
pub fn latest_write_optime_locks(lm: Option<&std::sync::Arc<LockManager>>) -> Option<JournalWait> {
    journal_wait(lm)
}

/// The journal wait's locks, let go on drop.
pub struct JournalWait {
    lm: std::sync::Arc<LockManager>,
    owner: Owner,
}

impl Drop for JournalWait {
    fn drop(&mut self) {
        self.lm.release(self.owner);
    }
}

#[cfg(test)]
mod tests {
    /// `fsync: {lock: true}` holds the global lock in S: a read's IS is
    /// granted, a write's IX waits until the last of the nested locks is
    /// released, and an unlock with none held is refused.
    /// Renames in opposite directions waited for each other (#2075).
    #[test]
    fn a_rename_locks_its_two_names_in_one_order() {
        let chain = |from: &str, to: &str| {
            statement_chain(&bson::doc! {"renameCollection": from, "to": to}, "admin")
        };
        assert_eq!(chain("t.x", "t.y"), chain("t.y", "t.x"));
        assert_eq!(chain("a.z", "b.c"), chain("b.c", "a.z"));
        assert_eq!(chain("t.x", "t.y").len(), 4);
        assert_eq!(chain("a.z", "b.c").len(), 5);
        assert_eq!(chain("t.x", "t.x").len(), 3);
    }

    #[test]
    fn an_fsync_lock_holds_writes_until_the_last_unlock() {
        let lm = std::sync::Arc::new(LockManager::new());
        assert_eq!(lm.fsync_unlock(), None);
        assert_eq!(lm.fsync_lock(), 1);
        assert_eq!(lm.fsync_lock(), 2);
        let reader = lm.statement_owner();
        assert!(lm.acquire(reader, &Resource::Global, Mode::Is).is_ok());
        lm.release(reader);
        let (tx, rx) = std::sync::mpsc::channel();
        let writer_lm = lm.clone();
        let writer = std::thread::spawn(move || {
            let owner = writer_lm.statement_owner();
            let _ = writer_lm.acquire(owner, &Resource::Global, Mode::Ix);
            tx.send(()).unwrap();
            writer_lm.release(owner);
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        assert_eq!(lm.fsync_unlock(), Some(1));
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        assert_eq!(lm.fsync_unlock(), Some(0));
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
        writer.join().unwrap();
    }

    #[test]
    fn a_waiting_exclusive_request_is_not_overtaken() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let lm = Arc::new(LockManager::new());
        let coll = Resource::Collection("db.c".into());
        let writer = lm.statement_owner();
        lm.acquire(writer, &coll, Mode::Ix).unwrap();
        // A `drop` waits on the writer.
        let dropper = lm.statement_owner();
        let dropped = Arc::new(AtomicBool::new(false));
        let d = {
            let (lm, coll, dropped) = (lm.clone(), coll.clone(), dropped.clone());
            std::thread::spawn(move || {
                lm.acquire(dropper, &coll, Mode::X).unwrap();
                dropped.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
                lm.release(dropper);
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        // A later writer queues behind the drop instead of overtaking it.
        let late = lm.statement_owner();
        let late_in = Arc::new(AtomicBool::new(false));
        let w = {
            let (lm, coll, late_in, dropped) =
                (lm.clone(), coll.clone(), late_in.clone(), dropped.clone());
            std::thread::spawn(move || {
                lm.acquire(late, &coll, Mode::Ix).unwrap();
                assert!(
                    dropped.load(Ordering::SeqCst),
                    "the late writer overtook the drop"
                );
                late_in.store(true, Ordering::SeqCst);
                lm.release(late);
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!late_in.load(Ordering::SeqCst));
        // The writer already holding the collection is not queued behind it.
        lm.acquire(writer, &coll, Mode::Ix).unwrap();
        lm.release(writer);
        d.join().unwrap();
        w.join().unwrap();
        assert!(late_in.load(Ordering::SeqCst));
    }

    use super::*;
    use secantus_core::deadline;

    #[test]
    fn the_conflict_table_is_mongod_s() {
        use Mode::*;
        // IS is compatible with all but X.
        for m in [Is, Ix, S] {
            assert!(!Is.conflicts_with(m), "IS vs {m:?}");
        }
        assert!(Is.conflicts_with(X));
        assert!(Ix.conflicts_with(S));
        assert!(Ix.conflicts_with(X));
        assert!(!Ix.conflicts_with(Ix));
        assert!(S.conflicts_with(Ix));
        assert!(S.conflicts_with(X));
        assert!(!S.conflicts_with(S));
        // X conflicts with every mode.
        for m in [Is, Ix, S, X] {
            assert!(X.conflicts_with(m), "X vs {m:?}");
        }
    }

    #[test]
    fn an_owner_never_blocks_itself() {
        let lm = LockManager::new();
        let o = lm.statement_owner();
        lm.acquire(o, &Resource::Collection("db.c".into()), Mode::X)
            .unwrap();
        // Re-entrant at a non-conflicting mode (a statement's own chain).
        lm.acquire(o, &Resource::Collection("db.c".into()), Mode::Is)
            .unwrap();
        lm.release(o);
    }

    #[test]
    fn uncontended_acquire_counts_without_a_wait() {
        let lm = LockManager::new();
        let owner = lm.statement_owner();
        lm.acquire(owner, &Resource::Global, Mode::Ix).unwrap();
        lm.release(owner);
        let rows = lm.server_status_locks();
        let row = &rows[0];
        assert_eq!(row.kind, "Global");
        assert_eq!(row.acquire_count, [("w", 1)]);
        assert!(row.acquire_wait_count.is_empty());
        assert!(row.time_acquiring_micros.is_empty());
    }

    #[test]
    fn a_conflicting_holder_is_waited_on_and_counted() {
        let lm = std::sync::Arc::new(LockManager::new());
        let a = lm.statement_owner();
        let b = lm.statement_owner();
        let res = Resource::Collection("db.c".into());
        lm.acquire(a, &res, Mode::X).unwrap();
        let lm2 = lm.clone();
        let t = std::thread::spawn(move || {
            let _g = deadline::arm(Some(10_000));
            lm2.acquire(b, &res, Mode::X)
        });
        // Let the waiter actually block before the release: if release won
        // the race, the acquisition would be uncontended and waitCount 0.
        std::thread::sleep(Duration::from_millis(100));
        lm.release(a);
        assert_eq!(t.join().unwrap(), Ok(()));
        let rows = lm.server_status_locks();
        let row = rows.iter().find(|r| r.kind == "Collection").unwrap();
        assert_eq!(row.acquire_count, [("W", 2)]);
        assert_eq!(row.acquire_wait_count, [("W", 1)]);
        assert_eq!(row.time_acquiring_micros.len(), 1);
    }

    #[test]
    fn a_held_lock_covers_what_it_includes() {
        // RM-715: a transaction re-uses a lock it holds in a covering mode.
        let lm = LockManager::new();
        let a = lm.statement_owner();
        let res = Resource::Collection("db.c".into());
        assert!(!lm.holds_covering(a, &res, Mode::Is));
        lm.acquire(a, &res, Mode::Ix).unwrap();
        assert!(lm.holds_covering(a, &res, Mode::Ix));
        assert!(lm.holds_covering(a, &res, Mode::Is));
        assert!(!lm.holds_covering(a, &res, Mode::S));
        assert!(!lm.holds_covering(a, &res, Mode::X));
        assert!(!lm.holds_covering(lm.statement_owner(), &res, Mode::Is));
        lm.release(a);
    }

    #[test]
    fn an_expired_deadline_ends_the_wait_with_code_50() {
        let lm = LockManager::new();
        let a = lm.statement_owner();
        let b = lm.statement_owner();
        let res = Resource::Collection("db.c".into());
        lm.acquire(a, &res, Mode::X).unwrap();
        let _g = deadline::arm(Some(30));
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(lm.acquire(b, &res, Mode::X), Err(MaxTimeMsExpired));
        lm.release(a);
        let rows = lm.server_status_locks();
        let row = rows.iter().find(|r| r.kind == "Collection").unwrap();
        assert_eq!(row.acquire_wait_count, [("W", 1)]);
    }

    #[test]
    fn counts_group_under_the_resource_kind_not_the_name() {
        let lm = LockManager::new();
        let o = lm.statement_owner();
        lm.acquire(o, &Resource::Collection("db.a".into()), Mode::Is)
            .unwrap();
        lm.acquire(o, &Resource::Collection("db.b".into()), Mode::Is)
            .unwrap();
        lm.release(o);
        let rows = lm.server_status_locks();
        let row = rows.iter().find(|r| r.kind == "Collection").unwrap();
        assert_eq!(row.acquire_count, [("r", 2)]);
    }

    /// RM-357: a flow control ticket for each global IX a statement takes
    /// without holding the global lock already; none for a nested one, a
    /// transaction's or an intent-shared one.
    #[test]
    fn a_ticket_for_each_global_ix_taken_apart() {
        use super::{begin_operation, flow_control_tickets, LockManager, Mode, Resource};
        let lm = LockManager::new();
        begin_operation();
        let o = lm.statement_owner();
        lm.acquire(o, &Resource::Global, Mode::Ix).unwrap();
        lm.acquire(o, &Resource::Global, Mode::Ix).unwrap();
        assert_eq!(flow_control_tickets(), 1);
        lm.release(o);
        let o = lm.statement_owner();
        lm.acquire(o, &Resource::Global, Mode::Ix).unwrap();
        lm.release(o);
        assert_eq!(flow_control_tickets(), 2);
        let t = lm.transaction_owner();
        lm.acquire(t, &Resource::Global, Mode::Ix).unwrap();
        lm.release(t);
        let r = lm.statement_owner();
        lm.acquire(r, &Resource::Global, Mode::Is).unwrap();
        lm.release(r);
        assert_eq!(flow_control_tickets(), 2);
        begin_operation();
        assert_eq!(flow_control_tickets(), 0);
    }

    /// RM-357: `findAndModify` takes its full round inside the first, so
    /// its write takes one ticket.
    #[test]
    fn find_and_modify_nests_its_rounds() {
        use super::{statement_rounds, Resource, StorageFacts};
        let facts = StorageFacts {
            storage: None,
            db: "db",
            replica_set: false,
            raw_data: false,
        };
        let rounds = statement_rounds(&bson::doc! {"findAndModify": "c"}, "db", &facts).unwrap();
        assert_eq!(rounds.len(), 1);
        let globals = rounds[0]
            .iter()
            .filter(|(r, _)| *r == Resource::Global)
            .count();
        assert_eq!(globals, 2);
        assert_eq!(
            rounds[0].last().unwrap().0,
            Resource::Collection("db.c".into())
        );
    }

    /// RM-357: a `findAndModify` that removes takes one flat write round.
    #[test]
    fn find_and_modify_that_removes_takes_one_round() {
        use super::{statement_rounds, Resource, StorageFacts};
        let facts = StorageFacts {
            storage: None,
            db: "db",
            replica_set: false,
            raw_data: false,
        };
        let doc = bson::doc! {"findAndModify": "c", "remove": true};
        let rounds = statement_rounds(&doc, "db", &facts).unwrap();
        assert_eq!(rounds.len(), 1);
        assert_eq!(rounds[0].len(), 4);
        assert_eq!(
            rounds[0].last().unwrap().0,
            Resource::Collection("db.c".into())
        );
    }

    /// RM-357: under `hold_to_end` a statement's locks outlast it, and a
    /// write round taken inside them is nested: no ticket of its own, and
    /// all of it let go when the scope ends.
    #[test]
    fn held_statement_locks_take_the_session_row_inside_them() {
        use super::{
            begin_operation, flow_control_tickets, hold_to_end, Guard, LockManager, Mode, Resource,
            StorageFacts,
        };
        let lm = std::sync::Arc::new(LockManager::new());
        let facts = StorageFacts {
            storage: None,
            db: "db",
            replica_set: false,
            raw_data: false,
        };
        begin_operation();
        let held = hold_to_end();
        let doc = bson::doc! {"insert": "c", "documents": [{}]};
        drop(
            Guard::statement(Some(&lm), &doc, "db", &facts)
                .unwrap()
                .unwrap(),
        );
        held.write_round("config", "transactions").unwrap();
        assert_eq!(flow_control_tickets(), 1);
        // The collection is still held in IX: an X waits.
        let other = lm.statement_owner();
        let coll = Resource::Collection("db.c".into());
        {
            // The budget bounds this wait only: a grant to an operation
            // whose budget is spent fails its interrupt check (RM-360).
            let _deadline = secantus_core::deadline::arm(Some(20));
            assert!(lm.acquire(other, &coll, Mode::X).is_err());
        }
        drop(held);
        assert!(lm.acquire(other, &coll, Mode::X).is_ok());
        assert!(lm
            .acquire(
                other,
                &Resource::Collection("config.transactions".into()),
                Mode::X
            )
            .is_ok());
        lm.release(other);
    }

    /// A catalog of two databases, `a` (collections `x`, `y`) and `b` (`z`).
    struct Catalog;

    impl super::Facts for Catalog {
        fn exists(&self, _: &str) -> bool {
            true
        }
        fn is_empty(&self, _: &str) -> bool {
            true
        }
        fn index_keys(&self, _: &str) -> Vec<bson::Document> {
            Vec::new()
        }
        fn collections(&self) -> Vec<String> {
            Vec::new()
        }
        fn databases(&self) -> Vec<String> {
            vec!["a".into(), "b".into()]
        }
        fn collections_of(&self, db: &str) -> Vec<String> {
            match db {
                "a" => vec!["x".into(), "y".into()],
                "b" => vec!["z".into()],
                _ => Vec::new(),
            }
        }
    }

    /// Each round's global IS and collection IS, totalled.
    fn reads(rounds: &[Vec<(super::Resource, super::Mode)>]) -> (usize, Vec<String>) {
        use super::{Mode, Resource};
        let globals = rounds
            .iter()
            .flatten()
            .filter(|lock| **lock == (Resource::Global, Mode::Is))
            .count();
        let colls = rounds
            .iter()
            .flatten()
            .filter_map(|(r, _)| match r {
                Resource::Collection(ns) => Some(ns.clone()),
                _ => None,
            })
            .collect();
        (globals, colls)
    }

    #[test]
    fn validate_db_metadata_reads_each_database_and_collection() {
        use super::statement_rounds;
        let api = bson::doc! {"version": "1"};
        let rounds = |doc: bson::Document| statement_rounds(&doc, "a", &Catalog).unwrap();
        // Every database, and each of its collections.
        let all = rounds(bson::doc! {"validateDBMetadata": 1, "apiParameters": api.clone()});
        assert_eq!(
            reads(&all),
            (5, vec!["a.x".into(), "a.y".into(), "b.z".into()])
        );
        // One database.
        let one =
            rounds(bson::doc! {"validateDBMetadata": 1, "db": "a", "apiParameters": api.clone()});
        assert_eq!(reads(&one), (3, vec!["a.x".into(), "a.y".into()]));
        // One collection in every database, whether or not it is there.
        let named = rounds(bson::doc! {
            "validateDBMetadata": 1, "collection": "q", "apiParameters": api.clone()
        });
        assert_eq!(reads(&named), (4, vec!["a.q".into(), "b.q".into()]));
        // A database that does not exist: its own round alone.
        let missing = rounds(bson::doc! {
            "validateDBMetadata": 1, "db": "nosuch", "collection": "q", "apiParameters": api
        });
        assert_eq!(reads(&missing), (1, vec![]));
    }

    /// `$out`'s rounds on a standalone and on a replica set's primary
    /// (measured 8.2.11 with time-based yields off, RM-185 and RM-357).
    #[test]
    fn out_takes_a_replica_sets_transition_locks() {
        use super::{statement_rounds, Mode, Resource};
        struct Set(bool, bool);
        impl super::Facts for Set {
            fn exists(&self, c: &str) -> bool {
                c == "c" || (self.1 && c == "o")
            }
            fn is_empty(&self, _: &str) -> bool {
                false
            }
            fn index_keys(&self, _: &str) -> Vec<bson::Document> {
                Vec::new()
            }
            fn collections(&self) -> Vec<String> {
                Vec::new()
            }
            fn databases(&self) -> Vec<String> {
                Vec::new()
            }
            fn collections_of(&self, _: &str) -> Vec<String> {
                Vec::new()
            }
            fn replica_set(&self) -> bool {
                self.0
            }
        }
        let doc = bson::doc! {"aggregate": "c", "pipeline": [{"$match": {}}, {"$out": "o"}]};
        let count = |facts: Set| {
            let rounds = statement_rounds(&doc, "a", &facts).unwrap();
            let n =
                |lock: (Resource, Mode)| rounds.iter().flatten().filter(|l| **l == lock).count();
            (
                n((Resource::ReplicationStateTransition, Mode::Ix)),
                n((Resource::Global, Mode::Is)),
                n((Resource::Global, Mode::Ix)),
            )
        };
        assert_eq!(count(Set(false, false)), (4, 7, 3));
        assert_eq!(count(Set(true, false)), (9, 5, 3));
        assert_eq!(count(Set(true, true)), (11, 5, 4));
    }

    /// A collectionless aggregate takes no lock unless a stage reads a
    /// collection (measured 8.2.11, RM-357).
    #[test]
    fn a_collectionless_aggregate_takes_no_lock() {
        use super::statement_rounds;
        let rounds = |pipeline: bson::Bson, target: bson::Bson| {
            statement_rounds(
                &bson::doc! {"aggregate": target, "pipeline": pipeline},
                "a",
                &Catalog,
            )
            .unwrap()
        };
        let docs = bson::bson!([{"$documents": [{"a": 1}]}, {"$facet": {"x": [{"$match": {}}]}}]);
        assert!(rounds(docs.clone(), bson::Bson::Int32(1)).is_empty());
        assert_eq!(rounds(docs, "x".into()).len(), 1);
        let lookup = bson::bson!([
            {"$documents": [{"a": 1}]},
            {"$facet": {"x": [{"$lookup": {"from": "x", "pipeline": [], "as": "j"}}]}},
        ]);
        assert_eq!(rounds(lookup, bson::Bson::Int32(1)).len(), 1);
    }

    /// `collMod` takes a global IS alone, then one write round holding the
    /// collection in X twice (measured 8.2.11, RM-357).
    #[test]
    fn coll_mod_takes_mongods_rounds() {
        use super::{statement_rounds, Mode::*, Resource};
        let rounds = statement_rounds(&bson::doc! {"collMod": "c"}, "a", &Catalog).unwrap();
        let coll = (Resource::Collection("a.c".into()), X);
        assert_eq!(
            rounds,
            vec![
                vec![(Resource::Global, Is)],
                vec![
                    (Resource::ReplicationStateTransition, Ix),
                    (Resource::Global, Ix),
                    (Resource::Database("a".into()), Ix),
                    coll.clone(),
                    coll,
                ],
            ]
        );
    }

    // ------------------------------------------- execution tickets (RM-355)

    /// A lock manager whose pools hold `reads` and `writes` tickets.
    fn ticketed(reads: i32, writes: i32) -> std::sync::Arc<LockManager> {
        use crate::admission::execution::{
            ExecutionControl, READ_TRANSACTIONS, WRITE_TRANSACTIONS,
        };
        let lm = std::sync::Arc::new(LockManager::new());
        let values = move |name: &str| match name {
            READ_TRANSACTIONS => Some(bson::Bson::Int32(reads)),
            WRITE_TRANSACTIONS => Some(bson::Bson::Int32(writes)),
            _ => None,
        };
        lm.set_execution(ExecutionControl::build(&values, 8, None));
        lm
    }

    fn used(lm: &LockManager, reader: bool) -> i32 {
        lm.execution().unwrap().holder(reader).used()
    }

    #[test]
    fn the_global_lock_takes_a_ticket_and_returns_it_with_the_lock() {
        let lm = ticketed(5, 5);
        super::begin_operation();
        let reader = lm.statement_owner();
        lm.acquire(reader, &Resource::Global, Mode::Is).unwrap();
        assert_eq!((used(&lm, true), used(&lm, false)), (1, 0));
        lm.release(reader);
        assert_eq!(used(&lm, true), 0);
        // IX takes a write ticket; X none, mongod's exclusive lock needing
        // no admission.
        let writer = lm.statement_owner();
        lm.acquire(writer, &Resource::Global, Mode::Ix).unwrap();
        assert_eq!(used(&lm, false), 1);
        lm.release(writer);
        let exclusive = lm.statement_owner();
        lm.acquire(exclusive, &Resource::Global, Mode::X).unwrap();
        assert_eq!((used(&lm, true), used(&lm, false)), (0, 0));
        lm.release(exclusive);
        // Only the global lock takes one.
        let coll = lm.statement_owner();
        lm.acquire(coll, &Resource::Collection("d.c".into()), Mode::Ix)
            .unwrap();
        assert_eq!(used(&lm, false), 0);
        lm.release(coll);
    }

    #[test]
    fn a_second_global_lock_of_one_operation_rides_on_its_ticket() {
        let lm = ticketed(5, 5);
        super::begin_operation();
        let ctx = std::sync::Arc::new(crate::admission::AdmissionContext::default());
        let _scope = super::admission_scope(ctx.clone());
        let outer = lm.statement_owner();
        lm.acquire(outer, &Resource::Global, Mode::Ix).unwrap();
        let inner = lm.statement_owner();
        lm.acquire(inner, &Resource::Global, Mode::Is).unwrap();
        assert_eq!((used(&lm, true), used(&lm, false)), (0, 1));
        lm.release(inner);
        lm.release(outer);
        // One admission, counted in the operation's context; the next
        // global lock, after the first was let go, is a second.
        assert_eq!(ctx.admissions(), 1);
        let again = lm.statement_owner();
        lm.acquire(again, &Resource::Global, Mode::Is).unwrap();
        lm.release(again);
        assert_eq!(ctx.admissions(), 2);
    }

    /// A statement that returned its ticket to wait, and went on without
    /// one, still keeps its session's row: with the pool empty and a request
    /// queued on its collection it once failed with 50.
    #[test]
    fn a_statement_without_its_ticket_writes_its_sessions_row() {
        let lm = ticketed(5, 1);
        super::begin_operation();
        let held = super::hold_to_end();
        let statement = lm.statement_owner();
        let coll = Resource::Collection("d.c".into());
        lm.acquire(statement, &Resource::Global, Mode::Ix).unwrap();
        lm.acquire(statement, &coll, Mode::Ix).unwrap();
        super::HELD_TO_END.with(|h| {
            let mut h = h.borrow_mut();
            h.as_mut().unwrap().push((lm.clone(), statement));
        });
        lm.release_ticket(statement);
        let other = {
            let (lm, coll) = (lm.clone(), coll.clone());
            std::thread::spawn(move || {
                super::begin_operation();
                let owner = lm.statement_owner();
                lm.acquire(owner, &Resource::Global, Mode::Ix).unwrap();
                lm.acquire(owner, &coll, Mode::X).unwrap();
                lm.release(owner);
            })
        };
        let queued = || {
            let inner = lm.inner.lock().unwrap();
            inner.heads.get(&coll).is_some_and(|h| !h.queue.is_empty())
        };
        while !queued() {
            std::thread::yield_now();
        }
        assert_eq!(held.write_round("config", "transactions"), Ok(()));
        drop(held);
        other.join().unwrap();
    }

    /// The request that gets the ticket of a yielding statement waits for a
    /// storage lock the statement holds, and the statement for the ticket.
    #[test]
    fn a_yield_under_a_storage_lock_keeps_the_ticket() {
        for of_a_read in [false, true] {
            let lm = ticketed(1, 1);
            let (held, is_held) = std::sync::mpsc::channel();
            let (go, went) = std::sync::mpsc::channel::<()>();
            let (done, is_done) = std::sync::mpsc::channel();
            let mode = if of_a_read { Mode::Is } else { Mode::Ix };
            let statement = {
                let lm = lm.clone();
                std::thread::spawn(move || {
                    super::begin_operation();
                    let owner = lm.statement_owner();
                    lm.acquire(owner, &Resource::Global, mode).unwrap();
                    held.send(()).unwrap();
                    went.recv().unwrap();
                    let chain = [(Resource::Global, mode)];
                    secantus_core::deadline::storage_lock_taken();
                    // Most yields take the ticket back before the request
                    // waiting for it has woken.
                    let yielded = (0..20_000).try_for_each(|_| {
                        std::thread::yield_now();
                        lm.count_yield(Some(owner), &chain)
                    });
                    secantus_core::deadline::storage_lock_released();
                    done.send((yielded, lm.has_ticket(owner))).unwrap();
                    lm.release(owner);
                })
            };
            is_held.recv().unwrap();
            let (finish, finished) = std::sync::mpsc::channel::<()>();
            let other = {
                let lm = lm.clone();
                std::thread::spawn(move || {
                    super::begin_operation();
                    let owner = lm.statement_owner();
                    lm.acquire(owner, &Resource::Global, mode).unwrap();
                    finished.recv().unwrap();
                    lm.release(owner);
                })
            };
            while lm.execution().unwrap().holder(of_a_read).queued() == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
            go.send(()).unwrap();
            assert_eq!(
                is_done.recv_timeout(Duration::from_secs(10)),
                Ok((Ok(()), true))
            );
            finish.send(()).unwrap();
            statement.join().unwrap();
            other.join().unwrap();
        }
    }

    #[test]
    fn writers_beyond_the_pool_wait_for_a_ticket() {
        let lm = ticketed(5, 1);
        let held = lm.statement_owner();
        lm.acquire(held, &Resource::Global, Mode::Ix).unwrap();
        let (lm2, done) = (
            lm.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let flag = done.clone();
        let waiter = std::thread::spawn(move || {
            super::begin_operation();
            let owner = lm2.statement_owner();
            lm2.acquire(owner, &Resource::Global, Mode::Ix).unwrap();
            flag.store(true, Ordering::SeqCst);
            lm2.release(owner);
        });
        while lm.execution().unwrap().holder(false).queued() == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!done.load(Ordering::SeqCst));
        // A reader is not held up by the writers' pool.
        let reader = lm.statement_owner();
        lm.acquire(reader, &Resource::Global, Mode::Is).unwrap();
        lm.release(reader);
        lm.release(held);
        waiter.join().unwrap();
        assert!(done.load(Ordering::SeqCst));
        assert_eq!(used(&lm, false), 0);
    }

    #[test]
    fn a_transaction_returns_its_ticket_between_statements() {
        let lm = ticketed(5, 5);
        super::begin_operation();
        let txn = lm.transaction_owner();
        let chain = [
            (Resource::Global, Mode::Ix),
            (Resource::Collection("d.c".into()), Mode::Ix),
        ];
        acquire_chain(&lm, txn, &chain).unwrap();
        assert_eq!(used(&lm, false), 1);
        // The statement ends: the locks stay, the ticket goes.
        drop(TicketStash::new(lm.clone(), txn));
        assert_eq!(used(&lm, false), 0);
        // The next statement takes one again.
        super::begin_operation();
        acquire_chain(&lm, txn, &chain).unwrap();
        assert_eq!(used(&lm, false), 1);
        lm.release(txn);
        assert_eq!(used(&lm, false), 0);
    }

    #[test]
    fn a_transaction_gives_up_a_ticket_a_waiter_on_its_locks_may_hold() {
        // mongod's `reacquireTicket`: with the pool empty and a request
        // queued on one of the transaction's locks, 24 LockTimeout.
        let lm = ticketed(5, 1);
        let txn = lm.transaction_owner();
        let coll = Resource::Collection("d.c".into());
        super::begin_operation();
        acquire_chain(
            &lm,
            txn,
            &[(Resource::Global, Mode::Ix), (coll.clone(), Mode::Ix)],
        )
        .unwrap();
        lm.release_ticket(txn);
        // A drop takes the one write ticket and waits on the collection.
        let lm2 = lm.clone();
        let dropper = std::thread::spawn(move || {
            super::begin_operation();
            let owner = lm2.statement_owner();
            let _budget = secantus_core::deadline::arm(Some(2_000));
            let r = acquire_chain(
                &lm2,
                owner,
                &[
                    (Resource::Global, Mode::Ix),
                    (Resource::Collection("d.c".into()), Mode::X),
                ],
            );
            lm2.release(owner);
            r.is_ok()
        });
        while !lm
            .inner
            .lock()
            .unwrap()
            .heads
            .get(&coll)
            .is_some_and(|h| !h.queue.is_empty())
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        super::begin_operation();
        assert!(lm.acquire(txn, &Resource::Global, Mode::Ix).is_err());
        let e = super::take_ticket_error().unwrap();
        assert_eq!(
            (e.code, e.errmsg.as_str()),
            (
                24,
                "Unable to acquire ticket with mode '2' due to detected lock conflict for \
                 resource {Collection : d.c}"
            )
        );
        // The transaction aborts, and the drop goes through.
        lm.release(txn);
        assert!(dropper.join().unwrap());
    }
}
