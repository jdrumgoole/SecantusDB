//! Table locks, process-wide, held until the transaction that took them
//! ends: `LOCK TABLE`'s, and the ones an ordinary statement in a
//! transaction block takes -- ACCESS SHARE for a read, ROW EXCLUSIVE for a
//! write -- so a `LOCK ... IN ACCESS EXCLUSIVE MODE` waits for the
//! transactions that have read or written the table, as in PostgreSQL.
//!
//! The eight modes and their conflict table are PostgreSQL's (lock.c's
//! `LockConflicts`); a session never conflicts with itself. A wait that
//! closes a cycle of sessions waiting on each other is PostgreSQL's 40P01.
//! An autocommit statement holds its locks to the statement's end, as
//! PostgreSQL's implicit transaction does (RP-271).

use std::sync::{Condvar, Mutex};
use std::time::Duration;

pub const ACCESS_SHARE: i32 = 1;
pub const ROW_SHARE: i32 = 2;
pub const ROW_EXCLUSIVE: i32 = 3;
pub const SHARE_UPDATE_EXCLUSIVE: i32 = 4;
pub const SHARE: i32 = 5;
pub const ACCESS_EXCLUSIVE: i32 = 8;

/// What a relation lock is on (`LOCKTAG_RELATION`, whose first field is the
/// database's oid): a relation of one database of one store. Two databases,
/// or two servers in one process, can have relations of one name, and a lock
/// on one is nothing to the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub store: usize,
    pub db: String,
    pub table: String,
}

struct Hold {
    table: Tag,
    pid: i32,
    mode: i32,
}

struct Table {
    holds: Mutex<Vec<Hold>>,
    /// The sessions waiting, and on what: `(pid, table, mode)`.
    waiting: Mutex<Vec<(i32, Tag, i32)>>,
    released: Condvar,
}

fn table() -> &'static Table {
    static TABLE: std::sync::OnceLock<Table> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| Table {
        holds: Mutex::new(Vec::new()),
        waiting: Mutex::new(Vec::new()),
        released: Condvar::new(),
    })
}

/// Does lock mode `a` conflict with mode `b`?
fn modes_conflict(a: i32, b: i32) -> bool {
    // Row `m` lists the modes mode `m` conflicts with.
    const CONFLICTS: [&[i32]; 9] = [
        &[],
        &[8],
        &[7, 8],
        &[5, 6, 7, 8],
        &[4, 5, 6, 7, 8],
        &[3, 4, 6, 7, 8],
        &[3, 4, 5, 6, 7, 8],
        &[2, 3, 4, 5, 6, 7, 8],
        &[1, 2, 3, 4, 5, 6, 7, 8],
    ];
    CONFLICTS
        .get(a as usize)
        .is_some_and(|row| row.contains(&b))
}

fn conflicts(holds: &[Hold], table: &Tag, pid: i32, mode: i32) -> bool {
    holds
        .iter()
        .any(|h| h.table == *table && h.pid != pid && modes_conflict(mode, h.mode))
}

/// The holders of `table` (other than `pid`) that a lock of `mode` on it
/// conflicts with — whom a waiter for that lock really waits on.
fn blockers(holds: &[Hold], table: &Tag, pid: i32, mode: i32) -> Vec<i32> {
    let mut out: Vec<i32> = holds
        .iter()
        .filter(|h| h.table == *table && h.pid != pid && modes_conflict(mode, h.mode))
        .map(|h| h.pid)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Every hold: `(table, pid, mode)`, for `pg_locks`.
pub fn snapshot() -> Vec<(Tag, i32, i32)> {
    table()
        .holds
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|h| (h.table.clone(), h.pid, h.mode))
        .collect()
}

/// Every session waiting: `(table, pid, mode)`.
pub fn waiting() -> Vec<(Tag, i32, i32)> {
    table()
        .waiting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(p, t, m)| (t.clone(), *p, *m))
        .collect()
}

/// PostgreSQL's name for a lock mode, as `pg_locks.mode` shows it.
pub fn mode_name(mode: i32) -> &'static str {
    match mode {
        1 => "AccessShareLock",
        2 => "RowShareLock",
        3 => "RowExclusiveLock",
        4 => "ShareUpdateExclusiveLock",
        5 => "ShareLock",
        6 => "ShareRowExclusiveLock",
        7 => "ExclusiveLock",
        _ => "AccessExclusiveLock",
    }
}

/// Does `pid` hold `mode` on `table`?
pub fn holds(table_name: &Tag, pid: i32, mode: i32) -> bool {
    table()
        .holds
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|h| h.table == *table_name && h.pid == pid && h.mode == mode)
}

/// Wait until `mode` on `table` would not conflict with another session's
/// hold, then (when `take`) take it. With `nowait` a conflict is `Ok(false)`
/// at once rather than a wait. `cancelled` is polled while waiting.
#[allow(clippy::too_many_arguments)]
pub fn acquire<E>(
    table_name: &Tag,
    pid: i32,
    mode: i32,
    take: bool,
    nowait: bool,
    mut cancelled: impl FnMut() -> Result<(), E>,
    deadlock: impl Fn() -> E,
) -> Result<bool, E> {
    let t = table();
    let mut holds = t.holds.lock().unwrap_or_else(|e| e.into_inner());
    if conflicts(&holds, table_name, pid, mode) {
        if nowait {
            return Ok(false);
        }
        drop(holds);
        // Waiting blocks this thread, which may be a runtime worker: hand its
        // queued tasks to the others first, or the connection holding the
        // lock -- scheduled behind this one -- never runs to release it.
        let wait = || -> Result<std::sync::MutexGuard<'static, Vec<Hold>>, E> {
            let unwait = || {
                t.waiting
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|(w, _, _)| *w != pid);
            };
            t.waiting.lock().unwrap_or_else(|e| e.into_inner()).push((
                pid,
                table_name.clone(),
                mode,
            ));
            // The wait's edges register in the shared wait-for graph
            // (`lock_manager`), so a cycle is seen whatever lock kinds it
            // runs through; only real holder edges are ever registered.
            let guard =
                crate::lock_manager::WaitGuard::new(pid, crate::lock_manager::WaitKind::Relation);
            let mut holds = t.holds.lock().unwrap_or_else(|e| e.into_inner());
            let mut polls = 0u32;
            while conflicts(&holds, table_name, pid, mode) {
                guard.set(blockers(&holds, table_name, pid, mode));
                // PostgreSQL looks for a deadlock after `deadlock_timeout`
                // (1s) of waiting.
                if polls == 20 && guard.deadlocked() {
                    drop(holds);
                    unwait();
                    return Err(deadlock());
                }
                // ... and, finding an autovacuum worker in its way, cancels
                // it (`ProcSleep`'s "blocking autovacuum": "canceling
                // autovacuum task"), RP-1991.
                if polls == 20 {
                    for holder in blockers(&holds, table_name, pid, mode) {
                        crate::autovacuum::cancel_worker(holder);
                    }
                }
                polls += 1;
                let (guard_holds, _) = t
                    .released
                    .wait_timeout(holds, Duration::from_millis(50))
                    .unwrap_or_else(|e| e.into_inner());
                drop(guard_holds);
                if let Err(e) = cancelled() {
                    unwait();
                    return Err(e);
                }
                holds = t.holds.lock().unwrap_or_else(|e| e.into_inner());
            }
            unwait();
            Ok(holds)
        };
        holds = crate::blocking_wait(wait)?;
    }
    // A hold this session already has at this mode needs no second entry.
    if take
        && !holds
            .iter()
            .any(|h| h.table == *table_name && h.pid == pid && h.mode == mode)
    {
        holds.push(Hold {
            table: table_name.clone(),
            pid,
            mode,
        });
    }
    Ok(true)
}

/// At the end of a transaction, or at disconnect: every hold `pid` has.
/// No session waits on `pid` for a table once this returns
/// (`lock_manager::released`): a waiter records its edges while it holds
/// `holds`, so one recorded before the release is removed here, and one
/// after it no longer finds `pid`.
pub fn release(pid: i32) {
    let t = table();
    let mut holds = t.holds.lock().unwrap_or_else(|e| e.into_inner());
    let before = holds.len();
    holds.retain(|h| h.pid != pid);
    let changed = holds.len() != before;
    // A session is listed before it takes `holds` to wait, and waking none
    // is a system call too.
    if changed
        && !t
            .waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    {
        t.released.notify_all();
    }
    drop(holds);
    if changed {
        crate::lock_manager::released(pid, crate::lock_manager::WaitKind::Relation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_is_on_a_relation_of_one_database() {
        let tag = |store: usize, db: &str| Tag {
            store,
            db: db.into(),
            table: "a_lock_is_on".into(),
        };
        let nowait = |t: &Tag, pid| acquire::<()>(t, pid, 8, true, true, || Ok(()), || ());
        assert_eq!(nowait(&tag(1, "a"), -71), Ok(true));
        assert_eq!(nowait(&tag(1, "a"), -72), Ok(false));
        assert_eq!(nowait(&tag(1, "b"), -72), Ok(true));
        assert_eq!(nowait(&tag(2, "a"), -73), Ok(true));
        for pid in [-71, -72, -73] {
            release(pid);
        }
    }

    #[test]
    fn the_conflict_table_is_postgresqls() {
        // ACCESS SHARE only meets ACCESS EXCLUSIVE.
        assert!(modes_conflict(ACCESS_SHARE, ACCESS_EXCLUSIVE));
        assert!(!modes_conflict(ACCESS_SHARE, 7));
        // ROW EXCLUSIVE (a write) conflicts with SHARE and above, not with
        // itself -- two writers do not block each other at table level.
        assert!(!modes_conflict(ROW_EXCLUSIVE, ROW_EXCLUSIVE));
        assert!(modes_conflict(ROW_EXCLUSIVE, 5));
        // SHARE is self-compatible; SHARE ROW EXCLUSIVE is not.
        assert!(!modes_conflict(5, 5));
        assert!(modes_conflict(6, 6));
        // The table is symmetric.
        for a in 1..=8 {
            for b in 1..=8 {
                assert_eq!(modes_conflict(a, b), modes_conflict(b, a), "{a} vs {b}");
            }
        }
    }
}
