//! The majority-commit point.
//!
//! On a replica set of one member a write is majority-committed once the
//! journal holds it, with every write before it: the point is the durable
//! one. A crash keeps everything at or below it. The journal flusher moves it
//! every 100 ms, and so does the wait of a journaled write; a `w: 1` write is
//! above it until then. What mongod defines by it reads it here: a
//! `readConcern: "majority"` or `"snapshot"` read, a change stream, the
//! committed optimes a member reports.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use secantus_wt::Connection;

use crate::{refresh_truncate_point, ts_u64, u64_ts, OplogState, Result, Storage, TruncatePoint};
use crate::{ACTIVE_HANDLE, ACTIVE_TXN_SESSION};

thread_local! {
    /// The timestamp [`Storage::read_at`] reads at on this thread.
    static READING_AT: Cell<Option<u64>> = const { Cell::new(None) };
}

/// The timestamp this thread reads at, inside [`Storage::read_at`].
pub(crate) fn reading_at() -> Option<u64> {
    READING_AT.with(Cell::get)
}

/// This thread reads at `at` until this drops.
pub(crate) struct ReadingAt(Option<u64>);

impl ReadingAt {
    pub(crate) fn enter(at: Option<u64>) -> Self {
        ReadingAt(READING_AT.with(|c| c.replace(at)))
    }
}

impl Drop for ReadingAt {
    fn drop(&mut self) {
        READING_AT.with(|c| c.set(self.0));
    }
}

/// Where the majority-commit point of a store stands.
#[derive(Default)]
pub(crate) struct MajorityPoint {
    /// Every write at or below this timestamp is in the journal: where a
    /// majority read reads. Zero until the first round.
    through: AtomicU64,
    /// The newest oplog entry at or below it: the last committed optime.
    entry: AtomicU64,
    /// Threads waiting for the point, so that moving it costs a write
    /// nothing while there are none.
    waiting: AtomicUsize,
    lock: Mutex<()>,
    moved: Condvar,
}

impl MajorityPoint {
    /// The journal was synced after `entry` was found to be the newest entry
    /// at or below `through`, below which every write had committed.
    pub(crate) fn advance(&self, through: u64, entry: u64) {
        // `through` first: who sees an entry committed can read at it.
        self.through.fetch_max(through, Ordering::SeqCst);
        self.entry.fetch_max(entry, Ordering::SeqCst);
        self.wake();
    }

    pub(crate) fn wake(&self) {
        if self.waiting.load(Ordering::SeqCst) > 0 {
            drop(self.lock.lock().unwrap_or_else(|e| e.into_inner()));
            self.moved.notify_all();
        }
    }

    pub(crate) fn through(&self) -> u64 {
        self.through.load(Ordering::SeqCst)
    }

    /// Wait until `reached`, the point has moved or `timeout` is over.
    fn wait_unless(&self, timeout: Duration, reached: impl Fn() -> bool) {
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        // Counted before the point is read again: a round that did not see
        // this waiter moved the point before that read.
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let _waiting = Waiting(&self.waiting);
        let held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if !reached() {
            let _ = self
                .moved
                .wait_timeout(held, timeout)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Storage {
    /// Whether this store has a majority-commit point apart from its newest
    /// write. A standalone has none (its majority reads read the latest
    /// data, as mongod's do), nor has a store with no journal to wait for.
    pub(crate) fn tracks_majority(&self) -> bool {
        self.durable
            && !self.in_memory
            && self.enable_oplog
            && !self.truncate_point.standalone.load(Ordering::Acquire)
    }

    /// The majority-commit point: every write at or below it survives a
    /// crash. `None` when the store has none ([`Self::tracks_majority`]).
    pub fn majority_point(&self) -> Result<Option<bson::Timestamp>> {
        if !self.tracks_majority() {
            return Ok(None);
        }
        let point = &self.truncate_point.majority;
        if point.through() == 0 {
            // A store made a moment ago, before the flusher's first round.
            self.sync_journal_round()?;
        }
        {
            let st = self.oplog.lock().unwrap_or_else(|e| e.into_inner());
            // Nothing was written since: the timestamps handed out since
            // then (a cluster time, a commit stamp) are of no entry, and are
            // at the point too.
            let through = point.through();
            if st.in_flight.is_empty()
                && st.scope_holds.is_empty()
                && u64::try_from(st.next_seq - 1).unwrap_or(0) <= through
            {
                point.through.fetch_max(
                    ((st.last_ts_secs as u64) << 32) | st.last_ts_ord as u64,
                    Ordering::SeqCst,
                );
            }
        }
        Ok(Some(u64_ts(point.through())))
    }

    /// The newest oplog entry the majority-commit point covers, as a
    /// position (which is its timestamp): mongod's last committed optime.
    /// With no such point, the newest entry a reader may see.
    pub fn majority_tail_seq(&self) -> i64 {
        if self.tracks_majority() {
            let entry = self.truncate_point.majority.entry.load(Ordering::SeqCst);
            i64::try_from(entry).unwrap_or(i64::MAX)
        } else {
            self.oplog_visible_tail_seq()
        }
    }

    /// Wait at most `timeout` for the majority-commit point to reach `at`,
    /// and say whether it has. The wait is for the journal flusher's next
    /// round; it starts none, as mongod's does not (measured 8.2.11: a
    /// majority read after the time of a `w: 1` write waits out the
    /// flusher's interval).
    pub fn wait_for_majority(&self, at: bson::Timestamp, timeout: Duration) -> Result<bool> {
        let reached = |p: Option<bson::Timestamp>| p.is_none_or(|p| ts_u64(p) >= ts_u64(at));
        let until = Instant::now() + timeout;
        loop {
            if reached(self.majority_point()?) {
                return Ok(true);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            let point = &self.truncate_point.majority;
            point.wait_unless(left, || point.through() >= ts_u64(at));
        }
    }

    /// [`Self::wait_for_oplog`] for a reader of majority-committed entries:
    /// one bounded wait for the committed tail to pass `after_seq`.
    pub fn wait_for_majority_oplog(&self, after_seq: i64, timeout_ms: u64) -> i64 {
        if !self.tracks_majority() {
            return self.wait_for_oplog(after_seq, timeout_ms);
        }
        self.truncate_point
            .majority
            .wait_unless(Duration::from_millis(timeout_ms), || {
                self.majority_tail_seq() > after_seq
            });
        self.majority_tail_seq()
    }

    /// [`Self::read_oplog_within`] up to the majority-commit point.
    pub fn read_majority_oplog(
        &self,
        start_seq: i64,
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<(i64, Vec<u8>)>> {
        // Read first: the entries it covers are all visible.
        let tail = self.majority_tail_seq();
        if start_seq > tail {
            return Ok(Vec::new());
        }
        let mut rows = self.read_oplog_within(start_seq, limit, max_bytes)?;
        if let Some(cut) = rows.iter().position(|(seq, _)| *seq > tail) {
            rows.truncate(cut);
        }
        Ok(rows)
    }

    /// The newest oplog position a read on this thread sees: an entry's
    /// position is its timestamp, so a read at one ([`Self::read_at`]) sees
    /// the entries up to it.
    pub(crate) fn oplog_read_tail(&self) -> i64 {
        reading_at()
            .and_then(|at| i64::try_from(at).ok())
            .unwrap_or(i64::MAX)
            .min(self.oplog_visible_tail_seq())
    }

    /// Run `f` outside the timestamp [`Self::read_at`] reads at on this
    /// thread: its reads are of the latest data and its writes are its own
    /// statements'. For `$out` and `$merge`, which write what a pipeline
    /// read at a timestamp. Elsewhere, a user transaction included, it just
    /// runs `f`.
    pub fn outside_read_at<T>(&self, f: impl FnOnce() -> T) -> T {
        if reading_at().is_none() || !ACTIVE_HANDLE.with(Cell::get).is_null() {
            return f();
        }
        struct Restore(*const secantus_wt::Session);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE_TXN_SESSION.with(|c| c.set(self.0));
            }
        }
        let _latest = ReadingAt::enter(None);
        let _restore = Restore(ACTIVE_TXN_SESSION.with(|c| c.replace(std::ptr::null())));
        f()
    }

    /// A round of the journal flusher on this thread, as a journaled write's
    /// wait makes one.
    pub(crate) fn sync_journal_round(&self) -> Result<()> {
        let config = if self.durable { "sync=on" } else { "sync=off" };
        loop {
            let done = journal_round(
                &self.conn,
                &self.oplog,
                &self.oplog_uri,
                &self.truncate_point,
                || {
                    // A pooled session (a fresh one inside a user
                    // transaction, whose own session the pool would hand
                    // back): concurrent waiters each flush with their own,
                    // which WiredTiger groups into one sync.
                    if self.in_user_txn() {
                        return Ok(self.conn.open_session()?.log_flush(Some(config))?);
                    }
                    Ok(self.op_session()?.log_flush(Some(config))?)
                },
            )?;
            // Until the truncate point has moved, a crash would truncate the
            // entries this round is to keep.
            if done || self.checkpoint_stop.load(Ordering::Acquire) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Move the truncate point, sync the journal with `flush`, and move the
/// majority-commit point to what that covers, as each round of mongod's
/// journal flusher does. `false` when a write conflict kept the truncate
/// point, and so the majority-commit point, where it was: the next round
/// moves both.
pub(crate) fn journal_round(
    conn: &Connection,
    oplog: &Mutex<OplogState>,
    oplog_uri: &str,
    point: &TruncatePoint,
    flush: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    let refreshed = refresh_truncate_point(conn, oplog, oplog_uri, point);
    // The journal is synced whatever became of the point's own write.
    flush()?;
    match refreshed? {
        Refreshed::To { through, entry } => {
            point.majority.advance(through, entry);
            Ok(true)
        }
        Refreshed::Nothing => Ok(true),
        Refreshed::Conflict => Ok(false),
    }
}

/// What [`refresh_truncate_point`] did.
pub(crate) enum Refreshed {
    /// The point is at `entry`, the newest one at or below `through`, below
    /// which every write has committed.
    To { through: u64, entry: u64 },
    /// Another write of the row was in the way.
    Conflict,
    /// A standalone's store, or one with an empty oplog.
    Nothing,
}
