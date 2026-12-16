//! The locker of mongod's index build thread (`IndexBuildsCoordinatorMongod`),
//! modelled by the lock acquisitions it makes (RM-1104).
//!
//! mongod runs an index build on a thread of its own, whose `Slow query` line
//! carries that thread's `locks`, `flowControl`, `queues.execution`,
//! `numYields` and `numInterruptChecks`. All of them fall out of the locks
//! the thread takes, so this models those and derives the rest the way
//! mongod's `Locker` does (r8.2.11, `locker.cpp`):
//!
//! - every grant is counted in the locker's statistics, and a grant that is
//!   not left waiting makes one interrupt check (`Locker::_lockBegin`:
//!   `checkForInterruptNoAssert`), unless the operation holds an
//!   `UninterruptibleLockGuard`;
//! - the outermost global lock takes an execution ticket (an admission), and
//!   a global `IX` also takes a flow control ticket
//!   (`Locker::getFlowControlTicket`); a lock taken beneath another takes
//!   none;
//! - `AutoGetCollection` takes the replication state transition lock, the
//!   global lock, the database lock and the collection lock, in that order,
//!   in the intent of the collection's mode;
//! - a yield of the collection scan lets those go and takes them again.
//!
//! The stages follow `IndexBuildsCoordinator::_runIndexBuildInner`. Their
//! lock sets were measured with `currentOp` at the build's failpoints on
//! mongod 8.2.11 (twelve documents, one index): which construct takes which
//! grant inside a stage is read from the source where it could be and from
//! the sums where it could not, and says so beside each stage.

use bson::Document;

use crate::lock_manager::{render_locks, LockRows, Mode};

const RSTL: &str = "ReplicationStateTransition";

/// What the build thread's line prints.
#[derive(Debug, Clone)]
pub(crate) struct BuildLine {
    pub checks: i64,
    pub locks: Document,
    pub flow_control: i64,
    pub admissions: i64,
    pub yields: i64,
}

/// The build thread's locker.
#[derive(Debug, Default)]
pub(crate) struct BuildLocker {
    /// A standalone's build: no vote, no `config.system.indexBuilds` entry
    /// and no oplog, so no wait for the majority point either.
    standalone: bool,
    rows: LockRows,
    flow_control: i64,
    admissions: i64,
    yields: i64,
}

/// Where in an `AutoGetCollection` a grant makes no interrupt check, as
/// under an `UninterruptibleLockGuard`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unchecked {
    None,
    Rstl,
    Collection,
}

thread_local! {
    /// Whether the build this thread last ran failed in a way whose
    /// command line counts its interrupt checks as mongod's does.
    static FAILURE_COUNTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Note whether the build this thread runs next, if it fails, is one whose
/// command line counts its checks (a scan that met a document it cannot make
/// keys of: 20 under `w: 1`, as for a duplicate key at the commit).
pub(crate) fn set_failure_counted(counted: bool) {
    FAILURE_COUNTED.with(|c| c.set(counted));
}

/// See [`set_failure_counted`].
pub(crate) fn failure_counted() -> bool {
    FAILURE_COUNTED.with(|c| c.get())
}

impl BuildLocker {
    pub(crate) fn new(standalone: bool) -> Self {
        BuildLocker {
            standalone,
            ..Self::default()
        }
    }

    fn grant(&mut self, kind: &'static str, mode: Mode, checked: bool) {
        match self.rows.iter_mut().find(|r| r.0 == kind && r.1 == mode) {
            Some(row) => row.2 += 1,
            None => self.rows.push((kind, mode, 1, 0)),
        }
        // The server's own statistics (`serverStatus.locks`) count every
        // thread's grants.
        crate::lock_manager::note_server_grant(kind, mode);
        if checked {
            secantus_core::deadline::count_build_checks(1);
        }
    }

    /// `AutoGetCollection(opCtx, nss, mode)`: the replication state
    /// transition lock, then the global, database and collection locks.
    /// `nested`: taken beneath a global lock the thread already holds, so it
    /// takes no tickets.
    fn auto_get_collection(&mut self, mode: Mode, nested: bool, unchecked: Unchecked) {
        let intent = if mode == Mode::Is { Mode::Is } else { Mode::Ix };
        self.grant(RSTL, Mode::Ix, unchecked != Unchecked::Rstl);
        self.grant("Global", intent, true);
        self.grant("Database", intent, true);
        self.grant("Collection", mode, unchecked != Unchecked::Collection);
        if !nested {
            self.admissions += 1;
            if intent == Mode::Ix {
                self.flow_control += 1;
            }
        }
    }

    /// An interrupt check that is not a lock grant.
    fn check(&mut self, n: i64) {
        secantus_core::deadline::count_build_checks(n);
    }

    /// The build's setup, up to `hangBeforeBuildingIndex` (measured: 12 grants
    /// and one more check, 13): the collection taken exclusively
    /// (`_setUpIndexBuild`), the build's entry in `config.system.indexBuilds`
    /// beneath it, and a read of the oplog's position for the optime the
    /// interceptors are set at (the replication state transition lock, a
    /// global and database `IS` and the oplog's own lock).
    pub(crate) fn set_up(&mut self) {
        self.auto_get_collection(Mode::X, false, Unchecked::None);
        if !self.standalone {
            self.auto_get_collection(Mode::Ix, true, Unchecked::None);
            self.grant(RSTL, Mode::Ix, true);
            self.grant("Global", Mode::Is, true);
            self.grant("Database", Mode::Is, true);
            self.grant("oplog", Mode::Is, true);
        }
        self.check(1);
    }

    /// The scan's start (`_scanCollectionAndInsertSortedKeysIntoIndex`): the
    /// collection under an intent exclusive lock and, before it, the wait for
    /// the last optime before the interceptors to be majority committed
    /// (`_awaitLastOpTimeBeforeInterceptorsMajorityCommitted`), which checks
    /// twice when it has to wait and not at all when the point is already
    /// there. mongod's majority point is its journal flusher's, which moves
    /// every 100 ms: whether the build waits is a race it runs against that
    /// clock, 73 against 71 on a build of twelve documents (RM-1104).
    pub(crate) fn scan_start(&mut self, waited: bool) {
        if waited {
            self.check(2);
        }
        self.auto_get_collection(Mode::Ix, false, Unchecked::None);
    }

    /// One yield of the scan, every thousand documents: the locks go and are
    /// taken again (measured: 4 grants, a ticket and one `numYields`).
    pub(crate) fn scan_yield(&mut self) {
        self.yields += 1;
        self.auto_get_collection(Mode::Ix, false, Unchecked::None);
    }

    /// The first drain of the writes made meanwhile, under an intent lock
    /// (`_insertKeysFromSideTablesWithoutBlockingWrites`; 4 grants and one
    /// more check).
    pub(crate) fn first_drain(&mut self) {
        self.auto_get_collection(Mode::Ix, false, Unchecked::None);
        self.check(1);
    }

    /// The vote for commit readiness (`_signalPrimaryForCommitReadiness`),
    /// which runs `voteCommitIndexBuild` in process: an intent shared
    /// collection, the replication state transition lock and a `Mutex` once
    /// more, and 7 checks of the command's own (measured, 13 in all).
    pub(crate) fn vote(&mut self) {
        if self.standalone {
            return;
        }
        self.auto_get_collection(Mode::Is, false, Unchecked::None);
        self.grant(RSTL, Mode::Ix, true);
        self.grant("Mutex", Mode::Is, true);
        self.check(7);
    }

    /// The drain once the vote is in, before the commit action
    /// (`_drainSideWritesUntilNextActionIsAvailable`): the same intent lock,
    /// of which 3 of the 4 grants check (measured).
    pub(crate) fn second_drain(&mut self) {
        if self.standalone {
            // Nothing to wait for before it (measured: 4 grants and one
            // more check, all of them checking).
            self.auto_get_collection(Mode::Ix, false, Unchecked::None);
            self.check(1);
            return;
        }
        self.auto_get_collection(Mode::Ix, false, Unchecked::Rstl);
    }

    /// The commit (`_insertKeysFromSideTablesAndCommit`): the collection
    /// exclusively, the build's entry in `config.system.indexBuilds` beneath
    /// it, and the final writes that run under an `UninterruptibleLockGuard`
    /// (8 grants, 7 checks).
    pub(crate) fn commit(&mut self) {
        self.auto_get_collection(Mode::X, false, Unchecked::None);
        self.auto_get_collection(Mode::Ix, true, Unchecked::Collection);
    }

    /// As the build unregisters: its last check, and the execution ticket
    /// its statistics are read under (the global `IS` mongod takes for its
    /// line, RM-299), which the line counts as an admission and not as a
    /// grant.
    pub(crate) fn unregister(&mut self) {
        self.check(1);
        self.admissions += 1;
    }

    /// A scan that stops at a document it cannot index (parallel arrays):
    /// the scan's first check, the document's own and the failure's, 3 in
    /// all beside the one each earlier document made.
    pub(crate) fn check_scan_failure(&mut self) {
        self.check(3);
    }

    /// The build thread's line, with the checks counted so far.
    pub(crate) fn line(&self) -> BuildLine {
        BuildLine {
            checks: secantus_core::deadline::build_checks(),
            locks: render_locks(self.rows.clone()),
            flow_control: self.flow_control,
            admissions: self.admissions,
            yields: self.yields,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A build of twelve documents over one index, with the keys its scan
    /// and bulk load check (`1 + 2n`), as mongod 8.2.11 ran it: the locks of
    /// its line, 38 grants and 5 flow control tickets over 7 admissions, and
    /// 73 interrupt checks.
    #[test]
    fn a_build_of_twelve_documents_takes_mongods_locks_and_checks() {
        secantus_core::deadline::begin_build_checks();
        let mut l = BuildLocker::new(false);
        l.set_up();
        l.scan_start(true);
        secantus_core::deadline::count_build_checks(1 + 24);
        l.first_drain();
        l.vote();
        l.second_drain();
        l.commit();
        l.unregister();
        let line = l.line();
        assert_eq!(line.checks, 73);
        assert_eq!(line.flow_control, 5);
        assert_eq!(line.admissions, 7);
        assert_eq!(
            line.locks,
            bson::doc! {
                "ReplicationStateTransition": {"acquireCount": {"w": 10_i64}},
                "Global": {"acquireCount": {"r": 2_i64, "w": 7_i64}},
                "Database": {"acquireCount": {"r": 2_i64, "w": 7_i64}},
                "Collection": {"acquireCount": {"r": 1_i64, "w": 5_i64, "W": 2_i64}},
                "Mutex": {"acquireCount": {"r": 1_i64}},
                "oplog": {"acquireCount": {"r": 1_i64}},
            }
        );
    }

    /// A standalone's build of twelve documents: mongod 8.2.11's line counts
    /// 52 checks over 24 grants (RSTL, global and database `w` 6, collection
    /// `w` 4 and `W` 2), 5 flow control tickets and 6 admissions.
    #[test]
    fn a_standalone_build_takes_its_own_locks() {
        secantus_core::deadline::begin_build_checks();
        let mut l = BuildLocker::new(true);
        l.set_up();
        l.scan_start(false);
        secantus_core::deadline::count_build_checks(1 + 24);
        l.first_drain();
        l.vote();
        l.second_drain();
        l.commit();
        l.unregister();
        let line = l.line();
        assert_eq!(line.checks, 52);
        assert_eq!((line.flow_control, line.admissions), (5, 6));
        assert_eq!(
            line.locks,
            bson::doc! {
                "ReplicationStateTransition": {"acquireCount": {"w": 6_i64}},
                "Global": {"acquireCount": {"w": 6_i64}},
                "Database": {"acquireCount": {"w": 6_i64}},
                "Collection": {"acquireCount": {"w": 4_i64, "W": 2_i64}},
            }
        );
    }

    /// A yield every thousand documents: 4 grants, a ticket of each kind, one
    /// `numYields` (mongod's `one thousand documents` build: RSTL 11, global
    /// and database `w` 8, collection `w` 6, flow control 6, 8 admissions).
    #[test]
    fn a_yield_takes_the_locks_again() {
        secantus_core::deadline::begin_build_checks();
        let mut l = BuildLocker::new(false);
        l.set_up();
        l.scan_start(true);
        l.scan_yield();
        l.first_drain();
        l.vote();
        l.second_drain();
        l.commit();
        l.unregister();
        let line = l.line();
        assert_eq!((line.yields, line.flow_control, line.admissions), (1, 6, 8));
    }
}
