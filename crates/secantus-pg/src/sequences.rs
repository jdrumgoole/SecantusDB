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

/// `nextval`: the value it returns is the state's new `last_value`, and
/// the flag says whether it logged. `checkpointed` is whether the sequence
/// has not been logged since the last checkpoint. `None` past the bound of
/// a sequence that does not cycle, which is left as it was.
pub(crate) fn next(state: State, range: Range, checkpointed: bool) -> Option<(State, bool)> {
    // One value is fetched (`CACHE` is recorded, not applied); when the
    // sequence was never called that value is `last_value` itself.
    let needed = i64::from(state.is_called);
    let logs = state.log_cnt < needed || !state.is_called || checkpointed;
    let mut value = (!state.is_called).then_some(state.last_value);
    let mut log = state.log_cnt;
    let mut fetch = needed;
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
            // The values beyond the one returned are only for the log.
            None if value.is_some() => break,
            None if range.cycle && range.increment > 0 => range.min,
            None if range.cycle => range.max,
            None => return None,
        };
        fetch -= 1;
        if value.is_none() {
            log -= 1;
            value = Some(at);
        }
    }
    let state = State {
        last_value: value?,
        // Less those there were not to fetch.
        log_cnt: log - fetch,
        is_called: true,
    };
    Some((state, logs))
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
                let (next, logs) = next(s, range, false)?;
                s = next;
                Some((s.last_value, s.log_cnt, logs))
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
        let (one, logs) = next(start, r, false).unwrap();
        assert_eq!((one.last_value, one.log_cnt, logs), (-1, 3, true));
        let at_end = State {
            last_value: -10,
            log_cnt: 0,
            is_called: true,
        };
        assert_eq!(next(at_end, r, false), None);
    }

    #[test]
    fn the_first_call_after_a_checkpoint_logs() {
        let s = State {
            last_value: 12,
            log_cnt: 31,
            is_called: true,
        };
        let (s, logs) = next(s, range(i64::MAX, false), true).unwrap();
        assert_eq!((s.last_value, s.log_cnt, logs), (13, 32, true));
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
