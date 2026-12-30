//! How far `nextval` takes a sequence, and when that is logged
//! (`nextval_internal`, sequence.c).
//!
//! PostgreSQL does not log each value: a logged `nextval` logs the value
//! [`SEQ_LOG_VALS`] past what it hands out, and `log_cnt` counts down the
//! ones after it that need no record of their own. Only a call that logs
//! gives its transaction an xid, and the top level's alone, so that its
//! commit waits for the log (`GetTopTransactionId`).
//!
//! The first call after a checkpoint always logs, or a replay from that
//! checkpoint could hand values out again. PostgreSQL tells by the page's
//! LSN against the checkpoint's redo pointer; here each store counts its
//! checkpoints, and each sequence remembers which it was last logged after.
//! That is kept in memory alone, so after a restart every sequence logs
//! first, as it does after PostgreSQL's shutdown checkpoint. The
//! checkpoints counted are `CHECKPOINT`'s; the timed ones, which follow no
//! statement, are not modelled.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// How many values past what it hands out a logged `nextval` logs.
const SEQ_LOG_VALS: i64 = 32;

/// A sequence's bounds and step (`pg_sequence`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Range {
    pub(crate) increment: i64,
    pub(crate) min: i64,
    pub(crate) max: i64,
    pub(crate) cycle: bool,
}

/// A sequence's own row (`FormData_pg_sequence_data`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) last_value: i64,
    pub(crate) log_cnt: i64,
    pub(crate) is_called: bool,
}

/// What one `nextval_internal` fetch hands the session: the values from
/// `first` to `last` (its `SeqTable` entry's `last` and `cached`), the
/// sequence's new row, and whether it logged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fetched {
    pub(crate) state: State,
    pub(crate) first: i64,
    pub(crate) last: i64,
    pub(crate) logs: bool,
}

/// `nextval_internal` past the session's cache: fetch up to `cache` values
/// at once. `checkpointed` is whether the sequence has not been logged
/// since the last checkpoint. `None` past the bound of a sequence that does
/// not cycle, which is left as it was; a bound reached after the first value
/// only cuts the fetch short.
pub(crate) fn next(state: State, range: Range, cache: i64, checkpointed: bool) -> Option<Fetched> {
    let cache = cache.max(1);
    let mut fetch = cache;
    let mut rescnt = 0;
    let mut result = None;
    let mut last = state.last_value;
    // A sequence never called returns `last_value` itself first.
    if !state.is_called {
        rescnt = 1;
        fetch -= 1;
        result = Some(state.last_value);
    }
    let mut log = state.log_cnt;
    let logs = log < fetch || !state.is_called || checkpointed;
    if logs {
        fetch += SEQ_LOG_VALS;
        log = fetch;
    }
    let mut at = state.last_value;
    while fetch > 0 {
        let stepped = at
            .checked_add(range.increment)
            .filter(|v| (range.min..=range.max).contains(v));
        at = match stepped {
            Some(v) => v,
            // The values beyond those returned are only for the log.
            None if rescnt > 0 => break,
            None if range.cycle && range.increment > 0 => range.min,
            None if range.cycle => range.max,
            None => return None,
        };
        fetch -= 1;
        if rescnt < cache {
            log -= 1;
            rescnt += 1;
            last = at;
            if rescnt == 1 {
                result = Some(at);
            }
        }
    }
    Some(Fetched {
        state: State {
            last_value: last,
            // Less those there were not to fetch.
            log_cnt: log - fetch,
            is_called: true,
        },
        first: result?,
        last,
        logs,
    })
}

/// A session's entry for one sequence (`SeqTableData`): the values it has
/// fetched and not handed out run from past `last` to `cached`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SessionSeq {
    pub(crate) last: i64,
    pub(crate) cached: i64,
    pub(crate) increment: i64,
    /// The sequence's storage generation when they were fetched: a new
    /// relfilenode throws them away (`init_sequence`).
    pub(crate) filenode: u64,
}

impl SessionSeq {
    /// The next cached value, if one is left for this filenode.
    pub(crate) fn take(&mut self, filenode: u64) -> Option<i64> {
        if self.filenode != filenode || self.last == self.cached {
            return None;
        }
        self.last += self.increment;
        Some(self.last)
    }
}

/// Each sequence's storage generation, `(store, database, relation)`: what
/// `pg_class.relfilenode` tells a session's cache. In memory alone, as the
/// caches are.
type Filenodes = HashMap<(usize, String, String), u64>;

fn filenodes() -> std::sync::MutexGuard<'static, Filenodes> {
    static F: OnceLock<Mutex<Filenodes>> = OnceLock::new();
    F.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// The sequence's storage generation.
pub(crate) fn filenode(store: usize, db: &str, relation: &str) -> u64 {
    filenodes()
        .get(&(store, db.to_string(), relation.to_string()))
        .copied()
        .unwrap_or(0)
}

/// The sequence has a new relfilenode (`ResetSequence`, a rewriting ALTER
/// SEQUENCE): every session's cached values for it are gone.
pub(crate) fn new_filenode(store: usize, db: &str, relation: &str) {
    *filenodes()
        .entry((store, db.to_string(), relation.to_string()))
        .or_default() += 1;
}

/// A store's checkpoints, and how many there had been when each sequence,
/// `(database, relation)`, was last logged.
#[derive(Default)]
struct Logged {
    checkpoints: u64,
    sequences: HashMap<(String, String), u64>,
}

fn stores() -> std::sync::MutexGuard<'static, HashMap<usize, Logged>> {
    static S: OnceLock<Mutex<HashMap<usize, Logged>>> = OnceLock::new();
    S.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// The store at this address has just been opened: nothing is logged.
pub(crate) fn forget_store(store: usize) {
    stores().remove(&store);
}

/// A checkpoint of the store.
pub(crate) fn checkpoint(store: usize) {
    stores().entry(store).or_default().checkpoints += 1;
}

/// Has the sequence not been logged since the store's last checkpoint?
pub(crate) fn checkpointed(store: usize, db: &str, relation: &str) -> bool {
    stores().get(&store).is_none_or(|l| {
        l.sequences.get(&(db.to_string(), relation.to_string())) != Some(&l.checkpoints)
    })
}

/// The sequence is logged now: by `nextval`, `setval`, or whatever writes
/// its row anew.
pub(crate) fn logged(store: usize, db: &str, relation: &str) {
    let mut all = stores();
    let l = all.entry(store).or_default();
    let now = l.checkpoints;
    l.sequences
        .insert((db.to_string(), relation.to_string()), now);
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEW: State = State {
        last_value: 1,
        log_cnt: 0,
        is_called: false,
    };

    fn range(max: i64, cycle: bool) -> Range {
        Range {
            increment: 1,
            min: 1,
            max,
            cycle,
        }
    }

    /// `(last_value, log_cnt, logged)` after each of `n` calls.
    fn calls(n: usize, range: Range) -> Vec<(i64, i64, bool)> {
        let mut s = NEW;
        (0..n)
            .map_while(|_| {
                let f = next(s, range, 1, false)?;
                s = f.state;
                Some((s.last_value, s.log_cnt, f.logs))
            })
            .collect()
    }

    /// PostgreSQL 15.20's own rows (2026-12-01).
    #[test]
    fn log_cnt_counts_down_from_each_logged_call() {
        let got = calls(35, range(i64::MAX, false));
        assert_eq!(got[..3], [(1, 32, true), (2, 31, false), (3, 30, false)]);
        assert_eq!(
            got[31..],
            [
                (32, 1, false),
                (33, 0, false),
                (34, 32, true),
                (35, 31, false)
            ]
        );
    }

    #[test]
    fn a_bound_limits_what_is_logged() {
        // A fourth call has nothing to return.
        assert_eq!(
            calls(5, range(3, false)),
            [(1, 2, true), (2, 1, false), (3, 0, false)]
        );
        assert_eq!(
            calls(4, range(2, true)),
            [(1, 1, true), (2, 0, false), (1, 1, true), (2, 0, false)]
        );
    }

    #[test]
    fn a_descending_sequence_stops_at_its_minimum() {
        let r = Range {
            increment: -3,
            min: -10,
            max: -1,
            cycle: false,
        };
        let start = State {
            last_value: -1,
            ..NEW
        };
        let one = next(start, r, 1, false).unwrap();
        assert_eq!(
            (one.state.last_value, one.state.log_cnt, one.logs),
            (-1, 3, true)
        );
        let at_end = State {
            last_value: -10,
            log_cnt: 0,
            is_called: true,
        };
        assert_eq!(next(at_end, r, 1, false), None);
    }

    #[test]
    fn the_first_call_after_a_checkpoint_logs() {
        let s = State {
            last_value: 12,
            log_cnt: 31,
            is_called: true,
        };
        let f = next(s, range(i64::MAX, false), 1, true).unwrap();
        assert_eq!(
            (f.state.last_value, f.state.log_cnt, f.logs),
            (13, 32, true)
        );
    }

    /// `create sequence s cache 5`, PostgreSQL 15: the first fetch hands
    /// out 1..5 and logs 32 past them; the row holds the last one cached.
    #[test]
    fn a_fetch_takes_the_cache() {
        let f = next(NEW, range(i64::MAX, false), 5, false).unwrap();
        assert_eq!((f.first, f.last, f.logs), (1, 5, true));
        assert_eq!((f.state.last_value, f.state.log_cnt), (5, 32));
        let g = next(f.state, range(i64::MAX, false), 5, false).unwrap();
        assert_eq!((g.first, g.last, g.logs), (6, 10, false));
        assert_eq!(g.state.log_cnt, 27);
        // A bound cuts a fetch short.
        let h = next(NEW, range(3, false), 5, false).unwrap();
        assert_eq!((h.first, h.last), (1, 3));
    }

    #[test]
    fn a_session_hands_out_its_cache_until_a_new_filenode() {
        let mut e = SessionSeq {
            last: 1,
            cached: 3,
            increment: 1,
            filenode: 0,
        };
        assert_eq!(e.take(0), Some(2));
        assert_eq!(e.take(1), None);
        assert_eq!(e.take(0), Some(3));
        assert_eq!(e.take(0), None);
    }

    #[test]
    fn a_sequence_is_checkpointed_until_it_is_logged_again() {
        let store = usize::MAX;
        assert!(checkpointed(store, "db", "s"));
        logged(store, "db", "s");
        assert!(!checkpointed(store, "db", "s"));
        assert!(checkpointed(store, "db", "t"));
        checkpoint(store);
        assert!(checkpointed(store, "db", "s"));
        forget_store(store);
        assert!(checkpointed(store, "db", "s"));
    }
}
