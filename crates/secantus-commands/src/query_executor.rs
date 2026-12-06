//! `serverStatus.metrics.queryExecutor`: mongod's count of the work its
//! reads and writes do (RM-846; mongod 8.2.11's `curop.cpp` and
//! `CollectionQueryInfo::notifyOfQuery`).
//!
//! `scanned` adds every operation's `keysExamined` and `scannedObjects` its
//! `docsExamined`, a `getMore`'s batch as much as the command that opened
//! the cursor: a `find` with a limit of 50 over a collection scan that
//! examined 61 documents moves `scannedObjects` by 61. `collectionScans`
//! counts the collection scans of each plan a read or write ran, once per
//! plan however many batches it returns (a `find` and its `getMore`s are
//! one), `nonTailable` those of a cursor that is not tailable; `profiler`
//! the same for reads of a `system.profile` collection. An `explain`, and a
//! lookup by `_id`, count no scan (measured 8.2.11, 2026-12-06).

use bson::{doc, Bson, Document};
use std::cell::Cell;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

static SCANNED: AtomicI64 = AtomicI64::new(0);
static SCANNED_OBJECTS: AtomicI64 = AtomicI64::new(0);
/// `[total, nonTailable]`, of every collection and of `system.profile`.
static COLLECTION_SCANS: [AtomicI64; 2] = [const { AtomicI64::new(0) }; 2];
static PROFILER_SCANS: [AtomicI64; 2] = [const { AtomicI64::new(0) }; 2];

thread_local! {
    /// The collection scans of the plans the running command ran, and how
    /// many of them read `system.profile`; `dispatch` counts them once the
    /// command is done, when it knows whether its cursor is tailable.
    static PENDING: Cell<(i64, i64)> = const { Cell::new((0, 0)) };
}

/// The running command ran a plan of `scans` collection scans over `coll`.
pub(crate) fn note_collection_scans(coll: &str, scans: i64) {
    if scans == 0 {
        return;
    }
    let profiler = if coll == "system.profile" { scans } else { 0 };
    PENDING.with(|p| {
        let (all, prof) = p.get();
        p.set((all + scans, prof + profiler));
    });
}

/// Count what the command `name` (`request`) did: the keys and documents
/// it examined and the collection scans it ran.
pub(crate) fn record(name: &str, request: &Document, examined: Option<(i64, i64)>) {
    let (scans, profiler) = PENDING.with(Cell::take);
    if name.eq_ignore_ascii_case("explain") {
        return;
    }
    if let Some((keys, docs)) = examined {
        add_examined(keys, docs);
    }
    let tailable = request.get_bool("tailable").unwrap_or(false);
    for (counter, n) in [(&COLLECTION_SCANS, scans), (&PROFILER_SCANS, profiler)] {
        if n > 0 {
            counter[0].fetch_add(n, Relaxed);
            if !tailable {
                counter[1].fetch_add(n, Relaxed);
            }
        }
    }
}

/// A write statement examined `keys` and `docs`: an `update` or `delete`
/// counts each of its statements, as mongod's `CurOp` for each does.
pub(crate) fn add_examined(keys: i64, docs: i64) {
    SCANNED.fetch_add(keys.max(0), Relaxed);
    SCANNED_OBJECTS.fetch_add(docs.max(0), Relaxed);
}

/// `metrics.queryExecutor`, in mongod's order.
pub(crate) fn document() -> Document {
    let load = |a: &AtomicI64| Bson::Int64(a.load(Relaxed));
    let [total, non_tailable] = &COLLECTION_SCANS;
    let [p_total, p_non_tailable] = &PROFILER_SCANS;
    doc! {
        "scanned": load(&SCANNED),
        "scannedObjects": load(&SCANNED_OBJECTS),
        "collectionScans": { "nonTailable": load(non_tailable), "total": load(total) },
        "profiler": {
            "collectionScans": {
                "nonTailable": load(p_non_tailable),
                "tailable": Bson::Int64(p_total.load(Relaxed) - p_non_tailable.load(Relaxed)),
                "total": load(p_total),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_of_a_tailable_cursor_and_of_the_profile_count_apart() {
        let before = document();
        note_collection_scans("system.profile", 1);
        record(
            "find",
            &doc! {"find": "system.profile", "tailable": true},
            Some((0, 3)),
        );
        note_collection_scans("c", 2);
        record("explain", &doc! {"explain": {"find": "c"}}, Some((5, 5)));
        let after = document();
        let at = |d: &Document, path: &[&str]| {
            let mut d = d.clone();
            for k in &path[..path.len() - 1] {
                d = d.get_document(k).unwrap().clone();
            }
            d.get_i64(path[path.len() - 1]).unwrap()
        };
        let moved = |path: &[&str]| at(&after, path) - at(&before, path);
        // Other tests in this binary may count too; these moved at least so.
        assert!(moved(&["scannedObjects"]) >= 3);
        assert!(moved(&["profiler", "collectionScans", "tailable"]) >= 1);
        assert!(moved(&["collectionScans", "total"]) >= 1);
    }
}
