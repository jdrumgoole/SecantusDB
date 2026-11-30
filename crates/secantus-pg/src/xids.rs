//! Transaction ids, as `txid_current()` / `pg_current_xact_id()` and the
//! current snapshot report them (`secantus_pgplan::snapshots`), and as
//! `age(xid)` measures from.
//!
//! PostgreSQL's model, kept as PostgreSQL keeps it: one counter for the
//! cluster, an `xid8` of `epoch << 32 | xid`, that runs on across restarts.
//! A store starts where `initdb` leaves a cluster -- everything frozen at
//! xid 722 ([`FROZEN_XID`], `datfrozenxid` / `relfrozenxid`), the next xid
//! 723 -- and every transaction that asks for an xid takes the next one, so
//! `age(datfrozenxid)` grows over the store's life as it does on PostgreSQL
//! (whose autovacuum would freeze and advance it; nothing here does).
//!
//! The counter is persisted the way PostgreSQL's `nextXid` effectively is:
//! in blocks. A block of [`BLOCK`] xids is reserved in the store
//! (`__sql_xid__`) before any of it is handed out, and a restart resumes at
//! the end of the last reservation, so an xid is never handed out twice,
//! though one run's unused remainder is skipped.
//!
//! An xid is assigned to a session's open transaction the first time one is
//! asked for, and released when the transaction ends. A snapshot follows
//! PostgreSQL's `GetSnapshotData`: `xmax` is one past the latest completed
//! xid, `xip` the xids other sessions hold that are below it, `xmin` the
//! least of those (or `xmax`). The session's own xid is not in its
//! snapshot.
//!
//! A subtransaction has an xid of its own from its first write
//! (`AssignTransactionId`, its parents' assigned first), which its rows
//! carry as `xmin`. It is in progress until the subtransaction aborts or
//! the whole transaction ends: a released one's passes to its parent's
//! children (`AtSubCommit_childXids`). `xact.rs` says when each starts,
//! commits and aborts.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use secantus_pgplan::snapshots::XidOp;
use secantus_storage::Storage;

/// `datfrozenxid` after `initdb`, and so here for good.
pub const FROZEN_XID: u32 = 722;

/// How many xids one write to the store reserves.
const BLOCK: u64 = 8192;

/// Where the reservation lives: a collection no catalog names, in the
/// cluster's own database.
const XID_DB: &str = "postgres";
const XID_COLLECTION: &str = "__sql_xid__";

/// One store's counter. Each store is its own cluster, so two servers in one
/// process (the embedded handle, a test) count apart. The store is held
/// WEAKLY: this table must never keep a store open past its server's
/// shutdown, or the close-checkpoint would not run.
struct Cluster {
    storage: Weak<Storage>,
    next: u64,
    /// The first xid the store has NOT reserved.
    reserved: u64,
    latest_completed: u64,
    running: HashMap<i32, u64>,
    /// Each backend's subtransactions, where it has had any.
    subs: HashMap<i32, Subs>,
    /// Each running transaction's command counter: `(current command id,
    /// whether a row write used it)`. PostgreSQL's `currentCommandId`.
    commands: HashMap<i32, (u32, bool)>,
    /// The xmin of the snapshot a REPEATABLE READ or SERIALIZABLE
    /// transaction keeps (`MyProc->xmin`), by backend: what it may still
    /// read holds back the removal horizon.
    snapshots: HashMap<i32, u64>,
}

/// A transaction level's xid, if it has one, and its committed children's
/// (`childXids`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LevelXids {
    pub xid: Option<u64>,
    pub children: Vec<u64>,
}

/// A transaction's subtransactions: the open ones, outermost first, and
/// the top level's committed children.
#[derive(Default)]
struct Subs {
    top_children: Vec<u64>,
    open: Vec<LevelXids>,
    /// How many of the innermost `open` have aborted, their xids ended,
    /// and wait to be cleaned up.
    aborted: usize,
}

impl Subs {
    /// The xids among them still in progress.
    fn in_progress(&self) -> impl Iterator<Item = u64> + '_ {
        let live = self.open.len() - self.aborted;
        self.top_children.iter().copied().chain(
            self.open[..live]
                .iter()
                .flat_map(|l| l.xid.into_iter().chain(l.children.iter().copied())),
        )
    }
}

/// The clusters by their store's address.
fn clusters() -> &'static Mutex<HashMap<usize, Cluster>> {
    static C: OnceLock<Mutex<HashMap<usize, Cluster>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(storage: &Arc<Storage>) -> usize {
    Arc::as_ptr(storage) as usize
}

thread_local! {
    /// The store of the session whose statement this thread is planning.
    static CURRENT: Cell<usize> = const { Cell::new(0) };
}

/// The store the statements planned on this thread belong to, set beside
/// the session pid (`snapshots::set_session_pid`).
pub fn set_current(storage: &Arc<Storage>) {
    CURRENT.with(|c| c.set(key(storage)));
}

/// The xid everything is frozen at (`datfrozenxid`, `relfrozenxid`).
pub fn frozen_xid() -> u32 {
    FROZEN_XID
}

/// Record that xids below `upto` may be handed out.
fn reserve(storage: &Storage, upto: u64) -> Result<(), String> {
    let upto = i64::try_from(upto).map_err(|_| "transaction ids are exhausted".to_string())?;
    storage
        .outside_user_transaction(|| {
            storage.update_matching(
                XID_DB,
                XID_COLLECTION,
                &bson::doc! { "_id": "next" },
                &bson::doc! { "$set": { "reserved": upto } },
                false,
                true,
                &[],
                &secantus_core::vars::Vars::new(),
                None,
                None,
                false,
            )
        })
        .map(|_| ())
        .map_err(|e| format!("could not reserve transaction ids: {e}"))
}

/// Resume `storage`'s counter where its last reservation ended (or at 723
/// for a store that has none), reserve the first block, and install the
/// hook the planner asks through.
pub fn install(storage: &Arc<Storage>) -> Result<(), String> {
    let found = storage
        .find_matching(XID_DB, XID_COLLECTION, &bson::doc! { "_id": "next" })
        .map_err(|e| format!("could not read the transaction id counter: {e}"))?;
    let next = match found.first() {
        Some(raw) => {
            let doc = secantus_core::bsondoc::from_bytes(raw)
                .map_err(|e| format!("could not decode the transaction id counter: {e}"))?;
            match doc.get("reserved") {
                Some(bson::Bson::Int64(n)) => u64::try_from(*n).unwrap_or(0),
                Some(bson::Bson::Int32(n)) => u64::try_from(*n).unwrap_or(0),
                _ => 0,
            }
            .max(u64::from(FROZEN_XID) + 1)
        }
        None => u64::from(FROZEN_XID) + 1,
    };
    reserve(storage, next + BLOCK)?;
    let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    // A store whose server has gone is dropped from the table; its
    // address may be reused by the next one.
    all.retain(|_, c| c.storage.strong_count() > 0);
    all.insert(
        key(storage),
        Cluster {
            storage: Arc::downgrade(storage),
            next,
            reserved: next + BLOCK,
            latest_completed: next - 1,
            running: HashMap::new(),
            subs: HashMap::new(),
            commands: HashMap::new(),
            snapshots: HashMap::new(),
        },
    );
    secantus_pgplan::snapshots::set_xid_hook(answer);
    Ok(())
}

/// The next xid, reserving another block first when this one is used up.
fn take(c: &mut Cluster) -> u64 {
    let xid = c.next;
    c.next += 1;
    if xid >= c.reserved {
        if let Some(storage) = c.storage.upgrade() {
            match reserve(&storage, xid + BLOCK) {
                Ok(()) => c.reserved = xid + BLOCK,
                // The xid is still unique in this run; only a restart could
                // hand it out again. Said, not dropped.
                Err(e) => eprintln!("secantusd-pg: {e}"),
            }
        }
    }
    xid
}

/// `AssignTransactionId` for the innermost level of `pid`'s transaction:
/// every level above it that has none is given its xid first, so a child's
/// always follows its parent's. Answers the innermost level's.
fn assign(c: &mut Cluster, pid: i32) -> u64 {
    let top = assign_top(c, pid);
    let depth = c.subs.get(&pid).map_or(0, |s| s.open.len());
    let mut innermost = top;
    for i in 0..depth {
        let has = c.subs.get(&pid).and_then(|s| s.open[i].xid);
        innermost = match has {
            Some(xid) => xid,
            None => {
                let xid = take(c);
                if let Some(s) = c.subs.get_mut(&pid) {
                    s.open[i].xid = Some(xid);
                }
                xid
            }
        };
    }
    innermost
}

/// The top-level xid of `pid`'s transaction, given one if it has none.
fn assign_top(c: &mut Cluster, pid: i32) -> u64 {
    match c.running.get(&pid) {
        Some(x) => *x,
        None => {
            let xid = take(c);
            c.running.insert(pid, xid);
            xid
        }
    }
}

fn answer(pid: i32, op: XidOp) -> Option<String> {
    let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    let c = all.get_mut(&CURRENT.with(Cell::get))?;
    match op {
        // `GetTopFullTransactionId`: the top level's, in a subtransaction
        // too.
        XidOp::Assign => Some(assign_top(c, pid).to_string()),
        XidOp::IfAssigned => c.running.get(&pid).map(u64::to_string),
        XidOp::Stable => Some(c.running.get(&pid).copied().unwrap_or(c.next).to_string()),
        XidOp::Snapshot => {
            let xmax = c.latest_completed + 1;
            let mut xip: Vec<u64> = c
                .running
                .iter()
                .filter(|(p, x)| **p != pid && **x < xmax)
                .map(|(_, x)| *x)
                .collect();
            xip.sort_unstable();
            let xmin = xip.first().copied().unwrap_or(xmax);
            let list: Vec<String> = xip.iter().map(u64::to_string).collect();
            Some(format!("{xmin}:{xmax}:{}", list.join(",")))
        }
    }
}

/// `pid`'s transaction on `storage` ended: its xid, if it had one, is
/// complete. Two servers in one process can share a pid, so the store says
/// whose.
pub fn end(storage: &Arc<Storage>, pid: i32) {
    let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = all.get_mut(&key(storage)) {
        if let Some(xid) = c.running.remove(&pid) {
            c.latest_completed = c.latest_completed.max(xid);
        }
        if let Some(subs) = c.subs.remove(&pid) {
            if let Some(last) = subs.in_progress().max() {
                c.latest_completed = c.latest_completed.max(last);
            }
        }
        c.commands.remove(&pid);
        c.snapshots.remove(&pid);
    }
}

/// `StartSubTransaction`: `pid`'s transaction goes one level deeper. The
/// new level has no xid until it writes.
pub fn start_sub(storage: &Arc<Storage>, pid: i32) {
    let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = all.get_mut(&key(storage)) {
        c.subs
            .entry(pid)
            .or_default()
            .open
            .push(LevelXids::default());
    }
}

/// `CommitSubTransaction`: the innermost level's xid and its children
/// become its parent's children, and stay in progress.
pub fn commit_sub(storage: &Arc<Storage>, pid: i32) {
    let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    let Some(subs) = all
        .get_mut(&key(storage))
        .and_then(|c| c.subs.get_mut(&pid))
    else {
        return;
    };
    let Some(level) = subs.open.pop() else {
        return;
    };
    if let Some(xid) = level.xid {
        let parent = match subs.open.last_mut() {
            Some(l) => &mut l.children,
            None => &mut subs.top_children,
        };
        parent.push(xid);
        parent.extend(level.children);
    }
}

/// `AbortSubTransaction`: the innermost level's xid and its children's are
/// complete (`XidCacheRemoveRunningXids`). The level keeps its xid until
/// [`cleanup_sub`].
pub fn abort_sub(storage: &Arc<Storage>, pid: i32) {
    let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = all.get_mut(&key(storage)) else {
        return;
    };
    let Some(subs) = c.subs.get_mut(&pid) else {
        return;
    };
    let live = subs.open.len() - subs.aborted;
    let Some(level) = live.checked_sub(1).and_then(|i| subs.open.get_mut(i)) else {
        return;
    };
    let last = level.children.drain(..).chain(level.xid).max();
    subs.aborted += 1;
    if let Some(last) = last {
        c.latest_completed = c.latest_completed.max(last);
    }
}

/// `CleanupSubTransaction`: the innermost level, aborted, is gone.
pub fn cleanup_sub(storage: &Arc<Storage>, pid: i32) {
    let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(subs) = all
        .get_mut(&key(storage))
        .and_then(|c| c.subs.get_mut(&pid))
    {
        subs.open.pop();
        subs.aborted = subs.aborted.saturating_sub(1);
    }
}

/// `pid`'s transaction's subtransactions' xids still in progress: with its
/// top-level one, what `TransactionIdIsCurrentTransactionId` takes as its
/// own.
pub fn sub_xids(storage: &Arc<Storage>, pid: i32) -> Vec<u64> {
    let all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    all.get(&key(storage))
        .and_then(|c| c.subs.get(&pid))
        .map(|s| s.in_progress().collect())
        .unwrap_or_default()
}

/// Each level of `pid`'s transaction, the top one first, with its xids.
pub fn levels(storage: &Arc<Storage>, pid: i32) -> Vec<LevelXids> {
    let all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = all.get(&key(storage)) else {
        return Vec::new();
    };
    let subs = c.subs.get(&pid);
    let mut out = vec![LevelXids {
        xid: c.running.get(&pid).copied(),
        children: subs.map(|s| s.top_children.clone()).unwrap_or_default(),
    }];
    out.extend(subs.into_iter().flat_map(|s| s.open.iter().cloned()));
    out
}

/// `pid`'s current command id, and whether a row write used it.
pub fn command(storage: &Arc<Storage>, pid: i32) -> (u32, bool) {
    let all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    all.get(&key(storage))
        .and_then(|c| c.commands.get(&pid).copied())
        .unwrap_or_default()
}

/// Every running (assigned, not completed) xid on this store's cluster,
/// with its backend: `(pid, xid)`, sorted, a backend's top-level xid before
/// its subtransactions' — `pg_locks`' granted transactionid rows.
pub fn running() -> Vec<(i32, u64)> {
    let all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<(i32, u64)> = all
        .get(&CURRENT.with(Cell::get))
        .map(|c| {
            let top = c.running.iter().map(|(p, x)| (*p, *x));
            let subs = c
                .subs
                .iter()
                .flat_map(|(p, s)| s.in_progress().map(move |x| (*p, x)));
            top.chain(subs).collect()
        })
        .unwrap_or_default();
    out.sort_unstable();
    out
}

/// `pid`'s transaction keeps the snapshot it is taking now (REPEATABLE
/// READ, SERIALIZABLE): its xmin -- the oldest xid another session still
/// runs, or one past the latest completed -- is held until the transaction
/// ends. A snapshot already held is kept.
pub fn hold_snapshot(storage: &Arc<Storage>, pid: i32) {
    let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = all.get_mut(&key(storage)) {
        let xmin = c
            .running
            .iter()
            .filter(|(p, _)| **p != pid)
            .map(|(_, x)| *x)
            .min()
            .unwrap_or(c.latest_completed + 1);
        c.snapshots.entry(pid).or_insert(xmin);
    }
}

/// The removal horizon (`GlobalVisState`'s): the oldest xid a running
/// transaction holds, or a kept snapshot's xmin, or else one past the
/// latest completed. A tuple deleted by a transaction before it no running
/// transaction can see.
pub fn horizon() -> u64 {
    let all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    horizon_in(all.get(&CURRENT.with(Cell::get)))
}

fn horizon_in(c: Option<&Cluster>) -> u64 {
    let Some(c) = c else {
        return u64::from(FROZEN_XID) + 1;
    };
    c.running
        .values()
        .chain(c.snapshots.values())
        .copied()
        .min()
        .unwrap_or(c.latest_completed + 1)
        .min(c.latest_completed + 1)
}

/// The xids still running on `store` (its address), and its removal
/// horizon ([`horizon`]), whichever store this thread last planned for.
pub(crate) fn visibility(store: usize) -> (std::collections::HashSet<u64>, u64) {
    let all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    let c = all.get(&store);
    let running = c
        .map(|c| {
            let subs = c.subs.values().flat_map(Subs::in_progress);
            c.running.values().copied().chain(subs).collect()
        })
        .unwrap_or_default();
    (running, horizon_in(c))
}

/// The xid a catalog row `pid` writes or deletes on `store` (its address)
/// is stamped with: its innermost level's, assigned now if it has none
/// (`GetCurrentTransactionId`). Its command id is not touched: the command
/// ids DDL takes are counted apart (RP-1419). `None` for a store with no
/// cluster.
pub(crate) fn catalog_writer(store: usize, pid: i32) -> Option<u64> {
    let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    all.get_mut(&store).map(|c| assign(c, pid))
}

/// What a row write of `pid`'s transaction stamps: its innermost level's
/// xid -- assigned now if it has none (`GetCurrentTransactionId`) -- and its command id (`cmin`: its transaction's current one, marked
/// used), under one hold of the clusters and
/// without the hook's text (every written row asks, RP-014).
pub fn writer(storage: &Arc<Storage>, pid: i32) -> (Option<u64>, u32) {
    let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    let xid = all
        .get_mut(&CURRENT.with(Cell::get))
        .map(|c| assign(c, pid));
    let cid = match all.get_mut(&key(storage)) {
        Some(c) => {
            let entry = c.commands.entry(pid).or_insert((0, false));
            entry.1 = true;
            entry.0
        }
        None => 0,
    };
    (xid, cid)
}

/// A statement of `pid`'s transaction ended, having consumed `n` command
/// ids (`CommandCounterIncrement`): a row write the one it used.
pub fn advance_command(storage: &Arc<Storage>, pid: i32, n: u32) {
    if n == 0 {
        return;
    }
    let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = all.get_mut(&key(storage)) {
        let entry = c.commands.entry(pid).or_insert((0, false));
        entry.0 += n;
        entry.1 = false;
    }
}

/// `pid`'s snapshot as `GetSnapshotData` would take it now: `(xmin, xmax,
/// xip)`, the session's own xid not among them.
pub fn snapshot_of(storage: &Arc<Storage>, pid: i32) -> (u64, u64, Vec<u64>) {
    let all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = all.get(&key(storage)) else {
        return (0, 0, Vec::new());
    };
    let xmax = c.latest_completed + 1;
    let mut xip: Vec<u64> = c
        .running
        .iter()
        .filter(|(p, x)| **p != pid && **x < xmax)
        .map(|(_, x)| *x)
        .collect();
    xip.sort_unstable();
    let xmin = xip.first().copied().unwrap_or(xmax);
    (xmin, xmax, xip)
}

/// The cluster's next xid (`ShmemVariableCache->nextXid`).
pub fn next_xid(storage: &Arc<Storage>) -> u64 {
    let all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    all.get(&key(storage)).map_or(0, |c| c.next)
}

/// `pid`'s transaction's xid, if it has been given one.
pub fn xid_of(storage: &Arc<Storage>, pid: i32) -> Option<u64> {
    let all = clusters().lock().unwrap_or_else(|e| e.into_inner());
    all.get(&key(storage))?.running.get(&pid).copied()
}

/// `pid`'s transaction takes a new snapshot (a DEFERRABLE transaction's
/// retry): the xmin it holds is the new one's.
pub fn rehold_snapshot(storage: &Arc<Storage>, pid: i32) {
    {
        let mut all = clusters().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = all.get_mut(&key(storage)) {
            c.snapshots.remove(&pid);
        }
    }
    hold_snapshot(storage, pid);
}
