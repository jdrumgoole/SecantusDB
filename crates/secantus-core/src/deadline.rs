//! Cooperative `maxTimeMS` enforcement.
//!
//! `maxTimeMS` was parsed and validated exactly as mongod validates it, and
//! then ignored: the operation ran to completion and answered `ok`. mongod
//! aborts it and answers `50 MaxTimeMSExpired`. That is invisible on a fast
//! operation, and obvious the moment the budget is small enough for the work to
//! exceed it — measured 2026-09-28, a `createIndexes` over 100,000 documents
//! with `maxTimeMS: 1` returned `ok: 1.0` here and code 50 on mongod 8.2.11.
//!
//! A real deadline cannot be a parse-time check, because the thing being
//! bounded is elapsed time *inside* the handler. It is threaded here as a
//! THREAD-LOCAL, armed by `dispatch` around the handler call and polled from
//! the loops whose length is driven by the data — the storage scan, the
//! aggregation pipeline, the index build. Thread-local rather than a parameter
//! because the alternative is a deadline argument on every function between
//! `dispatch` and a document loop, most of which have nothing to do with time;
//! one connection thread handles one command at a time, which is what makes the
//! thread-local exact.
//!
//! Cooperative means the granularity is one poll: a single predicate evaluation
//! is never interrupted, so an operation can overrun by the cost of one
//! document. mongod's own enforcement is interrupt-point-based and has the same
//! property.
//!
//! This mirrors `src/secantus/deadline.py`, deliberately — the two servers
//! should overrun in the same places for the same reasons.

use std::cell::Cell;
use std::time::{Duration, Instant};

/// How often a polling loop actually reads the clock.
///
/// `Instant::now` is cheap but not free, and a scan calls [`check`] once per
/// document — at a million documents that is a million clock reads for a budget
/// measured in milliseconds. Polling every Nth call keeps the overhead off the
/// hot path while bounding the overrun to N documents.
pub const POLL_EVERY: u32 = 64;

/// The operation outlived its `maxTimeMS` budget.
///
/// Carries mongod's message verbatim; the command layer turns it into
/// `{ok: 0, code: 50, codeName: "MaxTimeMSExpired"}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaxTimeMsExpired;

impl MaxTimeMsExpired {
    pub const CODE: i32 = 50;
    pub const CODE_NAME: &'static str = "MaxTimeMSExpired";
    /// mongod's wording, measured rather than invented.
    pub const MESSAGE: &'static str = "operation exceeded time limit";
}

impl std::fmt::Display for MaxTimeMsExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(Self::MESSAGE)
    }
}

impl std::error::Error for MaxTimeMsExpired {}

#[derive(Clone, Copy)]
struct Armed {
    deadline: Instant,
}

thread_local! {
    static CURRENT: Cell<Option<Armed>> = const { Cell::new(None) };
    /// The running operation's kill flag (`killOp`), read by [`check`] even
    /// with no budget armed: a kill surfaces as the same error as a spent
    /// budget, and the command layer, which knows the operation was killed,
    /// reports it as mongod's 11601.
    static INTERRUPT: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> =
        const { std::cell::RefCell::new(None) };
    static INTERRUPT_TICKS: Cell<u32> = const { Cell::new(0) };
    /// Set while an expression is evaluated that no interrupt reaches.
    static OPAQUE: Cell<u32> = const { Cell::new(0) };
    /// Whether a poll has failed in the running command (see [`tripped`]):
    /// an interrupt some caller turned into a value is still its answer.
    static TRIPPED: Cell<bool> = const { Cell::new(false) };
    /// Whether it was killed for want of memory (see [`out_of_memory`]).
    static OUT_OF_MEMORY: Cell<bool> = const { Cell::new(false) };
    /// The running operation's interrupt checks (see [`check_for_interrupt`]).
    /// Shared so that `currentOp` can read a running operation's count
    /// from another thread, as mongod's row lists it.
    static CHECKS: std::sync::Arc<std::sync::atomic::AtomicI64> =
        std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
    /// When the running operation last yielded, or began (see [`check`]).
    static YIELD_MARK: Cell<Option<Instant>> = const { Cell::new(None) };
    /// The yield tracker's pings since the operation last yielded, or
    /// began (see [`interval_has_elapsed`]).
    static YIELD_PINGS: Cell<i32> = const { Cell::new(0) };
    /// Whether the running operation reads with no plan executor, so that
    /// no clock makes it check or yield (see [`own_checks_only`]).
    static OWN_CHECKS_ONLY: Cell<bool> = const { Cell::new(false) };
    /// The running operation's yields (see [`check`]). Shared, like
    /// [`CHECKS`], so that `currentOp` can read a running operation's
    /// `numYields` from another thread.
    static YIELDS: std::sync::Arc<std::sync::atomic::AtomicI64> =
        std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
    /// What a yield does besides its check, while a statement may yield
    /// (see [`yield_with`]).
    static YIELD_HOOK: std::cell::RefCell<Option<Relock>> =
        const { std::cell::RefCell::new(None) };
    /// Stage calls ([`tick_stages`]) until the pipeline's checker next checks.
    static EXPRESSION_TICK: Cell<u32> = const { Cell::new(EXPRESSION_CHECK_PERIOD) };
    /// Whether a check of the running operation was made somewhere mongod
    /// makes none, or one mongod makes is not made here (see [`unmatched`]).
    static UNMATCHED: Cell<bool> = const { Cell::new(false) };
    /// Whether the running operation's pipeline counted its checks as
    /// mongod's does (see [`pipeline_counted`]).
    static PIPELINE_COUNTED: Cell<bool> = const { Cell::new(false) };
    /// Whether the running operation's yields are not mongod's (see
    /// [`yields_unmodelled`]).
    static YIELDS_UNMODELLED: Cell<bool> = const { Cell::new(false) };
    /// Whether the running operation's read pinged the yield policy as
    /// mongod's slot-based engine does (see [`sbe_front_pinged`]).
    static SBE_FRONT_PINGED: Cell<bool> = const { Cell::new(false) };
}

/// What a statement does at a yield besides its check (see [`yield_with`]).
pub type Relock = std::rc::Rc<dyn Fn() -> Result<(), MaxTimeMsExpired>>;

/// mongod's `internalQueryExecYieldPeriodMS`: a plan executor yields --
/// and checks for interrupt -- once this long has passed since it last
/// yielded (`PlanYieldPolicy`'s `ElapsedTracker`, 8.2).
static YIELD_PERIOD_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(10);

/// mongod's `internalQueryExecYieldIterations` (an int, no validator, -1 by
/// default): a plan executor also yields once it has asked
/// `shouldYieldOrInterrupt` this many times, one for each `work()` call of
/// its plan (`ElapsedTracker::intervalHasElapsed`). Negative, only the
/// period decides.
static YIELD_ITERATIONS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// mongod's `ExpressionContext::InterruptChecker::kInterruptCheckPeriod`.
const EXPRESSION_CHECK_PERIOD: u32 = 128;

/// The yield period (`internalQueryExecYieldPeriodMS`), in milliseconds.
pub fn yield_period_ms() -> i64 {
    YIELD_PERIOD_MS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set the yield period, as `setParameter` does; returns the old one.
pub fn set_yield_period_ms(ms: i64) -> i64 {
    YIELD_PERIOD_MS.swap(ms, std::sync::atomic::Ordering::Relaxed)
}

/// The yield iterations (`internalQueryExecYieldIterations`), -1 by default.
pub fn yield_iterations() -> i32 {
    YIELD_ITERATIONS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set the yield iterations, as `setParameter` does; returns the old one.
pub fn set_yield_iterations(n: i32) -> i32 {
    YIELD_ITERATIONS.swap(n, std::sync::atomic::Ordering::Relaxed)
}

/// Whole milliseconds from `last` to `now`, as `ElapsedTracker` reads its
/// clock (`Date_t`, in milliseconds); none when `last` is still to come.
fn elapsed_ms(last: Instant, now: Instant) -> u64 {
    now.saturating_duration_since(last).as_millis() as u64
}

/// mongod's `ElapsedTracker::intervalHasElapsed`: true once
/// `internalQueryExecYieldIterations` pings have been made or more than
/// `internalQueryExecYieldPeriodMS` milliseconds have passed since the last
/// true (or since the tracker was reset), and then starts both again.
/// `ping`: the call is one of the plan executor's `work()` calls (see
/// [`work_units`]) and counts; a poll of the clock ([`check`]) does not.
fn interval_has_elapsed(period: i64, iterations: i32, ping: bool) -> bool {
    if ping && iterations >= 0 {
        let pings = YIELD_PINGS.with(|p| {
            let n = p.get().saturating_add(1);
            p.set(n);
            n
        });
        if pings >= iterations {
            YIELD_PINGS.with(|p| p.set(0));
            YIELD_MARK.with(|m| m.set(Some(Instant::now())));
            return true;
        }
    }
    let now = Instant::now();
    YIELD_MARK.with(|m| match m.get() {
        Some(last) if i128::from(elapsed_ms(last, now)) > i128::from(period) => {
            m.set(Some(now));
            YIELD_PINGS.with(|p| p.set(0));
            true
        }
        Some(_) => false,
        None => {
            m.set(Some(now));
            false
        }
    })
}

/// The pings the running operation's `ElapsedTracker` has counted since it
/// last said yes (`_pings`), which a slot-based plan's tracker keeps between
/// the operations of one cursor ([`set_yield_pings`], RM-355).
pub fn yield_pings() -> i32 {
    YIELD_PINGS.with(Cell::get)
}

/// Put back the pings a cursor's tracker had counted when its last operation
/// ended: the executor of a slot-based plan is saved and restored around a
/// `getMore`, with its `PlanYieldPolicy` and the tracker in it, which
/// counts on where it stopped (measured r8.2.11: batches of two over ten
/// groups at three iterations yield 4, 1, 0, 1, 1 and 0 times).
pub fn set_yield_pings(n: i32) {
    YIELD_PINGS.with(|p| p.set(n));
}

/// An operation begins on this thread: no interrupt checks, no yields, and
/// its yield clock starts now.
pub fn begin_operation() {
    CHECKS.with(|c| c.store(0, std::sync::atomic::Ordering::Relaxed));
    YIELDS.with(|c| c.store(0, std::sync::atomic::Ordering::Relaxed));
    YIELD_MARK.with(|m| m.set(Some(Instant::now())));
    YIELD_PINGS.with(|p| p.set(0));
    CONFLICTS.with(|c| c.store(0, std::sync::atomic::Ordering::Relaxed));
    EXPRESS_WRITE.with(|e| e.set(false));
    BACKOFF_INTERRUPTED.with(|b| b.set(false));
    INTERRUPT_TICKS.with(|t| t.set(0));
    EXPRESSION_TICK.with(|t| t.set(EXPRESSION_CHECK_PERIOD));
    UNMATCHED.with(|u| u.set(false));
    PIPELINE_COUNTED.with(|u| u.set(false));
    YIELDS_UNMODELLED.with(|u| u.set(false));
    SBE_FRONT_PINGED.with(|u| u.set(false));
}

/// The statement has its locks and builds its plan executor: the yield
/// clock starts again now. mongod's `PlanYieldPolicy` starts its
/// `ElapsedTracker` when the executor is made, after the command took its
/// locks, so a wait for a lock counts no yield: a delete held up by
/// `fsyncLock` for 0.3 s yields as one that was not (`numYield: 0` for three
/// documents; measured 8.2.11, 2026-12-01, RM-609).
pub fn start_yield_clock() {
    YIELD_MARK.with(|m| m.set(Some(Instant::now())));
    YIELD_PINGS.with(|p| p.set(0));
}

/// mongod's `OperationContext::checkForInterruptNoAssert`: counts one
/// check of the running operation (its line's `numInterruptChecks`), then
/// fails if it was killed or its budget is spent. mongod makes these at
/// fixed points -- dispatch, each lock it is granted, planning, a yield,
/// a cursor's check-in -- and its count is theirs (RM-360).
pub fn check_for_interrupt() -> Result<(), MaxTimeMsExpired> {
    bump_checks();
    if interrupted() || expired() || kill_for_memory() {
        return Err(trip());
    }
    Ok(())
}

/// Run `f`, whose interrupt checks are another thread's in mongod (an index
/// build's, which the build thread's line counts): they are not added to the
/// running operation's count, and its pipeline's checker is where it was.
/// A kill or an expired budget still ends them.
pub fn without_counting<R>(f: impl FnOnce() -> R) -> R {
    let before = interrupt_checks();
    let ticks = ticks_to_check();
    let out = f();
    resume_ticks(ticks);
    CHECKS.with(|c| c.store(before, std::sync::atomic::Ordering::Relaxed));
    out
}

/// A [`check_for_interrupt`] whose failure its caller handles: counted, and
/// `true` when the operation was killed or its budget spent, without
/// failing the command ([`tripped`]) -- mongod's check of a cursor checked
/// back in, which kills the cursor and still answers (RM-360).
pub fn check_quietly() -> bool {
    bump_checks();
    interrupted() || expired()
}

/// Count a check its caller makes against its own clock: an admission
/// queue's waiter, which checks each time it wakes, as mongod's
/// `TicketHolder` does (RM-360).
pub fn count_check() {
    bump_checks();
}

/// Count `n` checks of the running operation that are mongod's and not
/// where this server makes them, a fixed number measured for a shape of
/// command: the checks of a path it has not modelled (RM-1104).
pub fn count_checks(n: i64) {
    CHECKS.with(|c| c.fetch_add(n, std::sync::atomic::Ordering::Relaxed));
}

/// An index build begins on this thread: its own count of interrupt checks
/// starts at nothing. mongod runs a build on a thread of its own
/// (`IndexBuildsCoordinatorMongod-N`) whose line carries that thread's
/// `numInterruptChecks`, not the command's; this server builds on the
/// command's thread, so the build's checks are kept apart (RM-1104).
pub fn begin_build_checks() {
    BUILD_CHECKS.with(|c| c.set(0));
    BUILD_YIELDS.with(|c| c.set(0));
}

/// The index build's scan yielded: it let go of its locks and took them
/// again, which the build's lock model counts as the grants they are
/// (mongod yields every 1,000 documents it reads, RM-1104).
pub fn count_build_yield() {
    BUILD_YIELDS.with(|c| c.set(c.get() + 1));
}

/// The scan's yields so far ([`count_build_yield`]).
pub fn build_yields() -> i64 {
    BUILD_YIELDS.with(Cell::get)
}

/// The index build on this thread made `n` interrupt checks.
pub fn count_build_checks(n: i64) {
    BUILD_CHECKS.with(|c| c.set(c.get() + n));
}

/// The index build's interrupt checks so far ([`begin_build_checks`]).
pub fn build_checks() -> i64 {
    BUILD_CHECKS.with(Cell::get)
}

thread_local! {
    /// The index build's own interrupt checks (see [`begin_build_checks`]).
    static BUILD_CHECKS: Cell<i64> = const { Cell::new(0) };
    /// The index build's scan yields (see [`count_build_yield`]).
    static BUILD_YIELDS: Cell<i64> = const { Cell::new(0) };
}

/// The running operation's interrupt checks so far.
pub fn interrupt_checks() -> i64 {
    CHECKS.with(|c| c.load(std::sync::atomic::Ordering::Relaxed))
}

fn bump_checks() {
    if DRAINING.with(Cell::get) {
        return;
    }
    CHECKS.with(|c| c.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
}

thread_local! {
    /// The checks made are not counted: a read mongod never made, run here
    /// to learn what the part it did make cost ([`drain_uncounted`]).
    static DRAINING: Cell<bool> = const { Cell::new(false) };
}

/// Run `f`, a read to the end of a plan whose cursor let go of it part-way:
/// mongod ran only what the cursor asked for, so the checks the rest makes
/// are not counted ([`counted_again`] marks what of it was mongod's).
pub fn drain_uncounted<R>(f: impl FnOnce() -> R) -> R {
    let was = DRAINING.with(|d| d.replace(true));
    let out = f();
    DRAINING.with(|d| d.set(was));
    out
}

/// Run `f` with the checks it makes counted again, inside a
/// [`drain_uncounted`] read.
pub fn counted_again<R>(f: impl FnOnce() -> R) -> R {
    let was = DRAINING.with(|d| d.replace(false));
    let out = f();
    DRAINING.with(|d| d.set(was));
    out
}

/// This thread's interrupt-check counter, which [`begin_operation`] resets
/// and every check adds to: `currentOp` reads a running operation's
/// `numInterruptChecks` through it (RM-216).
pub fn interrupt_check_counter() -> std::sync::Arc<std::sync::atomic::AtomicI64> {
    CHECKS.with(std::sync::Arc::clone)
}

thread_local! {
    /// Storage-level collection locks this thread holds now.
    static STORAGE_LOCKS: Cell<u32> = const { Cell::new(0) };
}

/// A storage lock (a collection's `IX` or `X`) was taken on this thread. A
/// yield that finds one held cannot release the statement's other locks:
/// a request granted them would wait for the storage lock the yield still
/// holds, while the yield waits for it (RM-843).
pub fn storage_lock_taken() {
    STORAGE_LOCKS.with(|n| n.set(n.get() + 1));
}

/// The storage lock [`storage_lock_taken`] noted was released.
pub fn storage_lock_released() {
    STORAGE_LOCKS.with(|n| n.set(n.get().saturating_sub(1)));
}

/// Whether this thread holds a storage lock.
pub fn storage_lock_held() -> bool {
    STORAGE_LOCKS.with(|n| n.get() > 0)
}

/// The running operation's yields so far (its line's `numYields`).
pub fn yields() -> i64 {
    YIELDS.with(|y| y.load(std::sync::atomic::Ordering::Relaxed))
}

/// This thread's yield counter, which [`begin_operation`] resets and every
/// yield adds to: `currentOp` reads a running operation's `numYields`
/// through it (RM-216).
pub fn yield_counter() -> std::sync::Arc<std::sync::atomic::AtomicI64> {
    YIELDS.with(std::sync::Arc::clone)
}

/// The running operation reached a check mongod makes that this server
/// does not make in the same place yet, so its count is not mongod's and
/// its line prints none (RM-360).
pub fn unmatched() {
    UNMATCHED.with(|u| u.set(true));
}

/// Whether [`unmatched`] was called since the operation began.
pub fn is_unmatched() -> bool {
    UNMATCHED.with(Cell::get)
}

/// The running operation read an aggregation pipeline whose checks are
/// made where mongod's are: one its query layer runs whole, or one whose
/// stages after its `$cursor` stage are each counted (RM-360). An
/// `aggregate`, or a `getMore` of its cursor, prints its count only then.
pub fn pipeline_counted() {
    PIPELINE_COUNTED.with(|u| u.set(true));
}

/// Whether [`pipeline_counted`] was called since the operation began.
pub fn is_pipeline_counted() -> bool {
    PIPELINE_COUNTED.with(Cell::get)
}

/// The running operation ran a plan whose yield-policy pings are not
/// modelled (a slot-based engine's stage this server cannot count, or a
/// cursor whose pings fall in `getMore`s): its `numYields` is not known, so
/// its line and profile entry print none rather than a wrong figure while
/// `internalQueryExecYieldIterations` makes them the pings (RM-355).
pub fn yields_unmodelled() {
    YIELDS_UNMODELLED.with(|u| u.set(true));
}

/// Whether [`yields_unmodelled`] was called since the operation began.
pub fn is_yields_unmodelled() -> bool {
    YIELDS_UNMODELLED.with(Cell::get)
}

/// The yields the running operation reports: `None` when
/// [`yields_unmodelled`] was called and `internalQueryExecYieldIterations`
/// is set, which is what makes a count of pings the yields.
pub fn reported_yields() -> Option<i64> {
    let unknown = YIELDS_UNMODELLED.with(Cell::get) && yield_iterations() >= 0;
    (!unknown).then(yields)
}

/// The read of the running operation pinged the yield policy as mongod's
/// slot-based engine does (see `explain::stream::Stream::ping_works`).
pub fn sbe_front_pinged() {
    SBE_FRONT_PINGED.with(|u| u.set(true));
}

/// Whether [`sbe_front_pinged`] was called since the operation began.
pub fn is_sbe_front_pinged() -> bool {
    SBE_FRONT_PINGED.with(Cell::get)
}

/// mongod's `exec::agg::Stage::getNext`, `n` times over: each call ticks
/// the pipeline's `ExpressionContext` interrupt checker, which checks the
/// operation every 128th tick (`InterruptChecker`, 8.2) (RM-360).
pub fn tick_stages(n: u64) -> Result<(), MaxTimeMsExpired> {
    let mut left = n;
    while left > 0 {
        let tick = EXPRESSION_TICK.with(Cell::get) as u64;
        if left < tick {
            EXPRESSION_TICK.with(|t| t.set((tick - left) as u32));
            return Ok(());
        }
        left -= tick;
        EXPRESSION_TICK.with(|t| t.set(EXPRESSION_CHECK_PERIOD));
        check_for_interrupt()?;
    }
    Ok(())
}

/// The pipeline interrupt checker's ticks to its next check, which a cursor
/// keeps between its batches, as mongod's `ExpressionContext` lives with
/// the cursor's pipeline (see [`resume_ticks`]).
pub fn ticks_to_check() -> u32 {
    EXPRESSION_TICK.with(Cell::get)
}

/// Resume a cursor's pipeline interrupt checker where its last batch left
/// it ([`ticks_to_check`]).
pub fn resume_ticks(ticks: u32) {
    EXPRESSION_TICK.with(|t| t.set(ticks.clamp(1, EXPRESSION_CHECK_PERIOD)));
}

/// A fresh pipeline's interrupt checker: its first check is 128 ticks away.
pub const FRESH_TICKS: u32 = EXPRESSION_CHECK_PERIOD;

/// Restores the previous yield behaviour when dropped.
#[must_use = "the statement stops yielding when this guard drops"]
pub struct YieldGuard(Option<Relock>);

impl Drop for YieldGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        YIELD_HOOK.with(|h| *h.borrow_mut() = previous);
    }
}

/// Let the running statement yield: at each yield [`check`] runs `relock`
/// after its check -- mongod releases the statement's locks and takes them
/// again, and each grant checks for interrupt too. Without one (a
/// statement inside a transaction, whose locks cannot be released) a yield
/// is mongod's `INTERRUPT_ONLY` policy: the check alone, and no yield
/// counted.
pub fn yield_with(relock: Relock) -> YieldGuard {
    YieldGuard(YIELD_HOOK.with(|h| h.borrow_mut().replace(relock)))
}

/// No yields until the guard drops: a statement that cannot release its
/// locks, mongod's `INTERRUPT_ONLY`.
pub fn no_yields() -> YieldGuard {
    YieldGuard(YIELD_HOOK.with(|h| h.borrow_mut().take()))
}

/// No clock-driven check or yield on this thread until the guard drops:
/// an operation that reads with no plan executor and so no yield policy,
/// as mongod's `dbCheck` hasher does through its throttle cursors. It
/// checks for an interrupt only where it says so (RM-688).
pub fn own_checks_only() -> OwnChecksGuard {
    OwnChecksGuard(OWN_CHECKS_ONLY.with(|o| o.replace(true)))
}

/// Restores clock-driven checks when dropped (see [`own_checks_only`]).
#[must_use = "clock-driven checks come back when this guard drops"]
pub struct OwnChecksGuard(bool);

impl Drop for OwnChecksGuard {
    fn drop(&mut self) {
        OWN_CHECKS_ONLY.with(|o| o.set(self.0));
    }
}

/// Whether one of this command's polls has failed -- a kill or a spent
/// budget -- since its [`trip_scope`] began, even if the caller that saw
/// it carried on: a filter that reads an error as a non-match, say. mongod
/// fails the operation at its interrupt point; this is how the command layer
/// learns of one it would otherwise have answered `ok` (RM-313).
pub fn tripped() -> bool {
    TRIPPED.with(Cell::get)
}

/// Kill the running operation if the process has no memory left for it. A
/// host would end a mongod whole.
fn kill_for_memory() -> bool {
    kill_unless_room_for(0)
}

fn kill_unless_room_for(bytes: usize) -> bool {
    if crate::process_memory::room_for(bytes) {
        return false;
    }
    // One no kill can reach (a background job's) is not ended by this either.
    INTERRUPT.with(|c| {
        c.borrow().as_ref().is_some_and(|flag| {
            flag.store(true, std::sync::atomic::Ordering::Release);
            OUT_OF_MEMORY.with(|o| o.set(true));
            true
        })
    })
}

/// Whether the running operation was killed because the process had no memory
/// left for it.
pub fn out_of_memory() -> bool {
    OUT_OF_MEMORY.with(Cell::get)
}

fn trip() -> MaxTimeMsExpired {
    TRIPPED.with(|t| t.set(true));
    MaxTimeMsExpired
}

/// Restores interrupt checks in expressions when dropped.
#[must_use = "expressions are interruptible again when this guard drops"]
pub struct OpaqueGuard(());

impl Drop for OpaqueGuard {
    fn drop(&mut self) {
        OPAQUE.with(|o| o.set(o.get().saturating_sub(1)));
    }
}

/// Evaluate expressions that neither `killOp` nor `maxTimeMS` interrupts
/// until the guard drops: a collection validator's. mongod parses a
/// validator once, with no operation to check, so an insert killed while
/// its validator runs still inserts, and the kill reaches it only when it
/// waits for its write concern (measured 8.2.11, 2026-10-27: a 300-document
/// insert through a slow `$expr` validator, killed after 0.9 s, inserted all
/// 300). Here it also keeps a check that treats an error as passing from
/// reading an interrupt as a document that passes.
pub fn opaque() -> OpaqueGuard {
    OPAQUE.with(|o| o.set(o.get() + 1));
    OpaqueGuard(())
}

/// The check from inside an expression, after its `done`th element of a
/// `$map`, `$filter` or `$reduce`, where a single evaluation can run for
/// seconds: mongod 8.2.11 checks the operation, counted, after every tenth
/// element of each evaluation, its count starting again with the next
/// evaluation (measured 2026-11-16: a `$map` of 9 elements checks none, of
/// 10 to 19 once, of 50 five times per document; a `$filter` stopped by
/// its `limit` at 10 once; RM-360). Not under [`opaque`].
pub fn check_expression(done: usize) -> Result<(), MaxTimeMsExpired> {
    if !done.is_multiple_of(EXPRESSION_ELEMENT_PERIOD) || OPAQUE.with(Cell::get) > 0 {
        return Ok(());
    }
    check_for_interrupt()
}

/// The elements of a `$map`, `$filter` or `$reduce` between its checks.
const EXPRESSION_ELEMENT_PERIOD: usize = 10;

/// Restores the previous kill flag when dropped.
#[must_use = "the kill flag is uninstalled when this guard drops"]
pub struct InterruptGuard {
    previous: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        INTERRUPT.with(|c| *c.borrow_mut() = previous);
    }
}

/// Install the running operation's kill flag on this thread.
pub fn watch_interrupt(flag: std::sync::Arc<std::sync::atomic::AtomicBool>) -> InterruptGuard {
    let previous = INTERRUPT.with(|c| c.borrow_mut().replace(flag));
    InterruptGuard { previous }
}

/// Scopes [`tripped`] to one command: cleared when made, and on drop the
/// enclosing command's flag again, with this one's failed poll added -- an
/// inner command's interrupt is the outer one's too.
#[must_use = "the scope ends when this guard drops"]
pub struct TripScope {
    outer: bool,
}

impl Drop for TripScope {
    fn drop(&mut self) {
        let outer = self.outer;
        TRIPPED.with(|t| t.set(outer || t.get()));
    }
}

/// Start counting failed polls for one command (see [`tripped`]).
pub fn trip_scope() -> TripScope {
    OUT_OF_MEMORY.with(|o| o.set(false));
    TripScope {
        outer: TRIPPED.with(|t| t.replace(false)),
    }
}

/// Whether the running operation has been killed.
pub fn interrupted() -> bool {
    INTERRUPT.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire))
    })
}

/// Restores the previous budget when dropped, so a handler that dispatches an
/// inner command cannot silently widen its own limit.
#[must_use = "the deadline is disarmed when this guard drops"]
pub struct Guard {
    previous: Option<Armed>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let previous = self.previous;
        CURRENT.with(|c| c.set(previous));
    }
}

/// Arm this thread's deadline for `max_time_ms`.
///
/// `None` or a non-positive value means "no limit" — mongod's own encoding of
/// an absent budget — and arms nothing, so the polling loops keep their fast
/// path when the caller did not ask for a timeout.
pub fn arm(max_time_ms: Option<i64>) -> Guard {
    let previous = CURRENT.with(|c| c.get());
    if let Some(ms) = max_time_ms.filter(|ms| *ms > 0) {
        let armed = Armed {
            deadline: Instant::now() + Duration::from_millis(ms as u64),
        };
        CURRENT.with(|c| c.set(Some(armed)));
    }
    Guard { previous }
}

/// [`arm`], the budget counted from `since` rather than from now: an
/// operation's `maxTimeMS` runs from where mongod starts it, before the
/// operation waits for admission, so the time it queued is spent from it.
pub fn arm_since(since: Instant, max_time_ms: Option<i64>) -> Guard {
    let previous = CURRENT.with(|c| c.get());
    if let Some(ms) = max_time_ms.filter(|ms| *ms > 0) {
        let armed = Armed {
            deadline: since + Duration::from_millis(ms as u64),
        };
        CURRENT.with(|c| c.set(Some(armed)));
    }
    Guard { previous }
}

/// Neither the budget nor the kill flag, until the guard drops: for work an
/// operation must finish whatever happened to it -- the abort of an index
/// build its own interruption caused (RM-187).
pub fn suspend() -> (Guard, InterruptGuard) {
    let budget = Guard {
        previous: CURRENT.with(|c| c.replace(None)),
    };
    let interrupt = InterruptGuard {
        previous: INTERRUPT.with(|c| c.borrow_mut().take()),
    };
    (budget, interrupt)
}

/// Has this thread's deadline passed? `false` when nothing is armed.
pub fn expired() -> bool {
    CURRENT.with(|c| match c.get() {
        Some(a) => Instant::now() >= a.deadline,
        None => false,
    })
}

/// Milliseconds left on this thread's budget, or `None` if unarmed.
pub fn remaining_ms() -> Option<f64> {
    CURRENT.with(|c| {
        c.get().map(|a| {
            a.deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f64()
                * 1000.0
        })
    })
}

/// Whether the process still has memory for the running operation: in every
/// loop that keeps something for each row. It is no yield point, so it is for
/// the loops where mongod has none too; [`check`] does it as well. Many
/// operations at once can take what is left between two yields.
pub fn check_memory() -> Result<(), MaxTimeMsExpired> {
    if crate::process_memory::exhausted_often() && kill_for_memory() {
        return Err(trip());
    }
    Ok(())
}

/// [`check_memory`] before one value of about `bytes` is made, which no loop
/// could stop half way.
pub fn check_memory_for(bytes: usize) -> Result<(), MaxTimeMsExpired> {
    /// Less than this is not worth a look of its own.
    const LARGE: usize = 256 << 10;
    if bytes >= LARGE && kill_unless_room_for(bytes) {
        return Err(trip());
    }
    check_memory()
}

/// The plan executor's yield point, called from every loop whose length is
/// driven by the data -- the storage scans, the pipeline, the sorter, the
/// index build.
///
/// It is mongod's `PlanYieldPolicy::shouldYieldOrInterrupt`: once
/// [`yield_period_ms`] (`internalQueryExecYieldPeriodMS`, 10 ms) has passed
/// since the operation began or last yielded, the operation yields, and
/// the yield is where it checks for interrupt ([`check_for_interrupt`]) --
/// mongod checks a read for `killOp` and `maxTimeMS` nowhere else while it
/// runs (RM-360). A yield also counts in `numYields` and takes the
/// statement's locks again ([`yield_with`]). The clock is read every
/// [`POLL_EVERY`] calls, so the poll costs a thread-local increment.
pub fn check() -> Result<(), MaxTimeMsExpired> {
    check_memory()?;
    let tick = INTERRUPT_TICKS.with(|t| {
        let n = t.get().wrapping_add(1);
        t.set(n);
        n
    });
    if !tick.is_multiple_of(POLL_EVERY) {
        return Ok(());
    }
    yield_point().map(|_| ())
}

/// Fail if the operation was killed or its budget is spent, in work where
/// mongod neither yields nor counts a check, such as parsing a geometry or
/// planning a query: no yield, no count. The clock is read every
/// [`POLL_EVERY`] calls.
pub fn poll() -> Result<(), MaxTimeMsExpired> {
    let tick = POLLS.with(|t| {
        let n = t.get().wrapping_add(1);
        t.set(n);
        n
    });
    if tick.is_multiple_of(POLL_EVERY) {
        poll_now()
    } else {
        Ok(())
    }
}

/// [`poll`], reading the clock on this call: between steps that each take
/// long themselves.
pub fn poll_now() -> Result<(), MaxTimeMsExpired> {
    if interrupted() || expired() {
        return Err(trip());
    }
    Ok(())
}

thread_local! {
    static POLLS: Cell<u32> = const { Cell::new(0) };
}

/// [`check`] at one of a plan executor's own work boundaries, where mongod
/// asks `shouldYieldOrInterrupt` before every `work()` call: the clock is
/// read on every call, not every [`POLL_EVERY`]th. True when the statement
/// yielded -- released and retook its locks, so that what it reads next is
/// read at a new snapshot -- and false when it did not, or could not (no
/// statement locks: [`no_yields`]).
pub fn yield_point() -> Result<bool, MaxTimeMsExpired> {
    let period = yield_period_ms();
    if period < 0 || OWN_CHECKS_ONLY.with(Cell::get) {
        return Ok(false);
    }
    if !interval_has_elapsed(period, yield_iterations(), false) {
        return Ok(false);
    }
    relock()
}

/// What a multi-document write asks of the read its candidates come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pull {
    /// The next rows.
    Rows,
    /// The next rows, the read yielding where mongod's executor does between
    /// the documents of a batched delete or a multi-document update.
    RowsAtBoundaries,
    /// No rows: the write is between two documents, and the read yields if
    /// its period has passed. The read does it, not the write, because what
    /// it finds after -- its collection or an index of its plan dropped --
    /// ends it (RM-843).
    Yield,
}

/// Whether the next [`yield_point`] would yield: the period has passed. The
/// clock is not moved, so a caller with something to finish before it lets
/// its locks go can do that first (RM-843).
pub fn yield_due() -> bool {
    let period = yield_period_ms();
    if period < 0 || OWN_CHECKS_ONLY.with(Cell::get) {
        return false;
    }
    YIELD_MARK.with(|m| match m.get() {
        Some(last) => i128::from(elapsed_ms(last, Instant::now())) > i128::from(period),
        None => {
            m.set(Some(Instant::now()));
            false
        }
    })
}

/// A plan executor made `n` calls of `work()`: mongod asks its
/// `PlanYieldPolicy::shouldYieldOrInterrupt` before each, which is one ping
/// of the `ElapsedTracker`, and the executor yields -- checks for interrupt,
/// and takes the statement's locks again -- each time it says so
/// (`internalQueryExecYieldIterations`). Only what a plan's stages counted
/// as works is a ping; the polls of [`check`] are not. With no iterations
/// set the period decides, and [`check`] has polled it already. True when
/// the statement yielded.
pub fn work_units(n: i64) -> Result<bool, MaxTimeMsExpired> {
    work_units_with(n, yield_iterations(), yield_period_ms())
}

fn work_units_with(n: i64, iterations: i32, period: i64) -> Result<bool, MaxTimeMsExpired> {
    if iterations < 0 || period < 0 || OWN_CHECKS_ONLY.with(Cell::get) {
        return Ok(false);
    }
    let mut yielded = false;
    for _ in 0..n {
        if interval_has_elapsed(period, iterations, true) {
            yielded |= relock()?;
        }
    }
    Ok(yielded)
}

/// A plan executor whose yield policy is `INTERRUPT_ONLY` made `n` calls of
/// `work()`, over a tracker of its own: each call asks
/// `shouldYieldOrInterrupt`, one ping of a fresh `ElapsedTracker`, and when
/// the iterations (`internalQueryExecYieldIterations`) say so the executor
/// checks for interrupt and nothing more (`PlanYieldPolicy::
/// yieldOrInterrupt`, r8.2.11: an interrupt-only policy returns
/// `checkForInterruptNoAssert`, with no yield and no locks let go). It is
/// the policy of the plan `writeToImageCollection` runs to keep a retryable
/// `findAndModify`'s image (`oplog.cpp`, `request.setYieldPolicy`): its
/// update stage answers EOF on its first `work()`, so one ping, which the
/// iterations 0 and 1 hit (a negative setting leaves the period, and a
/// fresh tracker has none elapsed). The statement's own tracker is not
/// touched.
pub fn interrupt_only_pings(n: i64) -> Result<(), MaxTimeMsExpired> {
    let iterations = yield_iterations();
    if iterations < 0 || OWN_CHECKS_ONLY.with(Cell::get) {
        return Ok(());
    }
    let mut pings = 0i64;
    for _ in 0..n {
        pings += 1;
        if pings >= i64::from(iterations) {
            pings = 0;
            check_for_interrupt()?;
        }
    }
    Ok(())
}

/// A yield a plan asks for whatever the clock says (`NEED_YIELD`): a
/// forward scan of the oplog's, as it waits for the writes in flight. As at
/// [`yield_point`], whose next yield is a period from this one, the
/// operation checks for interrupt and takes its locks again.
pub fn yield_now() -> Result<bool, MaxTimeMsExpired> {
    YIELD_MARK.with(|m| m.set(Some(Instant::now())));
    YIELD_PINGS.with(|p| p.set(0));
    relock()
}

/// Runs what it is given with the thread's locks and execution ticket let go,
/// and takes them again.
type RunWithout = fn(&mut dyn FnMut());

thread_local! {
    /// How long the yield under way sleeps with its locks let go
    /// ([`yield_pause`]).
    static YIELD_PAUSE: Cell<Option<Duration>> = const { Cell::new(None) };
    /// Whether the last interrupt was met backing off from a write conflict.
    static BACKOFF_INTERRUPTED: Cell<bool> = const { Cell::new(false) };
    /// What runs a wait with the operation's execution ticket returned, for
    /// a statement with no locks of its own to yield.
    static UNTICKETED: Cell<Option<RunWithout>> = const { Cell::new(None) };
}

/// Set how this thread waits without its execution ticket; the previous way
/// comes back, for the caller to restore.
pub fn set_unticketed(run: Option<RunWithout>) -> Option<RunWithout> {
    UNTICKETED.with(|u| u.replace(run))
}

/// Run `wait` with the operation's execution ticket returned, and take one
/// again after. A wait for another operation needs this: that one may be
/// waiting for a ticket.
pub fn unticketed(wait: &mut dyn FnMut()) {
    match UNTICKETED.with(Cell::get) {
        Some(run) => run(wait),
        None => wait(),
    }
}

/// Called by a yield between letting its locks and ticket go and taking them
/// again: sleep there, if the yield is a write conflict's backoff.
pub fn yield_pause() {
    if let Some(pause) = YIELD_PAUSE.with(Cell::take) {
        std::thread::sleep(pause);
    }
}

thread_local! {
    /// The write conflicts the running operation met (`writeConflicts`).
    static CONFLICTS: std::sync::Arc<std::sync::atomic::AtomicI64> = Default::default();
    /// Whether the running write statement has an express plan.
    static EXPRESS_WRITE: Cell<bool> = const { Cell::new(false) };
}

fn note_conflicts(n: i64) {
    CONFLICTS.with(|c| c.fetch_add(n, std::sync::atomic::Ordering::Relaxed));
}

/// A write statement begins: whether mongod runs it with an express plan
/// (one document by its `_id`), whose conflicts count once each.
pub fn begin_write_statement(express: bool) {
    EXPRESS_WRITE.with(|e| e.set(express));
}

/// A write in a user transaction met a conflict, which ends it.
pub fn conflict_in_transaction() {
    note_conflicts(1);
}

/// The running operation's write conflicts so far.
pub fn conflicts() -> i64 {
    CONFLICTS.with(|c| c.load(std::sync::atomic::Ordering::Relaxed))
}

/// This thread's conflict counter, which `currentOp` reads a running
/// operation's `writeConflicts` through, as [`yield_counter`]'s.
pub fn conflict_counter() -> std::sync::Arc<std::sync::atomic::AtomicI64> {
    CONFLICTS.with(std::sync::Arc::clone)
}

/// How long mongod sleeps after a write's `attempt`th conflict in a row
/// (`logAndBackoff`): not at all for the first few, then ever longer.
fn conflict_pause(attempt: u64) -> Duration {
    Duration::from_millis(match attempt {
        0..=3 => 0,
        4..=9 => 1,
        10..=99 => 5,
        _ => 10,
    })
}

/// A write met another's uncommitted write, and is about to try again
/// (`attempt` counts from 1). As mongod's plan executor and its
/// `writeConflictRetry` do, the statement yields: it checks for interrupt,
/// lets its locks and its execution ticket go, sleeps, and takes them again.
/// Slept through holding the ticket, enough waiting writers left none for
/// the transaction they waited on, which could then neither run its next
/// statement nor commit until its lifetime ran out.
///
/// `counted`: whether it counts as a yield of the statement's plan
/// (`numYields`); an insert, which has no plan, counts none.
pub fn conflict_backoff(attempt: u64, counted: bool) -> Result<(), MaxTimeMsExpired> {
    let pause = conflict_pause(attempt);
    // The classic engine records a conflict where its stage meets it and
    // again as its executor backs off (measured 8.2.11, 2026-12-29: 104
    // `writeConflicts` for 52 `numYields`, and 53 for 53 by `_id`).
    let classic = counted && !EXPRESS_WRITE.with(Cell::get);
    note_conflicts(if classic { 2 } else { 1 });
    let waited = (|| {
        check_for_interrupt()?;
        YIELD_MARK.with(|m| m.set(Some(Instant::now())));
        YIELD_PINGS.with(|p| p.set(0));
        if let Some(relock) = YIELD_HOOK.with(|h| h.borrow().clone()) {
            if counted {
                YIELDS.with(|y| y.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            }
            YIELD_PAUSE.with(|p| p.set(Some(pause)));
            let taken = relock();
            // A hook with nothing to let go did not sleep.
            yield_pause();
            return taken;
        }
        unticketed(&mut || std::thread::sleep(pause));
        Ok(())
    })();
    BACKOFF_INTERRUPTED.with(|b| b.set(waited.is_err()));
    waited
}

/// Whether the statement's interrupt was met backing off from a write
/// conflict, where mongod reports it bare and not as its plan's; asking
/// forgets it.
pub fn take_backoff_interrupted() -> bool {
    BACKOFF_INTERRUPTED.with(Cell::take)
}

/// Check for interrupt, and take the statement's locks again: false where
/// it has none to take ([`no_yields`]).
fn relock() -> Result<bool, MaxTimeMsExpired> {
    check_for_interrupt()?;
    let relock = YIELD_HOOK.with(|h| h.borrow().clone());
    if let Some(relock) = relock {
        YIELDS.with(|y| y.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        relock()?;
        return Ok(true);
    }
    Ok(false)
}

/// [`check`] without the poll interval — for coarse call sites.
///
/// Use it between pipeline STAGES or once per batch, where the call happens a
/// handful of times and skipping 63 of every 64 would mean skipping the check
/// entirely.
pub fn check_now() -> Result<(), MaxTimeMsExpired> {
    if expired() || interrupted() {
        return Err(trip());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A budget armed from a moment already past has that much less left.
    #[test]
    fn a_budget_armed_since_a_past_moment_is_partly_spent() {
        let since = Instant::now() - Duration::from_millis(50);
        let _g = arm_since(since, Some(60));
        let left = remaining_ms().unwrap();
        assert!(left <= 10.0, "{left}");
        let _g = arm_since(since, Some(40));
        assert!(expired());
    }

    /// mongod's `ElapsedTracker`: the iterations yield on the call that
    /// makes them, the pings start again at each yield, a clock poll is no
    /// ping, and a negative setting leaves the period alone to decide. The
    /// settings are given, not the process's, which other tests read.
    #[test]
    fn work_units_yield_every_iterations_pings() {
        use std::rc::Rc;
        const DAY: i64 = 86_400_000;
        begin_operation();
        let relocks = Rc::new(Cell::new(0));
        let seen = relocks.clone();
        let _hook = yield_with(Rc::new(move || {
            seen.set(seen.get() + 1);
            Ok(())
        }));
        // No iterations: pings are nothing, and the period is a day.
        assert_eq!(work_units_with(1000, -1, DAY), Ok(false));
        assert_eq!(yields(), 0);
        // 100 iterations: 1,001 works yield ten times, polls of the clock
        // between them adding no ping.
        begin_operation();
        YIELD_MARK.with(|m| m.set(Some(Instant::now() + Duration::from_secs(3600))));
        for _ in 0..POLL_EVERY * 2 {
            check().unwrap();
        }
        assert_eq!(work_units_with(99, 100, DAY), Ok(false));
        assert_eq!(work_units_with(1, 100, DAY), Ok(true), "the hundredth ping");
        assert_eq!(work_units_with(901, 100, DAY), Ok(true));
        assert_eq!(yields(), 10);
        assert_eq!(relocks.get(), 10);
        // Zero iterations: every ping yields.
        begin_operation();
        work_units_with(3, 0, DAY).unwrap();
        assert_eq!(yields(), 3);
        // The clock yields too, with the pings out of reach: more than the
        // period since the last yield, in whole milliseconds.
        begin_operation();
        YIELD_MARK.with(|m| m.set(Some(Instant::now() - Duration::from_millis(30))));
        assert_eq!(work_units_with(1, i32::MAX, 10), Ok(true));
        assert_eq!(work_units_with(1, i32::MAX, 10), Ok(false));
        // A kill ends the operation at the yield's check.
        begin_operation();
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let _kill = watch_interrupt(flag);
        assert_eq!(work_units_with(1, 2, DAY), Ok(false));
        assert_eq!(work_units_with(1, 2, DAY), Err(MaxTimeMsExpired));
    }

    /// Nothing armed must cost nothing and never fire — the fast path every
    /// command without `maxTimeMS` takes.
    #[test]
    fn unarmed_never_expires() {
        assert!(!expired());
        assert_eq!(remaining_ms(), None);
        for _ in 0..POLL_EVERY * 4 {
            check().expect("unarmed check must not error");
        }
        check_now().expect("unarmed check_now must not error");
    }

    #[test]
    fn a_zero_or_negative_budget_arms_nothing() {
        for ms in [Some(0), Some(-1), None] {
            let _g = arm(ms);
            assert!(!expired(), "{ms:?} must mean no limit");
            assert_eq!(remaining_ms(), None);
        }
    }

    #[test]
    fn an_armed_budget_reports_remaining_and_then_expires() {
        let _g = arm(Some(50));
        assert!(remaining_ms().is_some_and(|r| r > 0.0 && r <= 50.0));
        assert!(!expired());
        std::thread::sleep(Duration::from_millis(70));
        assert!(expired());
        assert_eq!(check_now(), Err(MaxTimeMsExpired));
    }

    /// `check` is mongod's yield point: a spent budget is reported only at
    /// a yield, once the yield period has passed since the operation began,
    /// and only on a call that reads the clock (every `POLL_EVERY`th).
    #[test]
    fn check_reports_a_spent_budget_only_at_a_yield() {
        begin_operation();
        let _g = arm(Some(1));
        std::thread::sleep(Duration::from_millis(5));
        // The yield clock is set, not slept against: a 5ms sleep on a loaded
        // machine overran the 10ms period and the first poll yielded
        // (2026-11-09, load 10-17).
        let period = Duration::from_millis(yield_period_ms() as u64);
        YIELD_MARK.with(|m| m.set(Some(Instant::now() + Duration::from_secs(3600))));
        for _ in 0..POLL_EVERY * 4 {
            assert_eq!(check(), Ok(()), "no yield before the period passes");
        }
        assert_eq!(interrupt_checks(), 0);
        YIELD_MARK.with(|m| m.set(Some(Instant::now() - period - Duration::from_millis(2))));
        let failed = (0..POLL_EVERY).position(|_| check().is_err());
        assert!(
            failed.is_some(),
            "the first poll past the period yields and checks"
        );
        assert_eq!(interrupt_checks(), 1, "a yield checks once");
        assert_eq!(
            yields(),
            0,
            "with no statement locks to retake, nothing is yielded"
        );
    }

    /// A statement that can yield counts the yield and retakes its locks,
    /// each grant a check of its own.
    #[test]
    fn a_yield_retakes_the_statements_locks() {
        begin_operation();
        let relocks = std::rc::Rc::new(Cell::new(0));
        let seen = relocks.clone();
        let _y = yield_with(std::rc::Rc::new(move || {
            seen.set(seen.get() + 1);
            check_for_interrupt()
        }));
        std::thread::sleep(Duration::from_millis(yield_period_ms() as u64 + 2));
        for _ in 0..POLL_EVERY {
            check().unwrap();
        }
        assert_eq!((yields(), relocks.get(), interrupt_checks()), (1, 1, 2));
    }

    /// A work boundary reads the clock on every call, not every
    /// `POLL_EVERY`th, and says whether it yielded: a batched delete reads
    /// what it staged before a yield again (RM-501).
    #[test]
    fn a_work_boundary_yields_on_its_first_call_past_the_period() {
        begin_operation();
        let period = Duration::from_millis(yield_period_ms() as u64);
        let _y = yield_with(std::rc::Rc::new(check_for_interrupt));
        YIELD_MARK.with(|m| m.set(Some(Instant::now() + Duration::from_secs(3600))));
        assert_eq!(yield_point(), Ok(false), "no yield before the period");
        YIELD_MARK.with(|m| m.set(Some(Instant::now() - period - Duration::from_millis(2))));
        assert_eq!(yield_point(), Ok(true), "the first call past it yields");
        assert_eq!(yields(), 1);
        // Without statement locks to release there is no yield to report.
        let _none = no_yields();
        YIELD_MARK.with(|m| m.set(Some(Instant::now() - period - Duration::from_millis(2))));
        assert_eq!(yield_point(), Ok(false));
        assert_eq!(yields(), 1);
    }

    /// A reader with no plan executor (a `dbCheck` run) neither checks nor
    /// yields for the clock, however long it waited (RM-688).
    #[test]
    fn own_checks_only_stops_the_clock() {
        begin_operation();
        let period = Duration::from_millis(yield_period_ms() as u64);
        let _y = yield_with(std::rc::Rc::new(check_for_interrupt));
        {
            let _own = own_checks_only();
            YIELD_MARK.with(|m| m.set(Some(Instant::now() - period - Duration::from_millis(2))));
            assert_eq!(yield_point(), Ok(false));
            assert_eq!((yields(), interrupt_checks()), (0, 0));
        }
        assert_eq!(yield_point(), Ok(true), "the clock is back after the guard");
    }

    /// A nested command must not be able to widen the budget it runs under,
    /// and the outer budget must survive the inner one.
    #[test]
    fn nesting_restores_the_outer_budget() {
        let _outer = arm(Some(10_000));
        let outer_left = remaining_ms().unwrap();
        {
            let _inner = arm(Some(5));
            assert!(remaining_ms().unwrap() <= 5.0, "inner narrows");
        }
        let restored = remaining_ms().unwrap();
        assert!(
            restored > 5.0 && restored <= outer_left,
            "outer budget restored, got {restored}"
        );
    }

    /// An inner `arm(None)` must leave the outer budget in force rather than
    /// clearing it — otherwise a handler could escape its limit by dispatching
    /// an untimed sub-command.
    #[test]
    fn an_unarmed_inner_scope_does_not_clear_the_outer_budget() {
        let _outer = arm(Some(10_000));
        {
            let _inner = arm(None);
            assert!(
                remaining_ms().is_some(),
                "an untimed inner command must not escape the outer budget"
            );
        }
        assert!(remaining_ms().is_some());
    }

    /// The thread-local is what makes this exact; one thread's budget must be
    /// invisible to another.
    #[test]
    fn the_budget_is_per_thread() {
        let _g = arm(Some(1));
        std::thread::sleep(Duration::from_millis(5));
        assert!(expired());
        let other = std::thread::spawn(expired).join().unwrap();
        assert!(!other, "another thread must not see this thread's deadline");
    }

    fn killed() -> (
        InterruptGuard,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        (watch_interrupt(flag.clone()), flag)
    }

    /// A kill is read by an expression's poll within one poll interval,
    /// and not at all under `opaque` -- a collection validator's evaluation.
    #[test]
    fn an_expression_reads_the_kill_unless_opaque() {
        let (_g, flag) = killed();
        flag.store(true, std::sync::atomic::Ordering::Release);
        {
            let _o = opaque();
            for done in 1..POLL_EVERY * 2 {
                assert_eq!(
                    check_expression(done as usize),
                    Ok(()),
                    "a validator is not interrupted"
                );
            }
        }
        let failed = (1..=10).any(|done| check_expression(done).is_err());
        assert!(failed, "the kill is read by the tenth element");
    }

    /// A failed poll is remembered for the command, even when its caller
    /// carried on, and a nested command's failure is the outer one's.
    #[test]
    fn a_failed_poll_trips_the_command() {
        let outer = trip_scope();
        assert!(!tripped());
        {
            let _inner = trip_scope();
            let (_g, flag) = killed();
            flag.store(true, std::sync::atomic::Ordering::Release);
            assert_eq!(check_now(), Err(MaxTimeMsExpired));
            assert!(tripped());
        }
        assert!(tripped(), "the inner command's interrupt reaches the outer");
        drop(outer);
        let fresh = trip_scope();
        assert!(!tripped(), "a new command starts untripped");
        drop(fresh);
    }

    /// The kill flag alone, with no budget armed, fails `check_now`.
    #[test]
    fn a_kill_fails_check_now_without_a_budget() {
        let _scope = trip_scope();
        let (_g, flag) = killed();
        assert_eq!(check_now(), Ok(()));
        flag.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(check_now(), Err(MaxTimeMsExpired));
    }

    /// A pipeline's stage calls check the operation every 128th call, on
    /// the checker an expression ticks too, and a cursor takes the
    /// checker's place with it from batch to batch (RM-360).
    #[test]
    fn stage_calls_check_every_128th_and_carry_over() {
        begin_operation();
        tick_stages(127).unwrap();
        assert_eq!(interrupt_checks(), 0);
        tick_stages(1).unwrap();
        assert_eq!(interrupt_checks(), 1);
        tick_stages(2 * 128 + 5).unwrap();
        assert_eq!(interrupt_checks(), 3);
        let kept = ticks_to_check();
        assert_eq!(kept, 128 - 5);
        // The next batch is another operation: its checker resumes.
        begin_operation();
        assert_eq!(ticks_to_check(), FRESH_TICKS);
        resume_ticks(kept);
        tick_stages(u64::from(kept) - 1).unwrap();
        assert_eq!(interrupt_checks(), 0);
        tick_stages(1).unwrap();
        assert_eq!(interrupt_checks(), 1);
    }

    /// An expression checks after every tenth element of its evaluation,
    /// counted, and leaves the pipeline's checker alone (RM-360).
    #[test]
    fn an_expression_checks_every_tenth_element() {
        begin_operation();
        let ticks = ticks_to_check();
        for done in 1..=9 {
            check_expression(done).unwrap();
        }
        assert_eq!(interrupt_checks(), 0);
        check_expression(10).unwrap();
        assert_eq!(interrupt_checks(), 1);
        for done in 11..=50 {
            check_expression(done).unwrap();
        }
        assert_eq!(interrupt_checks(), 5);
        assert_eq!(ticks_to_check(), ticks, "the stages' checker is not ticked");
    }

    /// The flag a counted pipeline sets lasts for its operation only.
    #[test]
    fn a_counted_pipeline_is_the_operations_alone() {
        begin_operation();
        assert!(!is_pipeline_counted());
        pipeline_counted();
        assert!(is_pipeline_counted());
        begin_operation();
        assert!(!is_pipeline_counted());
    }
}
