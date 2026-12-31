//! Sessions waiting for another transaction's row: a READ COMMITTED block
//! whose write collided with a row another transaction holds waits for the
//! writers that may hold it (see `rerun_after_conflict` in `lib.rs`), and a
//! wait that closes a cycle is PostgreSQL's 40P01.
//!
//! WiredTiger does not say which transaction holds a row, so each session
//! REGISTERS the shared row set of its open transaction (`register`, when a
//! transaction handle is opened). The storage fills that set as each row is
//! written -- inside a statement still running, in an autocommit statement's
//! own transaction, by triggers and FK cascades, and for the `_id` index key
//! an INSERT claims (`secantus_storage::ID_KEY_ROW_SUFFIX`) -- and empties it
//! when the transaction ends. The row a write conflict was on is the row the
//! colliding statement last wrote (`secantus_storage::last_row_written`). The
//! waiter waits on the session(s) holding THAT row, as PostgreSQL waits on
//! its single blocker, and only those edges enter the deadlock check, so a
//! cycle is reported only when it is real. A row no registered session holds
//! (a prepared transaction's, or the MongoDB server's) gives no edge: the
//! waiter retries on the old schedule without a deadlock verdict. As in
//! PostgreSQL the cycle is checked ONCE, `deadlock_timeout` (1s) after the
//! wait began, so of two sessions closing a cycle it is the one whose timer
//! fires first that fails.

use std::collections::HashMap;
use std::sync::Mutex;

use secantus_storage::{HeldRows, WrittenRow};

/// `session -> the row set of its open transaction`.
type Holders = Mutex<HashMap<i32, HeldRows>>;

fn holders() -> &'static Holders {
    static HOLDERS: std::sync::OnceLock<Holders> = std::sync::OnceLock::new();
    HOLDERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `pid`'s open transaction is the one whose rows are `rows`.
pub fn register(pid: i32, rows: HeldRows) {
    holders()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pid, rows);
}

/// Has `pid`'s open transaction written a row of a collection `pred`
/// accepts? (`false` with no transaction registered.)
pub fn wrote_collection(pid: i32, pred: impl Fn(&str, &str) -> bool) -> bool {
    let held = holders()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&pid)
        .cloned();
    held.is_some_and(|h| {
        h.lock()
            .unwrap_or_else(|e| e.into_inner())
            .collections
            .iter()
            .any(|(db, coll)| pred(db, coll))
    })
}

/// Does an open transaction of a session other than `pid` hold a row of
/// `(db, coll)`?
pub fn others_hold_rows_of(pid: i32, db: &str, coll: &str) -> bool {
    let map = holders().lock().unwrap_or_else(|e| e.into_inner());
    map.iter().filter(|(p, _)| **p != pid).any(|(_, h)| {
        let h = h.lock().unwrap_or_else(|e| e.into_inner());
        h.collections.iter().any(|(d, c)| d == db && c == coll)
            || h.moving.iter().any(|(d, c, _)| d == db && c == coll)
    })
}

/// Take `row` for the transaction whose rows are `me`, unless another
/// session's open transaction holds it
/// ([`secantus_storage::RowClaim`]).
pub fn claim(row: &WrittenRow, me: &HeldRows) -> bool {
    // Held throughout, so that of two sessions claiming one key one gets it.
    let map = holders().lock().unwrap_or_else(|e| e.into_inner());
    let store = me.lock().unwrap_or_else(|e| e.into_inner()).store;
    let taken = map
        .values()
        .filter(|h| !std::sync::Arc::ptr_eq(h, me))
        .any(|h| {
            let h = h.lock().unwrap_or_else(|e| e.into_inner());
            h.store == store && (h.rows.contains(row) || h.moving.contains(row))
        });
    if !taken {
        me.lock()
            .unwrap_or_else(|e| e.into_inner())
            .rows
            .insert(row.clone());
    }
    !taken
}

/// `pid`'s transaction ended: it holds no rows, and no session waits on
/// it for one (`lock_manager::released`) once this returns -- before the
/// COMMIT or ROLLBACK answers, as in PostgreSQL.
pub fn forget(pid: i32) {
    holders()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&pid);
    crate::lock_manager::released(pid, crate::lock_manager::WaitKind::TransactionId);
}

/// The lock strength the row wait of this thread is for: a statement that
/// raises a conflict sets it (`set_wait_strength`) and the wait reads it
/// once (`take_wait_strength`). A plain write's wait is FOR NO KEY UPDATE.
type Strength = secantus_pgplan::RowLockStrength;

/// What a session wants of a row another transaction holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// To lock it.
    Lock(Strength),
    /// To know whether it stays: `ON CONFLICT DO NOTHING` waits for a
    /// transaction that has changed the row and not for one that has only
    /// locked it, as `check_exclusion_or_unique_constraint` does for the xid
    /// a dirty snapshot (`HeapTupleSatisfiesDirty`) reports.
    Outcome,
}

impl From<Strength> for Want {
    fn from(s: Strength) -> Self {
        Want::Lock(s)
    }
}

/// A conflict an `ON CONFLICT` arbiter met: the statement chose no row of its
/// own, so its reads show none in a newer version when it is run again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArbiterWait {
    /// With a row another transaction may hold.
    Row,
    /// With one changed since the statement's snapshot: nothing to wait for.
    Stale,
}

thread_local! {
    static WAIT_STRENGTH: std::cell::Cell<Option<Want>> = const { std::cell::Cell::new(None) };
    static ARBITER: std::cell::Cell<Option<ArbiterWait>> = const { std::cell::Cell::new(None) };
}

/// Set or clear what [`take_arbiter_wait`] answers.
pub fn set_arbiter_wait(w: Option<ArbiterWait>) {
    ARBITER.with(|a| a.set(w));
}

pub fn arbiter_wait() -> Option<ArbiterWait> {
    ARBITER.with(std::cell::Cell::get)
}

/// Was the conflict about to be waited for an `ON CONFLICT` arbiter's?
pub fn take_arbiter_wait() -> Option<ArbiterWait> {
    ARBITER.with(std::cell::Cell::take)
}

/// The next row wait of this thread is for `want`.
pub fn set_wait_strength(want: impl Into<Want>) {
    let want = want.into();
    WAIT_STRENGTH.with(|w| w.set(Some(want)));
}

/// The strength the current row wait is for (see `set_wait_strength`).
pub fn wait_strength() -> Want {
    WAIT_STRENGTH
        .with(std::cell::Cell::get)
        .unwrap_or(Want::Lock(
            if secantus_storage::share_locks::key_write_now() {
                Strength::Update
            } else {
                Strength::NoKeyUpdate
            },
        ))
}

/// The row wait is over.
pub fn clear_wait_strength() {
    WAIT_STRENGTH.with(|w| w.set(None));
}

/// Does a transaction holding `h` hold `row` in a mode a lock of `want`
/// conflicts with? PostgreSQL's row-lock conflict table: KEY SHARE
/// conflicts only with UPDATE; SHARE with NO KEY UPDATE and UPDATE; NO KEY
/// UPDATE with SHARE and up; UPDATE with everything. A written row is held
/// FOR NO KEY UPDATE, or FOR UPDATE when the write was a key-strength one.
fn conflicts(h: &secantus_storage::Held, row: &WrittenRow, want: Want) -> bool {
    use secantus_storage::share_locks::ShareMode;
    let Want::Lock(want) = want else {
        return h.changes(row);
    };
    let shared = h.shared.get(row).copied();
    // A row of a transaction moving onto a new WiredTiger transaction is
    // held throughout the move, whatever the mode.
    if h.moving.contains(row) {
        return true;
    }
    match want {
        Strength::KeyShare => h.key_rows.contains(row),
        Strength::Share => h.rows.contains(row),
        Strength::NoKeyUpdate => h.rows.contains(row) || shared == Some(ShareMode::Share),
        Strength::Update => h.rows.contains(row) || shared.is_some(),
    }
}

/// The sessions other than `pid` whose open transaction holds `row` in a
/// mode that `want` waits for.
pub fn holders_in_mode(row: &WrittenRow, pid: i32, want: impl Into<Want>) -> Vec<i32> {
    let want = want.into();
    let map = holders().lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<i32> = map
        .iter()
        .filter(|(p, rows)| {
            **p != pid && conflicts(&rows.lock().unwrap_or_else(|e| e.into_inner()), row, want)
        })
        .map(|(p, _)| *p)
        .collect();
    out.sort_unstable();
    out
}

/// The sessions other than `pid` holding a write lock on some table.
pub fn writers_other_than(pid: i32) -> Vec<i32> {
    let mut out: Vec<i32> = crate::table_locks::snapshot()
        .into_iter()
        .filter(|(_, p, mode)| *p != pid && *mode >= crate::table_locks::ROW_EXCLUSIVE)
        .map(|(_, p, _)| p)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// A registered wait; dropping it ends the wait. The edges live in the
/// shared wait-for graph (`lock_manager`), so a cycle is seen whatever
/// lock kinds it runs through.
pub struct Waiting {
    guard: crate::lock_manager::WaitGuard,
}

impl Waiting {
    pub fn new(pid: i32) -> Self {
        Self {
            guard: crate::lock_manager::WaitGuard::new(
                pid,
                crate::lock_manager::WaitKind::TransactionId,
            ),
        }
    }

    /// Read whom `pid` waits on with `holders` and record it in one step
    /// (`lock_manager::WaitGuard::set_with`); returns the holders.
    pub fn set_with(&self, holders: impl FnOnce() -> Vec<i32>) -> Vec<i32> {
        self.guard.set_with(holders)
    }

    /// Does this wait close a cycle: a session it waits on waiting, directly
    /// or not, on it?
    pub fn deadlocked(&self) -> bool {
        self.guard.deadlocked()
    }
}
