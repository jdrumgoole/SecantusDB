//! `serverStatus.indexBuilds`: the index builds of collections that hold
//! documents, and the phases they have been through. An index made over an
//! empty collection, with its collection or in a transaction is not a build
//! (measured 8.2.11, 2026-12-31).

use std::sync::atomic::{AtomicI32, AtomicI64, Ordering::Relaxed};
use std::time::Duration;

use bson::{doc, Document};

/// The builds that started, all of which scan the collection.
static TOTAL: AtomicI32 = AtomicI32::new(0);
/// Those that had the keys of every document, and so reached the drains and
/// the check of their constraints.
static SCANNED: AtomicI32 = AtomicI32::new(0);
static COMMITTED: AtomicI32 = AtomicI32::new(0);
static LAST_MILLIS: AtomicI64 = AtomicI64::new(0);

/// One request's indexes were built, in `took`.
pub(crate) fn committed(took: Duration) {
    TOTAL.fetch_add(1, Relaxed);
    SCANNED.fetch_add(1, Relaxed);
    COMMITTED.fetch_add(1, Relaxed);
    LAST_MILLIS.store(took.as_millis().min(i64::MAX as u128) as i64, Relaxed);
}

/// The answer of a `createIndexes` whose build may have failed. Duplicate
/// keys are found once the whole collection is scanned; a document an index
/// cannot hold stops the scan.
pub(crate) fn answered(code: i32, message: &str) {
    if !message.starts_with("Index build failed: ") {
        return;
    }
    TOTAL.fetch_add(1, Relaxed);
    if code == 11000 {
        SCANNED.fetch_add(1, Relaxed);
    }
}

/// `indexBuilds`, in mongod's order. The one member votes for a build as it
/// commits it, so the times between the two are none.
pub(crate) fn section() -> Document {
    let [total, scanned, committed] = [&TOTAL, &SCANNED, &COMMITTED].map(|n| n.load(Relaxed));
    doc! {
        "total": total,
        "killedDueToInsufficientDiskSpace": 0_i32,
        "failedDueToDataCorruption": 0_i32,
        "phases": {
            "scanCollection": total,
            // Once with writes let in, and once without.
            "drainSideWritesTable": 2 * scanned,
            "waitForCommitQuorum": scanned,
            "drainSideWritesTableOnCommit": scanned,
            "processConstraintsViolatonTableOnCommit": scanned,
            "commit": committed,
            "lastCommittedMillis": LAST_MILLIS.load(Relaxed),
            "lastTimeBetweenCommitOplogAndCommitMillis": 0_i64,
            "lastTimeBetweenCommitOplogAndCommitMillisStartupRecovery": 0_i64,
            "lastTimeBetweenCommitOplogAndCommitMillisRestore": 0_i64,
            "lastTimeBetweenVoteAndCommitMillis": 0_i64,
        },
    }
}
