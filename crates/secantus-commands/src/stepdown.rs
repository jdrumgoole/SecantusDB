//! `replSetStepDown` — a single-node replica set's step-down window.
//!
//! SecantusDB advertises itself as a single-node replica-set primary, and
//! already answers `replSetGetStatus` with a full status, so it cannot honestly
//! answer `replSetStepDown` with a standalone's `76 NoReplicationEnabled`
//! ("not running with --replSet") — that would contradict its own handshake.
//! What it CAN do is reproduce what a real single-node replica set does, which
//! was measured against mongod 8.2.11 on 2026-09-29:
//!
//! | request | answer |
//! | --- | --- |
//! | `{replSetStepDown: N, force: true}` on a primary | `{ok: 1}`, then SECONDARY for N seconds |
//! | ... during that window | `hello` reports `isWritablePrimary: false, secondary: true`; WRITES fail `10107 "not primary"`; READS still work |
//! | ... after it | primary again |
//! | `{replSetStepDown: N}` with `N < secondaryCatchUpPeriodSecs` (default 10, or 0 with `force`) | 2 `BadValue` "stepdown period must be longer than secondaryCatchUpPeriodSecs" |
//! | `{replSetStepDown: N}` otherwise | 262 "No electable secondaries caught up as of \<ts\>...", once the catch-up period is over |
//! | a period whose end is past the last date | 159 `DurationOverflow` |
//! | `{replSetFreeze: N}` during the window | a secondary for at least N seconds more; 0 ends the window |
//! | a negative period | 2 `BadValue` "stepdown period must be a positive integer" |
//! | when already a secondary | 10107 "not primary so can't step down" |
//!
//! The 262 is the honest one and is why a non-forced step-down is not a
//! special case here: a single-node set genuinely has no electable secondary
//! to hand over to, so mongod's own answer is already ours.
//!
//! **What is deliberately NOT reproduced: election TIMING.** mongod's return to
//! primary is driven by its election machinery, not by the step-down period
//! alone — measured, a period of 5 came back after ~5s but a period of 0 came
//! back after ~19s, because the node must still win an election. Modelling that
//! means modelling election timeouts, which is the multi-node machinery this
//! project puts explicitly out of scope. Here the window is exactly the
//! requested period. A client that measures how long the server stays secondary
//! after a ZERO-second forced step-down will see a difference; every other
//! observable in the table above matches.
//!
//! The same machinery sets how far `topologyVersion.counter` moves. mongod
//! passes through several states each way and bumps the counter at each (+2
//! stepping down, +3 more back to primary, measured 8.2.11); here each of the
//! two transitions is ONE bump. What a driver relies on -- the counter only
//! grows, and grows at every change it must notice -- holds; the size of each
//! step is election bookkeeping.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bson::{Bson, DateTime, Document};

use crate::{CommandContext, CommandError, HandlerResult};

/// mongod's default `secondaryCatchUpPeriodSecs`.
const DEFAULT_CATCH_UP_SECS: i64 = 10;

/// mongod's code for "this node is not the primary".
pub const NOT_PRIMARY: i32 = 10107;

/// Server-wide step-down window. `None` (or an elapsed instant) means primary.
#[derive(Default)]
pub struct StepDownState {
    until: Mutex<Option<Instant>>,
    /// `topologyVersion.counter`, bumped on every step-down. A driver IGNORES
    /// a "not primary" error whose topologyVersion is not newer than the one it
    /// holds, so a counter frozen at 0 makes the error look stale and the
    /// driver never learns this node stepped down.
    counter: AtomicI64,
}

impl StepDownState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether this node is currently a secondary because it stepped down.
    pub fn is_stepped_down(&self) -> bool {
        self.settle()
    }

    /// The current `topologyVersion.counter`.
    pub fn topology_counter(&self) -> i64 {
        self.settle();
        self.counter.load(Ordering::SeqCst)
    }

    /// Close an elapsed step-down window, and return whether one is still open.
    ///
    /// Becoming primary again is a topology change, so it moves the counter
    /// like the step-down did. It used not to: the window simply lapsed, the
    /// counter stayed where the step-down left it, and a streaming monitor
    /// holding for a change was never woken -- the driver learned the node was
    /// writable again only when `maxAwaitTimeMS` ran out, where mongod pushes
    /// it at once (measured 8.2.11, 2026-09-30: its counter moves on every
    /// transition, down and back up). The window has no timer of its own, so
    /// whichever caller first sees it elapsed performs the bump; the hello
    /// stream polls this every 20ms.
    fn settle(&self) -> bool {
        let mut until = self.window();
        match *until {
            Some(deadline) if Instant::now() < deadline => true,
            Some(_) => {
                *until = None;
                self.counter.fetch_add(1, Ordering::SeqCst);
                false
            }
            None => false,
        }
    }

    /// The window, whatever a thread that panicked holding it left: every
    /// write to it is a single store.
    fn window(&self) -> MutexGuard<'_, Option<Instant>> {
        self.until.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn step_down_for(&self, period: Duration) {
        *self.window() = Some(after(period));
        self.counter.fetch_add(1, Ordering::SeqCst);
    }

    /// Stay a secondary for `period` from now, or for as long as was asked
    /// before when that is longer.
    fn freeze_for(&self, period: Duration) {
        let mut until = self.window();
        *until = (*until).max(Some(after(period)));
    }

    /// End the window: a node that is the whole set elects itself at once.
    fn unfreeze(&self) {
        if self.window().take().is_some() {
            self.counter.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// `period` from now. One too long for the clock is a century, which no
/// process outlives.
fn after(period: Duration) -> Instant {
    const CENTURY: Duration = Duration::from_secs(100 * 366 * 24 * 60 * 60);
    let now = Instant::now();
    now + period.min(CENTURY)
}

/// The error a write gets while this node is stepped down.
///
/// It carries `topologyVersion`, which mongod includes and drivers require:
/// without it the driver marks the server UNKNOWN and clears the pool, so the
/// next READ fails server selection even though a secondary can serve it.
/// Measured 2026-09-29 -- mongod's 10107 reply has the field, ours did not, and
/// a read straight after a refused write failed here 3 times out of 3 while
/// succeeding against mongod.
pub fn not_primary_error(state: Option<&StepDownState>) -> CommandError {
    let counter = state.map_or(0, |s| s.topology_counter());
    CommandError::new(NOT_PRIMARY, "NotWritablePrimary", "not primary").with_extra(bson::doc! {
        "topologyVersion": {
            "processId": crate::handshake::hello_process_id(),
            "counter": counter,
        },
    })
}

/// mongod's `BSONElement::numberLong`: a double truncated and saturated, a
/// decimal rounded half to even (one the int64 range cannot hold is the
/// least int64), anything that is not a number 0.
fn number_long(v: &Bson) -> i64 {
    match v {
        Bson::Int32(n) => i64::from(*n),
        Bson::Int64(n) => *n,
        // x86-64's cast, as mongod's Linux build has it: what an int64 cannot
        // hold, NaN included, is the least int64.
        Bson::Double(d) if (-(2f64.powi(63))..2f64.powi(63)).contains(d) => *d as i64,
        Bson::Double(_) => i64::MIN,
        Bson::Decimal128(d) if d.to_string() == "NaN" => i64::MIN,
        Bson::Decimal128(_) => match secantus_core::decimal_to_i64_saturating(v) {
            Some(i64::MAX) | None => i64::MIN,
            Some(n) => n,
        },
        _ => 0,
    }
}

fn bad_value(message: impl Into<String>) -> CommandError {
    CommandError::new(2, "BadValue", message)
}

/// `secondaryCatchUpPeriodSecs`, when it is there: a whole number.
fn catch_up_period(doc: &Document) -> Result<Option<i64>, CommandError> {
    const FIELD: &str = "secondaryCatchUpPeriodSecs";
    let secs = match doc.get(FIELD) {
        None => return Ok(None),
        Some(Bson::Int32(n)) => i64::from(*n),
        Some(Bson::Int64(n)) => *n,
        Some(Bson::Double(d))
            if d.fract() == 0.0 && (-(2f64.powi(63))..2f64.powi(63)).contains(d) =>
        {
            *d as i64
        }
        Some(v @ (Bson::Double(_) | Bson::Decimal128(_))) => {
            match secantus_core::decimal_to_i64_exact(v) {
                Some(n) => n,
                None => {
                    return Err(bad_value(format!(
                        "Expected field \"{FIELD}\" to have a value exactly representable as a \
                         64-bit integer, but found {FIELD}: {}",
                        crate::argtypes::render_stage_value(v)
                    )))
                }
            }
        }
        Some(other) => {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "Expected field \"{FIELD}\" to have numeric type, but found {}",
                    secantus_core::query::bson_type_name(other)
                ),
            ))
        }
    };
    if secs < 0 {
        return Err(bad_value(
            "secondaryCatchUpPeriodSecs period must be a positive or absent",
        ));
    }
    Ok(Some(secs))
}

/// mongod's `Date_t + Seconds`: refuse a sum that milliseconds cannot hold.
/// The message shows the wrapped sum, which mongod has stored by then.
fn check_deadline(now: i64, secs: i64) -> Result<(), CommandError> {
    let millis = secs.checked_mul(1000).ok_or_else(cast_overflow)?;
    match now.checked_add(millis) {
        Some(_) => Ok(()),
        None => Err(CommandError::new(
            159,
            "DurationOverflow",
            format!(
                "Overflow while adding {millis}ms to {}ms",
                now.wrapping_add(millis)
            ),
        )),
    }
}

fn cast_overflow() -> CommandError {
    CommandError::new(
        159,
        "DurationOverflow",
        "Overflow casting from a lower-precision duration to a higher-precision duration",
    )
}

/// A server that is NOT advertising a replica set is a standalone, and mongod
/// answers exactly this there.
fn not_a_replica_set() -> CommandError {
    CommandError::new(76, "NoReplicationEnabled", "not running with --replSet")
}

/// `replSetStepDown`. The arguments are read, and the two deadlines made,
/// before it matters which state the node is in (measured 8.2.12, 2026-12-29).
pub fn replset_step_down(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    if ctx.replica_set_name.is_none() {
        return Err(not_a_replica_set());
    }
    let forced = doc.get("force").is_some_and(crate::util::true_value);
    let period = doc.get("replSetStepDown").map_or(0, number_long);
    if period < 0 {
        return Err(bad_value("stepdown period must be a positive integer"));
    }
    let catch_up = catch_up_period(doc)?.unwrap_or(if forced { 0 } else { DEFAULT_CATCH_UP_SECS });
    if period < catch_up {
        return Err(bad_value(
            "stepdown period must be longer than secondaryCatchUpPeriodSecs",
        ));
    }
    let now = DateTime::now().timestamp_millis();
    check_deadline(now, period)?;
    check_deadline(now, catch_up)?;

    let state = ctx.step_down.clone();
    if state.as_ref().is_some_and(|s| s.is_stepped_down()) {
        return Err(CommandError::new(
            NOT_PRIMARY,
            "NotWritablePrimary",
            "not primary so can't step down",
        ));
    }
    // The step-down's own end has passed once the catch-up period has.
    let too_late = period == catch_up && period > 0;
    if !forced || too_late {
        // Past validation, a non-forced step-down needs a secondary to hand
        // over to. A single-node set has none -- and neither do we, so this is
        // mongod's own answer rather than a stand-in for one. It gives it when
        // the catch-up period is over; here the wait could change nothing.
        let message = if too_late {
            "By the time we were ready to step down, we were already past the time we were \
             supposed to step down until"
                .to_string()
        } else {
            format!(
                "No electable secondaries caught up as of {}. Please use the replSetStepDown \
                 command with the argument {{force: true}} to force node to step down.",
                secantus_core::logtime::log_timestamp(now)
            )
        };
        return Err(CommandError::new(262, "ExceededTimeLimit", message));
    }

    if let Some(s) = state.as_ref() {
        s.step_down_for(Duration::from_secs(period.unsigned_abs()));
    }
    // mongod then sets a timer for the end, on a clock that counts nanoseconds
    // on Linux (microseconds on macOS). An end past its last date, in 2262, is
    // an error from a node that has stepped down (measured 8.2.12, 2026-12-29).
    now.saturating_add(period.saturating_mul(1000))
        .checked_mul(1_000_000)
        .ok_or_else(cast_overflow)?;
    Ok(bson::doc! { "ok": 1.0 })
}

/// `replSetFreeze`: hold a node that has stepped down a secondary for longer,
/// or with 0 let it be primary again. A primary cannot be frozen.
pub fn replset_freeze(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    if ctx.replica_set_name.is_none() {
        return Err(not_a_replica_set());
    }
    let Some(state) = ctx.step_down.clone().filter(|s| s.is_stepped_down()) else {
        return Err(CommandError::new(
            95,
            "NotSecondary",
            "Cannot freeze node when primary or running for election, state: Primary",
        ));
    };
    let secs = doc
        .get("replSetFreeze")
        .map_or(0, crate::misc_admin::number_int);
    let mut reply = Document::new();
    if secs == 0 {
        reply.insert("info", "unfreezing");
        state.unfreeze();
    } else {
        if secs == 1 {
            reply.insert("warning", "you really want to freeze for only 1 second?");
        }
        if let Ok(secs) = u64::try_from(secs) {
            state.freeze_for(Duration::from_secs(secs));
        }
    }
    reply.insert("ok", 1.0);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;
    use std::sync::Arc;

    fn ctx(replica_set: bool) -> CommandContext {
        let mut c = CommandContext::new(1);
        c.db_name = "admin".to_string();
        c.replica_set_name = replica_set.then(|| "secantus".to_string());
        c.step_down = Some(Arc::new(StepDownState::new()));
        c
    }

    #[test]
    fn a_standalone_answers_no_replication_enabled() {
        let e = replset_step_down(&doc! {"replSetStepDown": 5_i32}, &mut ctx(false)).unwrap_err();
        assert_eq!(e.code, 76);
        assert_eq!(e.errmsg, "not running with --replSet");
    }

    #[test]
    fn forced_step_down_makes_this_node_a_secondary() {
        let mut c = ctx(true);
        assert!(!c.step_down.as_ref().unwrap().is_stepped_down());
        replset_step_down(&doc! {"replSetStepDown": 30_i32, "force": true}, &mut c).unwrap();
        assert!(c.step_down.as_ref().unwrap().is_stepped_down());
    }

    #[test]
    fn a_zero_second_window_is_already_over() {
        let mut c = ctx(true);
        replset_step_down(&doc! {"replSetStepDown": 0_i32, "force": true}, &mut c).unwrap();
        assert!(!c.step_down.as_ref().unwrap().is_stepped_down());
    }

    #[test]
    fn becoming_primary_again_moves_the_topology_counter() {
        let state = StepDownState::new();
        assert_eq!(state.topology_counter(), 0);
        state.step_down_for(Duration::from_millis(30));
        assert_eq!(state.topology_counter(), 1);
        assert!(state.is_stepped_down());
        std::thread::sleep(Duration::from_millis(60));
        // The window lapsed: primary again, and that is a second change.
        assert_eq!(state.topology_counter(), 2);
        assert!(!state.is_stepped_down());
        assert_eq!(state.topology_counter(), 2, "bumped once, not per call");
    }

    #[test]
    fn stepping_down_twice_is_refused_while_secondary() {
        let mut c = ctx(true);
        replset_step_down(&doc! {"replSetStepDown": 30_i32, "force": true}, &mut c).unwrap();
        let e = replset_step_down(&doc! {"replSetStepDown": 30_i32, "force": true}, &mut c)
            .unwrap_err();
        assert_eq!(e.code, NOT_PRIMARY);
        assert_eq!(e.errmsg, "not primary so can't step down");
    }

    #[test]
    fn a_negative_period_is_refused() {
        let e = replset_step_down(
            &doc! {"replSetStepDown": -1_i32, "force": true},
            &mut ctx(true),
        )
        .unwrap_err();
        assert_eq!(e.code, 2);
        assert_eq!(e.errmsg, "stepdown period must be a positive integer");
    }

    #[test]
    fn a_non_numeric_period_is_accepted_under_force() {
        // Measured: mongod takes a string, a null and a double here.
        for value in [bson::Bson::String("x".into()), bson::Bson::Null] {
            let mut c = ctx(true);
            replset_step_down(&doc! {"replSetStepDown": value, "force": true}, &mut c).unwrap();
        }
    }

    #[test]
    fn unforced_step_down_shorter_than_the_catch_up_period_is_bad_value() {
        let e = replset_step_down(&doc! {"replSetStepDown": 9_i32}, &mut ctx(true)).unwrap_err();
        assert_eq!(e.code, 2);
        assert_eq!(
            e.errmsg,
            "stepdown period must be longer than secondaryCatchUpPeriodSecs"
        );
    }

    #[test]
    fn unforced_step_down_has_no_secondary_to_hand_over_to() {
        let e = replset_step_down(&doc! {"replSetStepDown": 60_i32}, &mut ctx(true)).unwrap_err();
        assert_eq!(e.code, 262);
        assert!(
            e.errmsg
                .starts_with("No electable secondaries caught up as of "),
            "{}",
            e.errmsg
        );
    }

    /// Measured on mongod 8.2.12 (2026-12-29).
    #[test]
    fn a_period_no_date_can_hold_is_refused_and_changes_nothing() {
        for (secs, message) in [
            (i64::MAX, "Overflow casting"),
            (9_223_372_036_854_776, "Overflow casting"),
            (
                9_223_372_036_854_775,
                "Overflow while adding 9223372036854775000ms to -",
            ),
        ] {
            let mut c = ctx(true);
            let asked = doc! {"replSetStepDown": secs, "force": true};
            let e = replset_step_down(&asked, &mut c).unwrap_err();
            assert_eq!(e.code, 159);
            assert!(e.errmsg.starts_with(message), "{}", e.errmsg);
            assert!(!c.step_down.as_ref().unwrap().is_stepped_down());
        }
        for secs in [f64::NAN, 1e300, f64::INFINITY, -1.0] {
            let asked = doc! {"replSetStepDown": secs, "force": true};
            let e = replset_step_down(&asked, &mut ctx(true)).unwrap_err();
            assert_eq!(
                (e.code, e.errmsg.as_str()),
                (2, "stepdown period must be a positive integer")
            );
        }
    }

    /// 2262 is the last year of mongod's Linux clock.
    #[test]
    fn a_step_down_that_ends_after_2262_is_made_and_is_an_error() {
        for (secs, code) in [
            (1_i64 << 32, None),
            (1 << 33, Some(159)),
            (1 << 40, Some(159)),
        ] {
            let mut c = ctx(true);
            let asked = doc! {"replSetStepDown": secs, "force": true};
            let answer = replset_step_down(&asked, &mut c);
            assert_eq!(answer.err().map(|e| e.code), code, "{secs}");
            assert!(c.step_down.as_ref().unwrap().is_stepped_down());
        }
    }

    #[test]
    fn freezing_holds_a_secondary_and_zero_lets_it_go() {
        let mut c = ctx(true);
        let state = c.step_down.clone().unwrap();
        let e = replset_freeze(&doc! {"replSetFreeze": 0}, &mut c).unwrap_err();
        assert_eq!(e.code, 95);
        state.step_down_for(Duration::from_millis(20));
        replset_freeze(&doc! {"replSetFreeze": 60}, &mut c).unwrap();
        replset_freeze(&doc! {"replSetFreeze": -5}, &mut c).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert!(state.is_stepped_down());
        let before = state.topology_counter();
        let reply = replset_freeze(&doc! {"replSetFreeze": 0}, &mut c).unwrap();
        assert_eq!(reply, doc! {"info": "unfreezing", "ok": 1.0});
        assert!(!state.is_stepped_down());
        assert_eq!(state.topology_counter(), before + 1);
    }

    #[test]
    fn the_catch_up_period_can_be_overridden() {
        // period 5 > catchUp 1, so validation passes and we reach the 262.
        let e = replset_step_down(
            &doc! {"replSetStepDown": 5_i32, "secondaryCatchUpPeriodSecs": 1_i32},
            &mut ctx(true),
        )
        .unwrap_err();
        assert_eq!(e.code, 262);
    }
}
