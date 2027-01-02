//! The cursor registry (R3) and its driving commands `getMore` / `killCursors`.
//!
//! A port of `src/secantus/cursors.py`'s `CursorRegistry`, byte-seam native:
//! a cursor's pending documents are encoded BSON (`Vec<Vec<u8>>`), as they come
//! off the storage cursor, not decoded dicts. Thread-safe behind one `Mutex`,
//! with opportunistic idle-TTL pruning on every operation and an **injectable
//! clock** so tests drive expiry deterministically. Cursor ids are 63-bit
//! random (non-tailable odd; tailable `> 2**32`) — unpredictable so a peer can't
//! enumerate or hijack cursors.
//!
//! **This slice — R3 — covers the registry plus the non-tailable getMore and
//! killCursors handlers.** The tailable (change-stream) getMore path — drain
//! buffered events, call the `producer`, block on the storage oplog condvar for
//! `awaitData`, emit `postBatchResumeToken` — is deferred to the change-stream
//! slice (it needs the oplog tail + `notify_oplog_waiters`, not in the command
//! `Storage` trait yet). Cursor *creation* (`find` / `aggregate` / `watch`) also
//! lands later; until then cursors are registered programmatically.

use crate::util::ReplyOk;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bson::{doc, Bson, Document};

use crate::argtypes;
use crate::snapshot::ReadPoint;
use crate::util::as_i64;
use crate::{CommandContext, CommandError, HandlerResult, MAX_GETMORE_BATCH_BYTES};

/// Idle TTL for ordinary cursors — MongoDB's 10-minute default.
pub const DEFAULT_IDLE_TTL_SECONDS: f64 = 600.0;

/// A cursor-registry failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorError {
    /// No live cursor with this id (expired, killed, or never existed).
    NotFound(i64),
    /// Could not mint a unique id within the attempt budget (astronomically
    /// unlikely; surfaced rather than panicked).
    MintFailed,
    /// Another `getMore` is reading this cursor right now.
    InUse(i64),
}

/// A cursor that reads on as `getMore` asks (`explain::stream`): each batch
/// is read in the call that asks for it, from where the last one stopped.
pub trait StreamCursor: Send {
    /// Up to `want` documents (0: as many as fit) within `max_bytes`.
    fn next_batch(
        &mut self,
        storage: &dyn crate::storage::Storage,
        want: usize,
        max_bytes: usize,
    ) -> Result<StreamedBatch, crate::CommandError>;
    /// The plan's summary, which mongod repeats on every batch's line.
    fn plan_summary(&self) -> Option<String>;
    /// The command that opened the cursor (a `getMore` line's
    /// `originatingCommand`).
    fn originating_command(&self) -> Document;
    /// The plan sorts in memory: mongod's `hasSortStage`, on every batch.
    fn has_sort_stage(&self) -> bool {
        false
    }
    /// What each stage of the cursor's plan has done, as the last batch's
    /// profile entry gives it (`execStats`); `None` where mongod gives none
    /// (an aggregation's).
    fn exec_stages(&self) -> Option<Document> {
        None
    }
    /// The command a cursor opened with a first batch of none runs at its
    /// first `getMore`, when it has run nothing yet.
    fn deferred(&self) -> Option<Document> {
        None
    }
    /// The collection the cursor reads was dropped, or an index its plan
    /// reads (`reason`, mongod's 175 message). True: the cursor still
    /// returns what it has read, and fails when it next needs to read
    /// more; false: it ends now.
    fn source_gone(&mut self, _reason: &str) -> bool {
        false
    }
    /// The cursor takes its locks as it reads, not for each `getMore`:
    /// mongod's pipeline cursor (`PlanExecutor::LockPolicy::kLocksInternally`),
    /// whose cursor stage takes the global lock for each buffer it fills,
    /// so a `getMore` that reads from its buffer takes none (RM-360).
    fn locks_internally(&self) -> bool {
        false
    }
}

/// One streamed batch, and what reading it examined.
pub struct StreamedBatch {
    pub docs: Vec<Vec<u8>>,
    pub exhausted: bool,
    pub keys_examined: i64,
    pub docs_examined: i64,
}

/// Produces newly-available encoded event documents for a tailable cursor.
/// Invoked by the change-stream getMore handler; the registry stores it and
/// calls `produce` when the buffered events run out.
pub trait CursorProducer: Send {
    /// Read new events, advancing the producer's internal oplog position, until
    /// there are `want` of them, a batch of them by size, or no more to read.
    /// Returns the projected event documents (`bson::encode` bytes).
    fn produce(&mut self, want: usize) -> Vec<Vec<u8>>;
    /// The producer's current oplog position (seq of the last entry consumed) —
    /// for the `postBatchResumeToken` and the next `awaitData` wait.
    fn position(&self) -> i64;
    /// Whether the producer has seen an invalidating event (drop / rename /
    /// dropDatabase on the watched scope). Once true, the cursor emits its
    /// buffered events then closes.
    fn invalidated(&self) -> bool;
    /// A fatal error the producer hit while projecting an event (e.g. a user
    /// `$project`/`$unset` stripped the `_id`/resume token — mongod code 280,
    /// `ChangeStreamFatalError`). Surfaced by the getMore handler as an `ok: 0`
    /// reply that ends the stream. `None` for the common case.
    fn fatal_error(&self) -> Option<CommandError> {
        None
    }
}

/// The result of draining a tailable change-stream batch:
/// `(batch, position, closed, fatal_error)`. `position` is the producer's oplog
/// seq (for the resume token); `closed` is set once the cursor is exhausted /
/// invalidated; `fatal_error` carries a getMore-time projection error (code 280).
type TailableBatch = (Vec<Vec<u8>>, i64, bool, Option<CommandError>);

/// How many of `events` one batch holds: it stops before it passes 16 MB, and
/// always takes one.
pub(crate) fn fitting<'a>(events: impl Iterator<Item = &'a Vec<u8>>) -> usize {
    let mut bytes = 0usize;
    events
        .enumerate()
        .take_while(|(at, event)| {
            bytes += event.len();
            *at == 0 || bytes <= crate::MAX_GETMORE_BATCH_BYTES
        })
        .count()
}

/// Options for a tailable (change-stream) cursor registration.
#[derive(Default)]
pub struct TailableOptions {
    pub await_data: bool,
    pub no_cursor_timeout: bool,
    pub position_seq: i64,
    pub collection_uuid: Option<[u8; 16]>,
    /// Docs matched at creation time that didn't fit the first batch; drained
    /// before the producer is consulted.
    pub initial_remaining: Vec<Vec<u8>>,
    /// Whether this is a change stream rather than a plain capped-collection
    /// tail. A dropped collection is signalled differently for the two: a
    /// change stream drives its own invalidation through the producer's final
    /// `invalidate` event, while a plain tail gets a `QueryPlanKilled`
    /// "collection dropped" error. Mirrors `cursors._Entry.change_stream`.
    pub change_stream: bool,
    /// The stream ended in an event of `initial_remaining`.
    pub invalidated: bool,
}

struct Entry {
    namespace: String,
    remaining: VecDeque<Vec<u8>>,
    last_access: f64,
    tailable: bool,
    await_data: bool,
    no_cursor_timeout: bool,
    change_stream: bool,
    /// True when the result's size is KNOWN up front -- an explicit `limit` /
    /// `singleBatch`, or a catalog enumeration like `listIndexes`. mongod closes
    /// such a cursor the moment the bound is reached; without one it cannot know
    /// and keeps the cursor open past an exact-fill batch.
    bounded: bool,
    /// Tombstoned by `kill_namespace`: the collection was dropped out from
    /// under a plain tailable cursor, and the next getMore must say so.
    dropped: Option<String>,
    /// The indexes the plan behind this cursor reads (`set_plan_indexes`).
    /// Dropping one kills the cursor, as it kills mongod's plan.
    plan_indexes: Vec<String>,
    /// The collection the cursor reads, when it is not the one it names (a
    /// view's): its drops, and its indexes', are the ones that kill it.
    reads: Option<String>,
    /// The time-series collection the command that opened the cursor named,
    /// when it read its buckets (`rawData`).
    raw: Option<String>,
    /// Where the read that opened the cursor read, when not simply the latest
    /// data; its getMores read there too (RM-210).
    read_at: Option<ReadPoint>,
    // The tailable fields below are written by `register_tailable` but only read
    // by the change-stream getMore slice (deferred), so they're allow(dead_code)
    // until that lands.
    #[allow(dead_code)]
    producer: Option<Box<dyn CursorProducer>>,
    #[allow(dead_code)]
    position_seq: i64,
    #[allow(dead_code)]
    collection_uuid: Option<[u8; 16]>,
    invalidated: bool,
    #[allow(dead_code)]
    final_event_pending: bool,
    last_token: Option<Document>,
    /// A fatal projection error (code 280) the producer hit; once set, the next
    /// getMore returns it as an `ok: 0` reply and the cursor is dropped.
    fatal_error: Option<CommandError>,
    /// The originating `find` / `aggregate` carried a `maxTimeMS`. mongod bounds
    /// a non-tailable cursor's getMores by it; here it only decides whether the
    /// `maxTimeAlwaysTimeOut` failpoint applies to a getMore.
    time_limited: bool,
    /// The session, and the transaction of it, that opened the cursor.
    owner: Option<CursorOwner>,
    /// The command that opened the cursor ran under a write concern, which
    /// its `getMore`s run under too: mongod's `ClientCursor` keeps its
    /// opener's, and a `find`'s is none, even where the find runs as an
    /// `aggregate` (a view's, a time-series collection's; RM-489).
    write_concern: bool,
    /// The `(db, user)` principals authenticated when the cursor was
    /// opened: only a session of the same users may read or kill it.
    users: Vec<(String, String)>,
    /// A streaming cursor's read: taken out while a `getMore` reads it
    /// (`busy`), put back after.
    stream: Option<Box<dyn StreamCursor>>,
    streaming: bool,
    /// The stream's [`StreamCursor::locks_internally`], fixed when it was
    /// registered.
    locks_internally: bool,
    busy: bool,
    /// What the cursor's operations have reported of its plan (RM-400).
    counts: CursorCounts,
    /// Run when the cursor leaves the registry, however it leaves: its
    /// query's stats are recorded then (RM-215).
    on_close: Option<OnClose>,
    /// What `$currentOp` lists of it (RM-216).
    listing: CursorListing,
    /// Its part in `metrics.cursor`, from when a reply first named it: a
    /// cursor no client was given is not one of those counted.
    opened: Option<Opened>,
}

/// `serverStatus`'s `metrics.cursor`, the counts that only grow (measured
/// mongod 8.2.11, 2026-12-31).
#[derive(Default)]
struct CursorMetrics {
    opened: AtomicI64,
    timed_out: AtomicI64,
    more_than_one_batch: AtomicI64,
    /// How long the closed cursors were open, by [`LIFESPANS`].
    lifespan: [AtomicI64; 7],
}

/// The bounds of `metrics.cursor.lifespan`, in seconds.
const LIFESPANS: [(f64, &str); 7] = [
    (1.0, "lessThan1Second"),
    (5.0, "lessThan5Seconds"),
    (15.0, "lessThan15Seconds"),
    (30.0, "lessThan30Seconds"),
    (60.0, "lessThan1Minute"),
    (600.0, "lessThan10Minutes"),
    (f64::INFINITY, "greaterThanOrEqual10Minutes"),
];

/// One `getMore`'s claim on a tailable cursor ([`CursorRegistry::claim`]).
pub struct Claim {
    registry: Arc<CursorRegistry>,
    cursor_id: i64,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut inner = self
            .registry
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(e) = inner.cursors.get_mut(&self.cursor_id) {
            e.busy = false;
            e.last_access = (self.registry.clock)();
        }
    }
}

/// An open cursor's count, made when it closes, however it closes. One that
/// timed out is counted as that and has no lifespan.
struct Opened {
    metrics: Arc<CursorMetrics>,
    at: Instant,
    read_on: bool,
    timed_out: bool,
}

impl Drop for Opened {
    fn drop(&mut self) {
        if self.read_on {
            self.metrics.more_than_one_batch.fetch_add(1, Relaxed);
        }
        if self.timed_out {
            self.metrics.timed_out.fetch_add(1, Relaxed);
            return;
        }
        let open = self.at.elapsed().as_secs_f64();
        let slot = LIFESPANS.iter().position(|(bound, _)| open < *bound);
        self.metrics.lifespan[slot.unwrap_or(LIFESPANS.len() - 1)].fetch_add(1, Relaxed);
    }
}

impl Entry {
    /// A `getMore` read the cursor.
    fn read_on(&mut self) {
        if let Some(opened) = &mut self.opened {
            opened.read_on = true;
        }
    }
}

/// What an idle cursor's `$currentOp` row reports (RM-216): mongod's
/// `ClientCursor` keeps the wall-clock times it was opened and last read,
/// what it has returned, and the command that opened it, with its session.
#[derive(Clone, Debug, PartialEq)]
pub struct CursorListing {
    pub created: bson::DateTime,
    pub last_access: bson::DateTime,
    pub docs_returned: i64,
    pub batches_returned: i64,
    /// The command that opened the cursor, as it was sent.
    pub origin: Option<Document>,
    /// Its session, as a `currentOp` row has it.
    pub lsid: Option<Document>,
}

impl CursorListing {
    fn new() -> Self {
        let now = bson::DateTime::now();
        CursorListing {
            created: now,
            last_access: now,
            docs_returned: 0,
            batches_returned: 0,
            origin: None,
            lsid: None,
        }
    }
}

/// A closure run once, when the cursor holding it is closed -- exhausted,
/// killed, timed out, or dropped with its collection.
pub struct OnClose(Option<Box<dyn FnOnce() + Send>>);

impl OnClose {
    pub fn new(f: impl FnOnce() + Send + 'static) -> Self {
        OnClose(Some(Box::new(f)))
    }

    /// Drop it without running it.
    pub fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for OnClose {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// What a cursor's plan has done, which mongod 8.2.11 reports on every
/// operation that reads the cursor (RM-400): each `getMore` is profiled with
/// its plan's sort and group counts so far, and adds its sorts' keys and
/// bytes to `metrics.query.sort` again.
#[derive(Debug, Clone, Default)]
pub struct CursorCounts {
    /// A pipeline mongod's slot-based engine runs, whose first batch took
    /// less than the whole result: the pings that make `numYields` fall in
    /// its `getMore`s as the stages are pulled, which are not modelled
    /// (RM-355), so every command on it reports none.
    pub yields_unmodelled: bool,
    /// A pipeline mongod's slot-based engine runs whose pings this server
    /// models for a cursor left open: the pings its yield tracker had
    /// counted when the last operation ended, which the next `getMore`
    /// counts on from (`ElapsedTracker::_pings`, RM-355).
    pub sbe_pings: Option<i32>,
    /// The command that opened that cursor counted its interrupt checks as
    /// mongod does, so its `getMore`s print theirs.
    pub sbe_counted: bool,
    /// That cursor's last stage is a blocking one (`$sortByCount`,
    /// `$bucket`: a group and the sort behind it) which pulled every group
    /// for the first batch, so its `getMore`s ping nothing.
    pub sbe_quiet: bool,
    /// The command that opened a cursor whose documents were all read for
    /// its first batch (a pipeline that blocks): its `getMore`s name it as
    /// a streaming cursor's do.
    pub origin: Option<Document>,
    /// The plan's summary, which every `getMore` repeats.
    pub plan_summary: Option<String>,
    /// The plan sorts in memory (`hasSortStage`).
    pub has_sort_stage: bool,
    /// What the cursor's last operation reported.
    pub reported: secantus_core::memlimit::SpillReport,
    /// A query-layer sort read through the cursor stage, which counts it
    /// again at each buffer it loads (RM-326).
    pub loads: Option<CursorLoads>,
    /// What the results still to be returned take of the collections the
    /// pipeline joined.
    pub foreign: Option<crate::stage_locks::Each>,
    /// A read run whole whose plan's examining each batch reports as far
    /// as that batch went (RM-708).
    pub examined: Option<BatchExamined>,
    /// What its `$unionWith`s examined, counted as the cursor comes to the
    /// end of each, and how many documents it has returned.
    pub unions: Vec<crate::union_reads::Later>,
    pub returned: usize,
    /// A `$sort` read through mongod's cursor stage after the stages its
    /// slot-based engine took (RM-360): the pipeline interrupt checker's
    /// ticks to its next check, which each `getMore` goes on counting.
    pub ticks: Option<u32>,
    /// The stages that tick once for each document a `getMore` returns,
    /// and once more for the end: the blocking stage and those after it
    /// that pass one document on for each (0 is read as 1).
    pub tick_streams: usize,
    /// The stages after a `$group` that drop or stop (`$skip`, `$limit`),
    /// which tick as they pull, in place of `tick_streams` (RM-360).
    pub tail: Option<TickTail>,
    /// A `$group` and its `$project` read through mongod's cursor stage
    /// outside a transaction: the buffers it has loaded, which each
    /// `getMore` goes on filling as the stages pull (RM-1101).
    pub group_loads: Option<GroupLoads>,
}

/// The buffers of mongod's cursor stage (`DocumentSourceCursor::loadBatch`)
/// as a pipeline pulls through them over several operations. Each load takes
/// the global lock again, a grant and so an interrupt check, and loads 32
/// documents, then twice as many each time
/// (`DocumentSourceCursor::pullDataFromExecutor` doubles `_batchSizeCount`
/// when a buffer fills). A load that does not fill its buffer met the end of
/// the executor, which then has nothing more to load; one that fills it
/// exactly does not, and the pull that finds the end loads once more.
/// A `getMore` that loads at all restores the executor it had saved (its
/// catalog resources and storage position) once more than the grants, one
/// more check (measured 8.2.11, 2026-12-14: 2, 3, 4, 6 and 7 for 101, 130,
/// 223, 224 and 300 groups, the loads of a batch of 10 and of 50 groups).
#[derive(Debug, Clone)]
pub struct GroupLoads {
    /// The documents the executor holds in all.
    pub total: usize,
    /// The documents the buffers have taken so far.
    pub loaded: usize,
    /// The documents the next buffer takes.
    pub asked: usize,
    /// The documents the stages have pulled so far, the end's pull
    /// counted.
    pub pulled: usize,
    /// The executor met its end.
    pub ended: bool,
    /// Each load takes the global lock again (not so in a transaction).
    pub grants: bool,
    /// Each load pings the yield policy once for each document it takes
    /// from the slot-based engine's last stage and once for the end it finds
    /// when its buffer is not filled, over the cursor's tracker, which goes
    /// on between loads and operations (measured 8.2.11, 2026-12-16: ten
    /// groups of ten documents, then 133, 0, 0, 64, 0, 0, 0, 0, 0, 5 yields
    /// at one iteration over 100 groups in batches of ten).
    pub pings: bool,
}

impl GroupLoads {
    pub fn new(total: usize, first_buffer: usize) -> Self {
        GroupLoads {
            total,
            loaded: 0,
            asked: first_buffer,
            pulled: 0,
            ended: false,
            grants: true,
            pings: false,
        }
    }

    /// `pulls` more pulls of the stage under the buffers: the buffers they
    /// need are loaded, each a global lock. Returns how many were.
    pub fn pull(&mut self, pulls: usize) -> Result<usize, CommandError> {
        self.pulled += pulls;
        let mut loads = 0;
        while self.loaded < self.pulled && !self.ended {
            if self.grants {
                crate::lock_manager::let_statement_ticket_go();
                crate::lock_manager::global_read()?;
            }
            let taken = self.total.saturating_sub(self.loaded).min(self.asked);
            let found_end = taken < self.asked;
            self.loaded = self.loaded.saturating_add(self.asked);
            self.asked = self.asked.saturating_mul(2);
            self.ended = self.loaded > self.total;
            loads += 1;
            if self.pings {
                secantus_core::deadline::work_units((taken + usize::from(found_end)) as i64)
                    .map_err(|_| CommandError::max_time_expired())?;
            }
        }
        Ok(loads)
    }
}

/// A stage after the blocking stage a pipeline read through mongod's
/// cursor stage ends in (RM-360).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailStage {
    /// Passes on one document for each it takes.
    One,
    /// Drops this many more before it passes any on.
    Skip(usize),
    /// Passes on this many more, then answers the end without asking.
    Limit(usize),
    /// A `$match`, `$redact` or `$unwind`: passes on as many documents for
    /// each it takes as `each` (a place in [`TickTail::each`]) says, pulling
    /// again when it has none `pending`. `keeps`: at least one for each, as
    /// a `$unwind` with `preserveNullAndEmptyArrays` does.
    Many {
        each: usize,
        pending: usize,
        keeps: bool,
    },
}

/// The stages after the blocking stage, and the documents it has still to
/// pass on to them: each `getNext` of a stage is a tick of the pipeline's
/// interrupt checker (RM-360).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickTail {
    pub stages: Vec<TailStage>,
    pub left: usize,
    /// For each [`TailStage::Many`], how many documents it passes on for
    /// each it takes, in order, and how many it has taken.
    pub each: Vec<(std::sync::Arc<[usize]>, usize)>,
    /// How many times the source under the stages has been asked, the
    /// end's ask included.
    pub pulled: usize,
}

impl TickTail {
    /// Pull one document from stage `i` (the blocking stage below index
    /// 0), counting each `getNext`; `false` is the end.
    fn pull(&mut self, i: usize, ticks: &mut u64) -> bool {
        *ticks += 1;
        if i == 0 {
            self.pulled += 1;
            if self.left == 0 {
                return false;
            }
            self.left -= 1;
            return true;
        }
        match self.stages[i - 1] {
            TailStage::One => self.pull(i - 1, ticks),
            TailStage::Skip(_) => loop {
                if !self.pull(i - 1, ticks) {
                    return false;
                }
                match &mut self.stages[i - 1] {
                    TailStage::Skip(n) if *n > 0 => *n -= 1,
                    _ => return true,
                }
            },
            TailStage::Many {
                each,
                mut pending,
                keeps,
            } => {
                while pending == 0 {
                    if !self.pull(i - 1, ticks) {
                        return false;
                    }
                    let (counts, taken) = &mut self.each[each];
                    pending = counts.get(*taken).copied().unwrap_or(0);
                    *taken += 1;
                }
                self.stages[i - 1] = TailStage::Many {
                    each,
                    pending: pending - 1,
                    keeps,
                };
                true
            }
            TailStage::Limit(0) => false,
            TailStage::Limit(n) => {
                let got = self.pull(i - 1, ticks);
                if got {
                    self.stages[i - 1] = TailStage::Limit(n - 1);
                }
                got
            }
        }
    }

    /// A batch of up to `wanted` documents (`None`: as many as there are):
    /// the ticks it took, and the documents it returned.
    pub fn batch(&mut self, wanted: Option<usize>) -> (u64, usize) {
        let (mut ticks, mut returned) = (0u64, 0usize);
        let top = self.stages.len();
        while wanted.is_none_or(|w| returned < w) {
            if !self.pull(top, &mut ticks) {
                break;
            }
            returned += 1;
        }
        (ticks, returned)
    }
}

/// What a plan read whole examined as it returned each document, `(keys,
/// docs)`, and in all; and how many documents the cursor has returned.
#[derive(Debug, Clone)]
pub struct BatchExamined {
    pub marks: Vec<(i64, i64)>,
    pub all: (i64, i64),
    pub returned: usize,
    pub plan_summary: Option<String>,
    pub command: Document,
}

impl BatchExamined {
    /// What a batch of `n` more documents examined: up to its last
    /// document, and to the end of the read when it ends the cursor.
    fn batch(&self, n: usize, exhausted: bool) -> (i64, i64) {
        let at = |i: usize| i.checked_sub(1).and_then(|i| self.marks.get(i).copied());
        let before = at(self.returned).unwrap_or((0, 0));
        let after = if exhausted {
            self.all
        } else {
            at(self.returned + n).unwrap_or(self.all)
        };
        (after.0 - before.0, after.1 - before.1)
    }
}

/// A query-layer sort read through mongod's cursor stage, and how far the
/// stage has read it (`agg_executor::cursor_loads`).
#[derive(Debug, Clone)]
pub struct CursorLoads {
    /// What the sort counted, once.
    pub sort: secantus_core::memlimit::SpillReport,
    /// The stages the cursor stage feeds.
    pub downstream: Vec<Bson>,
    pub sizes: Vec<usize>,
    pub limited: bool,
    pub reads: std::collections::BTreeMap<usize, Vec<usize>>,
    /// The documents the cursor's operations have asked the stages for.
    pub pulled: usize,
    /// The buffers loaded for them.
    pub loaded: usize,
    /// Each buffer takes the global lock, and nothing else counts it.
    pub locks: bool,
}

/// Take the global lock for each of `n` buffers mongod's cursor stage loads,
/// under an execution ticket of its own.
pub(crate) fn take_loads(n: usize) -> Result<(), CommandError> {
    for _ in 0..crate::stage_locks::to_take(n) {
        crate::lock_manager::let_statement_ticket_go();
        crate::lock_manager::global_read()?;
    }
    Ok(())
}

impl CursorLoads {
    /// Ask for `more` documents (one more when the read found its end):
    /// what the sort is counted beyond what was already reported.
    pub fn pull(&mut self, more: usize) -> Option<i64> {
        self.pulled += more;
        let loads = crate::agg_executor::cursor_loads(
            &self.downstream,
            &self.sizes,
            self.limited,
            &self.reads,
            self.pulled,
        )?;
        let extra = loads.saturating_sub(self.loaded);
        self.loaded = self.loaded.max(loads);
        Some(extra as i64)
    }
}

/// Count the batch `reply` returns of the cursor it names, for
/// `$currentOp` (RM-216): mongod counts each batch of a cursor's, its first
/// included, and lists the command that opened it.
pub(crate) fn note_reply(request: &Document, reply: &Document, ctx: &crate::CommandContext) {
    let Some(cursors) = &ctx.cursors else {
        return;
    };
    let Ok(cursor) = reply.get_document("cursor") else {
        return;
    };
    let Some(id) = cursor
        .get("id")
        .and_then(crate::util::as_i64)
        .filter(|id| *id != 0)
    else {
        return;
    };
    let docs = match &ctx.pending_batch {
        Some(pending) => pending.batch.len(),
        None => cursor
            .get_array("firstBatch")
            .or_else(|_| cursor.get_array("nextBatch"))
            .map_or(0, Vec::len),
    };
    let name = request.keys().next().map(String::as_str).unwrap_or("");
    let opened =
        (name != "getMore").then(|| (request.clone(), crate::ops::request_lsid(request, ctx)));
    cursors.note_returned(id, docs as i64, opened);
}

/// The session a cursor was opened in, and the transaction number when it was
/// opened by a statement of a transaction. mongod lets only that session, and
/// only that transaction, read the cursor on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorOwner {
    /// The session's key (`session::session_key`).
    pub lsid: Vec<u8>,
    pub txn_number: Option<i64>,
}

/// The session and the authenticated users of a running command.
#[derive(Default)]
struct Opener {
    owner: Option<CursorOwner>,
    users: Vec<(String, String)>,
    /// The command runs under a write concern (`opdebug::has_write_concern`).
    write_concern: bool,
}

thread_local! {
    /// The opener of the command running on this thread; a cursor it
    /// registers is stamped with it.
    static OWNER: std::cell::RefCell<Opener> = const {
        std::cell::RefCell::new(Opener {
            owner: None,
            users: Vec::new(),
            write_concern: false,
        })
    };
}

/// Run `f` as the command of `owner`'s session.
pub fn with_owner<R>(owner: Option<CursorOwner>, f: impl FnOnce() -> R) -> R {
    with_opener(owner, Vec::new(), false, f)
}

/// Run `f` as the command of `owner`'s session, authenticated as `users`,
/// under a write concern when `write_concern`.
pub fn with_opener<R>(
    owner: Option<CursorOwner>,
    users: Vec<(String, String)>,
    write_concern: bool,
    f: impl FnOnce() -> R,
) -> R {
    let outer = OWNER.with(|o| {
        o.replace(Opener {
            owner,
            users,
            write_concern,
        })
    });
    let result = f();
    OWNER.with(|o| o.replace(outer));
    result
}

fn current_owner() -> Option<CursorOwner> {
    OWNER.with(|o| o.borrow().owner.clone())
}

fn current_users() -> Vec<(String, String)> {
    OWNER.with(|o| o.borrow().users.clone())
}

fn current_write_concern() -> bool {
    OWNER.with(|o| o.borrow().write_concern)
}

/// Why the calling connection may not read cursor `id`: it was opened by
/// another user (mongod: 13, before any check of the session). `None` when
/// access control is off, the cursor is unknown, or it is the user's own.
pub(crate) fn user_problem(id: i64, ctx: &crate::CommandContext) -> Option<CommandError> {
    if !ctx.require_auth {
        return None;
    }
    let opened_by = ctx.cursors.as_ref()?.users_of(id)?;
    let now = ctx
        .conn_auth
        .as_ref()
        .map(|a| {
            a.lock()
                .unwrap_or_else(|e| e.into_inner())
                .authenticated
                .clone()
        })
        .unwrap_or_default();
    if crate::rbac::coauthorized(&opened_by, &now) {
        return None;
    }
    Some(CommandError::new(
        13,
        "Unauthorized",
        format!("cursor id {id} was not created by the authenticated user"),
    ))
}

/// A read-only snapshot of a cursor's routing state, so the getMore handler can
/// branch (namespace check, tailable vs not) without holding the lock. Reading
/// it bumps the cursor's `last_access`, mirroring `cursors.py::get`.
#[derive(Debug, Clone)]
pub struct CursorInfo {
    pub namespace: String,
    pub tailable: bool,
    pub await_data: bool,
    pub invalidated: bool,
    pub has_remaining: bool,
    pub change_stream: bool,
    /// A streaming cursor (`register_stream`).
    pub streaming: bool,
    /// Its opener ran under a write concern, which its `getMore`s name.
    pub write_concern: bool,
}

/// A `currentOp`-style description of a live cursor (no mutable state leaked).
#[derive(Debug, Clone, PartialEq)]
pub struct CursorSnapshot {
    pub cursor_id: i64,
    pub namespace: String,
    pub remaining: usize,
    pub last_access: f64,
    pub tailable: bool,
    pub await_data: bool,
    pub no_cursor_timeout: bool,
    pub listing: CursorListing,
    /// The users that opened it, as `(db, user)`.
    pub users: Vec<(String, String)>,
}

struct Inner {
    cursors: HashMap<i64, Entry>,
    last_prune: f64,
}

/// Per-server thread-safe map of cursor id → pending documents.
pub struct CursorRegistry {
    inner: Mutex<Inner>,
    /// The idle timeout, as `f64` bits: `cursorTimeoutMillis` changes it
    /// while the server runs.
    idle_ttl_seconds: std::sync::atomic::AtomicU64,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
    metrics: Arc<CursorMetrics>,
}

impl Default for CursorRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorRegistry {
    /// A registry with MongoDB-default TTLs and a monotonic clock.
    pub fn new() -> Self {
        let base = Instant::now();
        Self::with_clock(
            Box::new(move || base.elapsed().as_secs_f64()),
            DEFAULT_IDLE_TTL_SECONDS,
        )
    }

    /// A registry with an injected clock (for deterministic TTL tests).
    pub fn with_clock(clock: Box<dyn Fn() -> f64 + Send + Sync>, idle_ttl_seconds: f64) -> Self {
        CursorRegistry {
            inner: Mutex::new(Inner {
                cursors: HashMap::new(),
                last_prune: f64::NEG_INFINITY,
            }),
            idle_ttl_seconds: std::sync::atomic::AtomicU64::new(idle_ttl_seconds.to_bits()),
            clock,
            metrics: Arc::default(),
        }
    }

    /// Register an ordinary cursor over already-fetched documents; returns its
    /// id. The remaining docs drain via `getMore`.
    pub fn register(&self, namespace: &str, remaining: Vec<Vec<u8>>) -> Result<i64, CursorError> {
        self.register_bounded(namespace, remaining, false)
    }

    /// `register` with an explicit `bounded` flag (see [`Entry::bounded`]).
    pub fn register_bounded(
        &self,
        namespace: &str,
        remaining: Vec<Vec<u8>>,
        bounded: bool,
    ) -> Result<i64, CursorError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        let id = mint_id(&inner.cursors, false)?;
        let now = (self.clock)();
        inner.cursors.insert(
            id,
            Entry {
                namespace: namespace.to_string(),
                remaining: remaining.into_iter().collect(),
                last_access: now,
                tailable: false,
                bounded,
                change_stream: false,
                dropped: None,
                plan_indexes: Vec::new(),
                reads: None,
                raw: None,
                read_at: crate::snapshot::current(),
                await_data: false,
                no_cursor_timeout: false,
                producer: None,
                position_seq: 0,
                collection_uuid: None,
                invalidated: false,
                final_event_pending: false,
                last_token: None,
                fatal_error: None,
                time_limited: false,
                owner: current_owner(),
                users: current_users(),
                write_concern: current_write_concern(),
                stream: None,
                streaming: false,
                locks_internally: false,
                busy: false,
                counts: CursorCounts::default(),
                on_close: None,
                listing: CursorListing::new(),
                opened: None,
            },
        );
        Ok(id)
    }

    /// Register a tailable (change-stream) cursor backed by a producer closure.
    /// Ids are `> 2**32` to match what `mongod` issues for change streams.
    pub fn register_tailable(
        &self,
        namespace: &str,
        producer: Box<dyn CursorProducer>,
        opts: TailableOptions,
    ) -> Result<i64, CursorError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        let id = mint_id(&inner.cursors, true)?;
        let now = (self.clock)();
        inner.cursors.insert(
            id,
            Entry {
                namespace: namespace.to_string(),
                remaining: opts.initial_remaining.into_iter().collect(),
                last_access: now,
                tailable: true,
                bounded: false,
                change_stream: opts.change_stream,
                dropped: None,
                plan_indexes: Vec::new(),
                reads: None,
                raw: None,
                // A change stream delivers majority-committed events
                // whatever the read concern it was opened with.
                read_at: if opts.change_stream {
                    Some(ReadPoint::Majority)
                } else {
                    crate::snapshot::current()
                },
                await_data: opts.await_data,
                no_cursor_timeout: opts.no_cursor_timeout,
                producer: Some(producer),
                position_seq: opts.position_seq,
                collection_uuid: opts.collection_uuid,
                invalidated: opts.invalidated,
                final_event_pending: false,
                last_token: None,
                fatal_error: None,
                time_limited: false,
                owner: current_owner(),
                users: current_users(),
                write_concern: current_write_concern(),
                stream: None,
                streaming: false,
                locks_internally: false,
                busy: false,
                counts: CursorCounts::default(),
                on_close: None,
                listing: CursorListing::new(),
                opened: None,
            },
        );
        Ok(id)
    }

    /// Snapshot a cursor's routing state, bumping its `last_access`
    /// (`cursors.py::get`).
    pub fn info(&self, cursor_id: i64) -> Result<CursorInfo, CursorError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        let now = (self.clock)();
        let e = inner
            .cursors
            .get_mut(&cursor_id)
            .ok_or(CursorError::NotFound(cursor_id))?;
        e.last_access = now;
        Ok(CursorInfo {
            namespace: e.namespace.clone(),
            tailable: e.tailable,
            await_data: e.await_data,
            invalidated: e.invalidated,
            has_remaining: !e.remaining.is_empty(),
            change_stream: e.change_stream,
            streaming: e.streaming,
            write_concern: e.write_concern,
        })
    }

    /// Register a streaming cursor over `stream`'s read; returns its id.
    pub fn register_stream(
        &self,
        namespace: &str,
        stream: Box<dyn StreamCursor>,
    ) -> Result<i64, CursorError> {
        let id = self.register_bounded(namespace, Vec::new(), false)?;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = inner.cursors.get_mut(&id) {
            e.locks_internally = stream.locks_internally();
            e.stream = Some(stream);
            e.streaming = true;
        }
        Ok(id)
    }

    /// Mark `cursor_id`'s `getMore`s as taking no lock of their own: its
    /// read was all done by the command that opened it (RM-360).
    pub fn set_locks_internally(&self, cursor_id: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = inner.cursors.get_mut(&cursor_id) {
            e.locks_internally = true;
        }
    }

    /// Whether the yields of the commands on `cursor_id` are not modelled
    /// ([`CursorCounts::yields_unmodelled`]).
    pub fn yields_unmodelled(&self, cursor_id: i64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .cursors
            .get(&cursor_id)
            .is_some_and(|e| e.counts.yields_unmodelled)
    }

    /// Whether a `getMore` of `cursor_id` takes no lock of its own, its
    /// cursor taking them as it reads ([`StreamCursor::locks_internally`]).
    pub fn locks_internally(&self, cursor_id: i64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .cursors
            .get(&cursor_id)
            .is_some_and(|e| e.locks_internally)
    }

    /// Take a streaming cursor's read out for a `getMore` to run outside the
    /// registry's lock; `None` for a cursor that does not stream.
    pub fn take_stream(
        &self,
        cursor_id: i64,
    ) -> Result<Option<Box<dyn StreamCursor>>, CursorError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        let now = (self.clock)();
        let e = inner
            .cursors
            .get_mut(&cursor_id)
            .ok_or(CursorError::NotFound(cursor_id))?;
        if !e.streaming {
            return Ok(None);
        }
        if e.busy {
            return Err(CursorError::InUse(cursor_id));
        }
        e.last_access = now;
        e.busy = true;
        Ok(e.stream.take())
    }

    /// Put a streaming cursor's read back after a batch, or close the cursor
    /// when the read is exhausted. A cursor killed meanwhile stays gone.
    pub fn return_stream(&self, cursor_id: i64, stream: Box<dyn StreamCursor>, exhausted: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = (self.clock)();
        if exhausted {
            self.finish(&mut inner, cursor_id);
            return;
        }
        if let Some(e) = inner.cursors.get_mut(&cursor_id) {
            e.stream = Some(stream);
            e.busy = false;
            e.last_access = now;
        }
    }

    /// Claim a tailable cursor for one `getMore`, until the claim is dropped.
    pub fn claim(self: &Arc<Self>, cursor_id: i64) -> Result<Claim, CursorError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let e = inner
            .cursors
            .get_mut(&cursor_id)
            .ok_or(CursorError::NotFound(cursor_id))?;
        if std::mem::replace(&mut e.busy, true) {
            return Err(CursorError::InUse(cursor_id));
        }
        Ok(Claim {
            registry: self.clone(),
            cursor_id,
        })
    }

    /// Whether a `getMore` is reading cursor `cursor_id`.
    pub fn in_use(&self, cursor_id: i64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cursors.get(&cursor_id).is_some_and(|e| e.busy)
    }

    /// What cursor `cursor_id`'s operations have reported (RM-400).
    pub fn counts(&self, cursor_id: i64) -> Option<CursorCounts> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cursors.get(&cursor_id).map(|e| e.counts.clone())
    }

    /// What `$currentOp` lists of cursor `cursor_id`.
    pub fn listing(&self, cursor_id: i64) -> Option<CursorListing> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cursors.get(&cursor_id).map(|e| e.listing.clone())
    }

    /// Cursor `cursor_id` returned a batch of `docs` documents, to the
    /// command that opened it when `opened` names it and its session.
    pub fn note_returned(
        &self,
        cursor_id: i64,
        docs: i64,
        opened: Option<(Document, Option<Document>)>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = inner.cursors.get_mut(&cursor_id) {
            let listing = &mut e.listing;
            listing.last_access = bson::DateTime::now();
            listing.docs_returned += docs;
            listing.batches_returned += 1;
            if listing.batches_returned > 1 {
                e.read_on();
            }
            let listing = &mut e.listing;
            if let Some((origin, lsid)) = opened {
                if e.opened.is_none() {
                    self.metrics.opened.fetch_add(1, Relaxed);
                    e.opened = Some(Opened {
                        metrics: self.metrics.clone(),
                        at: Instant::now(),
                        read_on: false,
                        timed_out: false,
                    });
                    e.no_cursor_timeout |= origin
                        .get("noCursorTimeout")
                        .is_some_and(crate::util::true_value);
                }
                if listing.origin.is_none() {
                    listing.origin = Some(origin);
                    listing.lsid = lsid;
                }
            }
        }
    }

    /// Change what cursor `cursor_id` keeps of its operations' counts.
    pub fn update_counts(&self, cursor_id: i64, f: impl FnOnce(&mut CursorCounts)) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = inner.cursors.get_mut(&cursor_id) {
            f(&mut e.counts);
        }
    }

    /// Put cursor `from` under the id `into`, in place of what `into` held,
    /// keeping `into`'s owner: a deferred cursor's pipeline, run at its first
    /// `getMore`, reads on under the id the client holds. False (and `from`
    /// closed) when `into` was killed meanwhile.
    pub fn adopt(&self, from: i64, into: i64) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut e) = inner.cursors.remove(&from) else {
            return false;
        };
        let Some(old) = inner.cursors.remove(&into) else {
            return false;
        };
        let mut old = old;
        e.owner = old.owner.take();
        e.users = std::mem::take(&mut old.users);
        e.time_limited = old.time_limited;
        e.write_concern = old.write_concern;
        // The client's cursor, opened by its command, reads on.
        e.listing = old.listing.clone();
        e.opened = old.opened.take();
        e.no_cursor_timeout = old.no_cursor_timeout;
        // The client's cursor reads on: what closing it runs is not run yet.
        e.on_close = old.on_close.take().or(e.on_close.take());
        inner.cursors.insert(into, e);
        true
    }

    /// Run `f` when cursor `cursor_id` closes; `f` handed back when there
    /// is no such cursor.
    pub fn on_close(&self, cursor_id: i64, f: OnClose) -> Result<(), OnClose> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.cursors.get_mut(&cursor_id) {
            Some(e) => {
                e.on_close = Some(f);
                Ok(())
            }
            None => Err(f),
        }
    }

    /// Drain up to `batch_size` documents (`<= 0` ⇒ all remaining), never more
    /// than `max_bytes` of encoded BSON (but always at least one document, so a
    /// drain makes progress). Returns the batch and whether the cursor is now
    /// exhausted. An exhausted *non-tailable* cursor is removed; a tailable
    /// cursor persists across empty batches and always reports
    /// `exhausted == false` (`cursors.py::next_batch`).
    pub fn next_batch(
        &self,
        cursor_id: i64,
        batch_size: i64,
        max_bytes: usize,
    ) -> Result<(Vec<Vec<u8>>, bool), CursorError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        let now = (self.clock)();
        let (batch, exhausted, tailable) = {
            let e = inner
                .cursors
                .get_mut(&cursor_id)
                .ok_or(CursorError::NotFound(cursor_id))?;
            // A non-positive `batchSize` means "server default", i.e. the
            // client named no size. Probed on mongod 8.3.4: it then drains the
            // cursor AND closes it, because "the batch exactly filled the
            // request" is meaningless when nothing was requested.
            let explicit_request = batch_size > 0;
            let want = if batch_size <= 0 {
                e.remaining.len()
            } else {
                batch_size as usize
            };
            let mut take = 0usize;
            let mut bytes = 0usize;
            for blob in e.remaining.iter().take(want.min(e.remaining.len())) {
                if take > 0 && bytes + blob.len() > max_bytes {
                    break;
                }
                bytes += blob.len();
                take += 1;
            }
            let batch: Vec<Vec<u8>> = e.remaining.drain(..take).collect();
            // mongod closes a cursor only when it KNOWS the result is finished:
            // the batch came up short, a `limit`/`singleBatch` bounded it, or no
            // size was requested. A batch that exactly fills `want` proves
            // nothing, so the cursor stays open and costs one more empty
            // getMore. We buffer the whole result and could close early -- doing
            // so made our round-trip count differ from mongod's, which drivers
            // observe directly (mongo-go-driver asserts on exactly that).
            let exhausted = e.remaining.is_empty()
                && (e.bounded || !explicit_request || batch.is_empty() || batch.len() < want);
            if e.tailable || !exhausted {
                e.last_access = now;
            }
            (batch, exhausted, e.tailable)
        };
        if tailable {
            return Ok((batch, false));
        }
        if exhausted {
            self.finish(&mut inner, cursor_id);
        }
        Ok((batch, exhausted))
    }

    /// Drain the next batch for a TAILABLE (change-stream) cursor. R3b-a is
    /// non-blocking: a buffer short of a batch is topped up by the producer,
    /// then up to `batch_size` events are drained. Returns `(batch, position, closed)`
    /// — `position` is the producer's current oplog seq (for the resume token)
    /// and `closed` is true once an invalidating event (or a `killCursors` /
    /// drop-driven invalidation) has been delivered AND the buffer is empty, at
    /// which point the cursor is removed and the handler reports id 0.
    pub fn tailable_next_batch(
        &self,
        cursor_id: i64,
        batch_size: i64,
    ) -> Result<TailableBatch, CursorError> {
        let wanted = usize::try_from(batch_size)
            .ok()
            .filter(|n| *n > 0)
            .unwrap_or(usize::MAX);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        let now = (self.clock)();
        let e = inner
            .cursors
            .get_mut(&cursor_id)
            .ok_or(CursorError::NotFound(cursor_id))?;
        e.last_access = now;
        // Read on when what is buffered does not fill a batch and the stream
        // hasn't ended. The read runs outside the registry's lock, which every
        // other cursor's operations need.
        let buffered = e.remaining.len();
        let short = buffered < wanted
            && e.remaining.iter().map(Vec::len).sum::<usize>() < MAX_GETMORE_BATCH_BYTES
            && !e.invalidated
            && e.fatal_error.is_none();
        if let Some(mut p) = e.producer.take_if(|_| short) {
            drop(inner);
            let events = p.produce(wanted - buffered);
            inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let e = inner
                .cursors
                .get_mut(&cursor_id)
                .ok_or(CursorError::NotFound(cursor_id))?;
            e.position_seq = p.position();
            e.invalidated |= p.invalidated();
            e.fatal_error = p.fatal_error();
            e.remaining.extend(events);
            e.producer = Some(p);
        }
        let e = inner
            .cursors
            .get_mut(&cursor_id)
            .ok_or(CursorError::NotFound(cursor_id))?;
        let want = wanted.min(if batch_size > 0 {
            usize::MAX
        } else {
            e.remaining.len()
        });
        let take = fitting(e.remaining.iter().take(want));
        let batch: Vec<Vec<u8>> = e.remaining.drain(..take).collect();
        let position = e.position_seq;
        // The producer's fatal error sits after every event it buffered,
        // including those the open reply held back.
        if e.fatal_error.is_none() {
            if let Some(err) = e.producer.as_ref().and_then(|p| p.fatal_error()) {
                e.fatal_error = Some(err);
            }
        }
        // A fatal projection error ends the stream once the buffered events
        // have drained: a batch that reaches it fails whole, as mongod's
        // getMore does, but one that fills first is returned and the error
        // comes with the next getMore (mongod 8.2.11).
        let full = batch_size > 0 && take == want;
        let fatal = if e.remaining.is_empty() && !full {
            e.fatal_error.clone()
        } else {
            None
        };
        // A batch its last event fills says nothing of the end: the next
        // getMore is empty and closes the stream (mongod 8.2.11).
        let closed = (e.invalidated && !full || fatal.is_some()) && e.remaining.is_empty();
        if closed {
            self.finish(&mut inner, cursor_id);
        }
        Ok((batch, position, closed, fatal))
    }

    /// Close a cursor whose `getMore` read the last of it.
    fn finish(&self, inner: &mut Inner, cursor_id: i64) {
        if let Some(mut e) = inner.cursors.remove(&cursor_id) {
            e.read_on();
        }
    }

    /// Kill the given cursors, returning `(killed, not_found)`.
    pub fn kill(&self, cursor_ids: &[i64]) -> (Vec<i64>, Vec<i64>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        let mut killed = Vec::new();
        let mut not_found = Vec::new();
        for &cid in cursor_ids {
            if inner.cursors.remove(&cid).is_some() {
                killed.push(cid);
            } else {
                not_found.push(cid);
            }
        }
        (killed, not_found)
    }

    /// Record the indexes the plan behind cursor `cursor_id` reads.
    pub fn set_plan_indexes(&self, cursor_id: i64, indexes: Vec<String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = inner.cursors.get_mut(&cursor_id) {
            e.plan_indexes = indexes;
        }
    }

    /// Where the cursor reads, by the read concern that opened it.
    pub fn read_point(&self, cursor_id: i64) -> Option<ReadPoint> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cursors.get(&cursor_id).and_then(|e| e.read_at)
    }

    pub fn is_tailable(&self, cursor_id: i64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cursors.get(&cursor_id).is_some_and(|e| e.tailable)
    }

    /// The cursor reads `namespace`, not the view it names: dropping that
    /// collection or one of the plan's indexes kills it, and dropping the
    /// view does not (measured 8.2.11, 2026-10-25).
    pub fn set_reads(&self, cursor_id: i64, namespace: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = inner.cursors.get_mut(&cursor_id) {
            e.reads = Some(namespace.to_string());
        }
    }

    /// The cursor reads the buckets of time-series collection `coll`, which
    /// its command named; `named` is the namespace it is then known by, when
    /// that is not the buckets'.
    pub(crate) fn set_raw(&self, cursor_id: i64, coll: &str, named: Option<String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = inner.cursors.get_mut(&cursor_id) {
            e.raw = Some(coll.to_string());
            if let Some(ns) = named {
                let read = std::mem::replace(&mut e.namespace, ns);
                e.reads.get_or_insert(read);
            }
        }
    }

    /// The time-series collection whose buckets the cursor reads
    /// ([`Self::set_raw`]).
    pub(crate) fn raw_of(&self, cursor_id: i64) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cursors.get(&cursor_id).and_then(|e| e.raw.clone())
    }

    /// Kill every cursor on `namespace` whose plan reads index `index`, which
    /// was dropped: the next `getMore` is mongod's `175 query plan killed ::
    /// index '<name>' dropped` (measured 8.2.11, 2026-10-14). A cursor on a
    /// scan of the collection, or on another index, is not touched. These
    /// cursors kept returning documents.
    pub fn kill_index(&self, namespace: &str, index: &str) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut affected = 0;
        for e in inner.cursors.values_mut() {
            if e.reads.as_deref().unwrap_or(&e.namespace) == namespace
                && e.plan_indexes.iter().any(|i| i == index)
            {
                e.dropped = Some(format!("query plan killed :: index '{index}' dropped"));
                e.remaining.clear();
                affected += 1;
            }
        }
        affected
    }

    /// Kill every cursor open on `namespace` (a `db.coll` string), returning the
    /// count. mongod kills a collection's cursors when it's dropped or renamed;
    /// SecantusDB's cursors hold detached snapshots, so without this they'd keep
    /// serving rows after the collection is gone.
    ///
    /// The three kinds are treated differently, mirroring
    /// `cursors.kill_namespace`:
    ///
    /// * **Non-tailable** — removed outright, so the next `getMore` is
    ///   `CursorNotFound` (mongo-c-driver's `error_document/getmore`).
    /// * **Plain tailable** — *tombstoned* (`dropped = true`, entry kept) so the
    ///   next `getMore` can return `QueryPlanKilled` "collection dropped", which
    ///   is what mongod tells a tailing client and what mongo-php-driver's
    ///   `cursor-tailable_error-001` asserts on. A bare `CursorNotFound` doesn't
    ///   say why the tail ended.
    /// * **Change streams** — left alone: they drive their own drop/rename
    ///   invalidation through the producer's final `invalidate` event, and
    ///   tombstoning would replace that event with an error.
    pub fn kill_namespace(&self, namespace: &str, reason: &str) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut affected = 0;
        for e in inner.cursors.values_mut() {
            if e.reads.as_deref().unwrap_or(&e.namespace) == namespace && !e.change_stream {
                e.dropped = Some(reason.to_string());
                e.remaining.clear();
                affected += 1;
            }
        }
        affected
    }

    /// Remember the token of the last event handed to the client, so a later
    /// empty batch can re-emit it instead of rewinding to a positional
    /// high-water mark.
    pub fn remember_last_token(&self, cursor_id: i64, tok: &Bson) {
        if let Some(d) = tok.as_document() {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = inner.cursors.get_mut(&cursor_id) {
                e.last_token = Some(d.clone());
            }
        }
    }

    /// The last event token handed to this cursor's client, if any.
    pub fn last_token(&self, cursor_id: i64) -> Option<Bson> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .cursors
            .get(&cursor_id)
            .and_then(|e| e.last_token.clone())
            .map(Bson::Document)
    }

    /// The namespace a live cursor names.
    pub fn namespace_of(&self, cursor_id: i64) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cursors.get(&cursor_id).map(|e| e.namespace.clone())
    }

    /// The session that opened a live cursor: `None` when there is no such
    /// cursor, `Some(None)` when it was opened outside any session.
    pub fn owner(&self, cursor_id: i64) -> Option<Option<CursorOwner>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cursors.get(&cursor_id).map(|e| e.owner.clone())
    }

    /// The users authenticated when a live cursor was opened; `None` when
    /// there is no such cursor.
    pub fn users_of(&self, cursor_id: i64) -> Option<Vec<(String, String)>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cursors.get(&cursor_id).map(|e| e.users.clone())
    }

    /// Kill every cursor a session opened (`killSessions`).
    pub fn kill_session(&self, lsid: &[u8]) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .cursors
            .retain(|_, e| e.owner.as_ref().is_none_or(|o| o.lsid != lsid));
    }

    /// The keys of the sessions that have a cursor open, each once: what
    /// the logical session cache looks up as in use.
    pub fn sessions(&self) -> Vec<Vec<u8>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let keys: std::collections::BTreeSet<&Vec<u8>> = inner
            .cursors
            .values()
            .filter_map(|e| e.owner.as_ref().map(|o| &o.lsid))
            .collect();
        keys.into_iter().cloned().collect()
    }

    /// Kill every cursor of the sessions `lsids`, returning how many: the
    /// logical session cache closes the cursors of the sessions that ended
    /// or expired.
    pub fn kill_sessions(&self, lsids: &std::collections::HashSet<Vec<u8>>) -> usize {
        if lsids.is_empty() {
            return 0;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.cursors.len();
        inner
            .cursors
            .retain(|_, e| e.owner.as_ref().is_none_or(|o| !lsids.contains(&o.lsid)));
        before - inner.cursors.len()
    }

    /// Kill every cursor whose session `matches(id, owner uid)` picks
    /// (`killAllSessionsByPattern`); a cursor outside any session is left
    /// alone.
    pub fn kill_matching(&self, matches: impl Fn(&[u8], &[u8]) -> bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cursors.retain(|_, e| {
            e.owner.as_ref().is_none_or(|o| {
                let (id, uid) = crate::session::key_parts(&o.lsid);
                !matches(&id, &uid)
            })
        });
    }

    /// Flag a non-tailable cursor as opened under a `maxTimeMS`.
    pub fn mark_time_limited(&self, cursor_id: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = inner.cursors.get_mut(&cursor_id) {
            if !e.tailable {
                e.time_limited = true;
            }
        }
    }

    pub fn is_time_limited(&self, cursor_id: i64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .cursors
            .get(&cursor_id)
            .is_some_and(|e| e.time_limited)
    }

    pub fn was_dropped(&self, cursor_id: i64) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .cursors
            .get(&cursor_id)
            .and_then(|e| e.dropped.clone())
    }

    /// Mark a cursor invalidated (a blocked tailable getMore wakes and ends).
    /// No-op if the cursor is gone.
    pub fn invalidate(&self, cursor_id: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = inner.cursors.get_mut(&cursor_id) {
            e.invalidated = true;
        }
    }

    /// Number of live cursors (after a prune pass).
    pub fn len(&self) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        inner.cursors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `serverStatus`'s `metrics.cursor`. `open.total` is live so drivers can
    /// track cursor lifecycle (mongo-php-driver `cursor-destruct-001`).
    pub fn server_status(&self) -> Document {
        let (mut no_timeout, mut pinned, mut total) = (0_i64, 0_i64, 0_i64);
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            self.prune_locked(&mut inner);
            for e in inner.cursors.values() {
                total += 1;
                no_timeout += i64::from(e.no_cursor_timeout);
                pinned += i64::from(e.busy);
            }
        }
        let m = &self.metrics;
        let mut lifespan: Vec<(&str, i64)> = LIFESPANS
            .iter()
            .zip(&m.lifespan)
            .map(|((_, name), n)| (*name, n.load(Relaxed)))
            .collect();
        lifespan.sort_unstable();
        // The three a mongos counts are zero on a mongod.
        doc! {
            "moreThanOneBatch": m.more_than_one_batch.load(Relaxed),
            "timedOut": m.timed_out.load(Relaxed),
            "totalOpened": m.opened.load(Relaxed),
            "lifespan": lifespan
                .into_iter()
                .map(|(name, n)| (name.to_string(), Bson::Int64(n)))
                .collect::<Document>(),
            "open": {
                "multiTarget": 0_i64,
                "noTimeout": no_timeout,
                "pinned": pinned,
                "queuedData": 0_i64,
                "singleTarget": 0_i64,
                "total": total,
            },
        }
    }

    /// One live cursor as [`CursorRegistry::snapshot`] describes it.
    pub fn snapshot_of(&self, cursor_id: i64) -> Option<CursorSnapshot> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cursors.get(&cursor_id).map(|e| CursorSnapshot {
            cursor_id,
            namespace: e.namespace.clone(),
            remaining: e.remaining.len(),
            last_access: e.last_access,
            tailable: e.tailable,
            await_data: e.await_data,
            no_cursor_timeout: e.no_cursor_timeout,
            listing: e.listing.clone(),
            users: e.users.clone(),
        })
    }

    /// Describe the live cursors (for `currentOp` / admin), sorted by id.
    pub fn snapshot(&self) -> Vec<CursorSnapshot> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        let mut out: Vec<CursorSnapshot> = inner
            .cursors
            .iter()
            .map(|(id, e)| CursorSnapshot {
                cursor_id: *id,
                namespace: e.namespace.clone(),
                remaining: e.remaining.len(),
                last_access: e.last_access,
                tailable: e.tailable,
                await_data: e.await_data,
                no_cursor_timeout: e.no_cursor_timeout,
                listing: e.listing.clone(),
                users: e.users.clone(),
            })
            .collect();
        out.sort_by_key(|s| s.cursor_id);
        out
    }

    /// How long an ordinary cursor may sit idle, in seconds (0 or less:
    /// for ever).
    pub fn idle_ttl_seconds(&self) -> f64 {
        f64::from_bits(
            self.idle_ttl_seconds
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// `setParameter cursorTimeoutMillis`: mongod times a cursor out once it
    /// has sat idle longer than this, and at 0 or less, at once. The next
    /// prune is made due, so a shorter timeout applies at the next use of
    /// the registry.
    pub fn set_cursor_timeout_millis(&self, millis: i64) {
        let seconds = if millis <= 0 {
            f64::MIN_POSITIVE
        } else {
            millis as f64 / 1000.0
        };
        self.idle_ttl_seconds
            .store(seconds.to_bits(), std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut inner) = self.inner.lock() {
            inner.last_prune = f64::NEG_INFINITY;
        }
    }

    /// The prune cadence — capped at 60s and a tenth of the TTL so a cursor
    /// can't outlive its TTL by more than ~10% (`cursors.py::_prune_interval`).
    fn prune_interval(&self) -> f64 {
        let ttl = self.idle_ttl_seconds();
        if ttl <= 0.0 {
            return f64::INFINITY;
        }
        60.0_f64.min(ttl / 10.0)
    }

    /// Drop cursors idle past their TTL, no more than once per prune interval.
    fn prune_locked(&self, inner: &mut Inner) {
        let now = (self.clock)();
        if now - inner.last_prune < self.prune_interval() {
            return;
        }
        let idle = self.idle_ttl_seconds();
        inner.cursors.retain(|_cid, e| {
            // A session's cursor lives as long as its session: the logical
            // session cache closes it when that ends or expires.
            // One a `getMore` is reading is not idle.
            if e.no_cursor_timeout || e.owner.is_some() || e.busy || idle <= 0.0 {
                return true;
            }
            let keep = e.last_access >= now - idle;
            if let Some(opened) = e.opened.as_mut().filter(|_| !keep) {
                opened.timed_out = true;
            }
            keep
        });
        inner.last_prune = now;
    }
}

/// Mint a unique cursor id: 63-bit random, odd for ordinary cursors, `> 2**32`
/// for tailable ones (`cursors.py::register` / `register_tailable`).
fn mint_id(cursors: &HashMap<i64, Entry>, tailable: bool) -> Result<i64, CursorError> {
    for _ in 0..8 {
        let bits = rand::random::<u64>() >> 1; // clear the sign bit → positive i64
        let candidate = if tailable {
            bits | (1u64 << 32)
        } else {
            bits | 1
        } as i64;
        if !cursors.contains_key(&candidate) {
            return Ok(candidate);
        }
    }
    Err(CursorError::MintFailed)
}

// --- command handlers ----------------------------------------------------

/// `getMore` as mongod's IDL parses it, before the command runs: the
/// cursor id, `collection`, their types and the fields it takes. A command
/// refused here never ran -- no `Slow query` line, no profile entry, not a
/// connection's first command (RM-386, measured 8.2.11). The cursor's id.
pub(crate) fn get_more_parse(doc: &Document) -> Result<i64, CommandError> {
    // mongod PARSES before it looks the cursor up, so a wrong-typed argument is
    // its own error rather than CursorNotFound about a cursor that exists. Its
    // IDL checks the other fields' types and unknown fields first, then the
    // required `collection`, and the command-name field (the cursor id) last:
    // `{getMore: 1}` is refused for the missing `collection` (RM-606,
    // measured 8.2.11).
    if doc.contains_key("collection") {
        argtypes::require_required_string(doc, "collection", "getMore.collection")?;
    }
    argtypes::require_number(doc, "batchSize", "getMore.batchSize")?;
    argtypes::require_number(doc, "maxTimeMS", "getMore.maxTimeMS")?;
    if let Some(time) = doc.get("lastKnownCommittedOpTime") {
        op_time("lastKnownCommittedOpTime", time)?;
    }
    const FIELDS: &[&str] = &[
        "getMore",
        "collection",
        "batchSize",
        "term",
        "lastKnownCommittedOpTime",
        "includeQueryStatsMetrics",
    ];
    if let Some(key) = argtypes::unknown_field(doc, FIELDS) {
        return Err(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'getMore.{key}' is an unknown field."),
        ));
    }
    argtypes::require_required_string(doc, "collection", "getMore.collection")?;
    if let Some(n) = doc.get("batchSize").and_then(as_i64).filter(|n| *n < 0) {
        return Err(CommandError::new(
            2,
            "BadValue",
            format!("BSON field 'batchSize' value must be >= 0, actual value '{n}'"),
        ));
    }
    let coll = doc.get("collection").and_then(Bson::as_str).unwrap_or("");
    if coll.is_empty() {
        return Err(CommandError::new(
            73,
            "InvalidNamespace",
            "Collection names cannot be empty",
        ));
    }
    let cursor_id = match doc.get("getMore") {
        Some(Bson::Int64(id)) => *id,
        None | Some(Bson::Null) => {
            return Err(CommandError::new(
                40414,
                "IDLFailedToParse",
                "BSON field 'getMore.getMore' is missing but a required field",
            ))
        }
        Some(other) => {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "BSON field 'getMore.getMore' is the wrong type '{}', expected type 'long'",
                    secantus_core::query::bson_type_name(other)
                ),
            ))
        }
    };
    Ok(cursor_id)
}

/// An operation time, `{ts, t}`, as mongod reads one sent to it.
fn op_time(field: &str, value: &Bson) -> Result<(), CommandError> {
    let Bson::Document(time) = value else {
        return Err(CommandError::new(
            10065,
            "Location10065",
            format!("invalid parameter: expected an object ({field})"),
        ));
    };
    match time.get("ts") {
        Some(Bson::Timestamp(_)) => {}
        None | Some(Bson::Null) => {
            return Err(CommandError::new(
                40414,
                "IDLFailedToParse",
                "BSON field 'OpTimeBase.ts' is missing but a required field",
            ))
        }
        Some(other) => {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "BSON field 'OpTimeBase.ts' is the wrong type '{}', expected type \
                     'timestamp'",
                    secantus_core::query::bson_type_name(other)
                ),
            ))
        }
    }
    argtypes::require_number(time, "t", "OpTimeBase.t")
}

/// `getMore` — pull the next batch from a cursor. Non-tailable path; the
/// tailable change-stream path is deferred (see the module docs).
pub fn get_more(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let id = doc.get("getMore").and_then(as_i64).unwrap_or(0);
    ctx.raw_data = ctx.cursors()?.raw_of(id);
    let reply = read_on(doc, ctx);
    // Its line and entry name the command that opened it as it was sent.
    if let Some(coll) = &ctx.raw_data {
        if let Some(opened) = ctx
            .exec_stats
            .as_mut()
            .and_then(|e| e.originating_command.as_mut())
        {
            *opened = crate::raw_data::as_sent(std::mem::take(opened), coll);
        }
    }
    reply
}

/// [`get_more`], the cursor's own namespace aside.
fn read_on(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let cursor_id = get_more_parse(doc)?;
    let coll = doc.get("collection").and_then(Bson::as_str).unwrap_or("");
    // Tri-state like `find`'s, but the absent-default differs: mongod's 101
    // applies only to the FIRST batch — an unspecified getMore batchSize means
    // "fill up to 16MB", for a tailable cursor too.
    let batch_size = doc.get("batchSize").and_then(as_i64).filter(|&b| b > 0);
    let ns = format!("{}.{}", ctx.db_name, coll);
    let cursors = ctx.cursors()?;
    // Zero is the id of a closed cursor, never a live one.
    if cursor_id == 0 {
        return Ok(cursor_not_found(0));
    }

    let info = match cursors.info(cursor_id) {
        Ok(i) => i,
        Err(_) => return Ok(cursor_not_found(cursor_id)),
    };
    // The namespace named must be the cursor's.
    if !info.namespace.is_empty() && ns != info.namespace {
        return Ok(CommandError::new(
            13,
            "Unauthorized",
            format!(
                "Requested getMore on namespace '{ns}', but cursor belongs to a different \
                 namespace {}",
                info.namespace
            ),
        )
        .into_reply());
    }
    // `maxTimeMS` on a getMore is how long an awaitData cursor waits for more;
    // any other cursor has nothing to wait for and refuses it.
    if !(info.tailable && info.await_data) && doc.get("maxTimeMS").is_some_and(|v| *v != Bson::Null)
    {
        return Ok(CommandError::new(
            2,
            "BadValue",
            "cannot set maxTimeMS on getMore command for a non-awaitData cursor",
        )
        .into_reply());
    }
    crate::ops::note_cursor(cursors.snapshot_of(cursor_id));
    // mongod checks the operation for interrupt once it has the cursor
    // pinned, unless the cursor waits for data (`getmore_cmd.cpp`, RM-360).
    if !(info.tailable && info.await_data) {
        secantus_core::deadline::check_for_interrupt()?;
    }
    crate::explain::plans_nothing();
    // The collection was dropped out from under a plain tailable cursor: say so
    // before anything else, since any buffered rows are stale. mongod kills the
    // plan executor with QueryPlanKilled (175) and names the namespace;
    // mongo-php-driver's `cursor-tailable_error-001` asserts the message
    // mentions "collection dropped" rather than a bare CursorNotFound, which
    // wouldn't tell a tailing client why its tail ended.
    let dropped = cursors.was_dropped(cursor_id);
    if info.streaming {
        return stream_get_more(cursor_id, batch_size, &ns, dropped, info.write_concern, ctx);
    }
    if let Some(reason) = dropped {
        cursors.kill(&[cursor_id]);
        return Ok(CommandError::new(175, "QueryPlanKilled", reason).into_reply());
    }
    if info.tailable {
        let registry = ctx.cursors.clone();
        let claim = registry.map_or(Err(CursorError::NotFound(cursor_id)), |r| {
            r.claim(cursor_id)
        });
        let _claim = match claim {
            Ok(claim) => claim,
            Err(CursorError::InUse(_)) => return Ok(cursor_in_use(cursor_id)),
            Err(_) => return Ok(cursor_not_found(cursor_id)),
        };
        let storage = ctx.storage()?;
        // awaitData: block until an event arrives or maxTimeMS elapses, instead
        // of busy-polling. pymongo doesn't always send maxTimeMS on change-stream
        // getMore, so default to 1s (also lets the connection thread be reaped on
        // shutdown). A non-await_data cursor or a zero deadline polls exactly once.
        let max_time_ms = doc.get("maxTimeMS").and_then(as_i64).unwrap_or(1000).max(0) as u64;
        let deadline = Instant::now() + Duration::from_millis(max_time_ms);
        let mut awaited = Duration::ZERO;
        // Read now: a stream that ends in this batch takes it along.
        let last_token = cursors.last_token(cursor_id);

        let mut batch;
        let mut position;
        let mut closed;
        let mut fatal;
        // A change stream's poll is of the committed oplog by itself.
        let committed = cursors.read_point(cursor_id) == Some(ReadPoint::Majority);
        loop {
            let next = || cursors.tailable_next_batch(cursor_id, batch_size.unwrap_or(0));
            let next = if committed && !info.change_stream {
                crate::snapshot::at_majority(storage, next)?
            } else {
                next()
            };
            match next {
                Ok((b, p, c, f)) => {
                    batch = b;
                    position = p;
                    closed = c;
                    fatal = f;
                }
                // Killed since this `getMore` claimed it.
                Err(_) => return Ok(cursor_killed()),
            }
            // A fatal projection error (e.g. the user pipeline stripped the
            // resume-token `_id`) ends the stream immediately — don't block.
            if fatal.is_some() {
                break;
            }
            if !batch.is_empty() || closed || !info.await_data {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            // `killOp` ends the wait (mongod 8.2.11: 11601 under the getMore
            // executor's wrapper). Checked at least every 100 ms.
            if crate::ops::current_killed() {
                return Ok(CommandError::new(
                    11601,
                    "Interrupted",
                    "Executor error during getMore :: caused by :: operation was interrupted",
                )
                .into_reply());
            }
            // Block on the storage oplog condvar until it advances past
            // `position` or the deadline; then re-poll (the producer reads the
            // newly-appended entries). killCursors wakes this via notify.
            // The wait holds no execution ticket, as mongod's lets its
            // locks and ticket go while it waits for data (RM-355).
            // mongod 8.2.11 yields twice for each wait for data -- the
            // executor's yield on reaching the end, then the yield it waits
            // for inserts in -- and each takes its ticket again (measured
            // 2026-11-17: 4 execution admissions for a getMore that waits
            // once, 6 for one woken by a write its filter rejects, which
            // waits twice). So: one empty yield, then ONE ticketless wait
            // for the whole of it; the 100 ms slices only let `killOp` and
            // the deadline be seen, and take no ticket of their own (RM-355).
            crate::lock_manager::without_ticket(|| ());
            crate::lock_manager::without_ticket(|| loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero()
                    || crate::ops::current_killed()
                    || cursors.info(cursor_id).is_err()
                {
                    break;
                }
                let slice = left.min(Duration::from_millis(100));
                let slice = slice.as_millis().max(1) as u64;
                let tail = if committed {
                    storage.wait_for_majority_oplog(position, slice)
                } else {
                    storage.wait_for_oplog(position, slice)
                };
                if tail > position {
                    break;
                }
            });
            awaited += now.elapsed();
        }
        ctx.awaited.set(ctx.awaited.get() + awaited);

        // A fatal projection error ends the stream with an `ok: 0` reply (the
        // cursor was already dropped in the registry). mongod leads the reply
        // with the error's labels.
        if let Some(err) = fatal {
            if let Some(stats) = &ctx.top_stats {
                stats.status.runs.stream_failed(&err);
            }
            let labelled = err.code == 280;
            let mut reply = err.into_reply();
            if labelled {
                crate::transactions::add_label_first(&mut reply, "NonResumableChangeStreamError");
            }
            return Ok(reply);
        }
        // A stream that ended is gone: its id reads as 0 and a later getMore
        // finds no cursor.
        if closed {
            cursors.kill(&[cursor_id]);
        }

        // postBatchResumeToken: the last event's token when this batch carried
        // events. On an EMPTY batch a high-water-mark token lets a client resume
        // past a quiet getMore — but only if it is actually newer than the last
        // event we delivered. mongod does not rewind: when nothing has happened
        // since the last event, the token stays that event's, and mongocxx's
        // "must continuously track the last seen resumeToken" asserts exactly
        // that (its final read is empty and must still equal the previous
        // token). Emitting a fresh high-water token there replaced a real token
        // — carrying its `ns` and `documentKey` — with a positional one whose
        // both fields are empty.
        //
        // A batch that was not filled read on to `position`, and its token is
        // a mark there when that is past its last event; one filled to the
        // size asked for stops at its last event (measured 8.2.11).
        let read_on = !closed
            && Some(batch.len() as i64) != batch_size
            && cursors
                .info(cursor_id)
                .is_ok_and(|info| !info.has_remaining);
        let pbrt = match post_batch_resume_token(&batch) {
            Some(tok) => {
                let mark = read_on
                    .then(|| storage.high_water_mark_token(position))
                    .and_then(|bytes| secantus_core::bsondoc::from_bytes(&bytes).ok())
                    .map(Bson::Document)
                    .filter(|mark| token_position(mark) > token_position(&tok));
                let tok = mark.unwrap_or(tok);
                cursors.remember_last_token(cursor_id, &tok);
                Some(tok)
            }
            None => {
                let bytes = storage.high_water_mark_token(position);
                let hwm = if bytes.is_empty() {
                    None
                } else {
                    secantus_core::bsondoc::from_bytes(bytes.as_slice())
                        .ok()
                        .map(Bson::Document)
                };
                match (hwm, last_token) {
                    // The stream ended in the event sent last.
                    (_, Some(l)) if closed => Some(l),
                    // Only move forward: a high-water mark at or behind the
                    // last delivered event would rewind the client's token.
                    (Some(h), Some(l)) if token_position(&h) > token_position(&l) => Some(h),
                    (_, Some(l)) => Some(l),
                    (h, None) => h,
                }
            }
        };
        // mongod's order: the batch (spliced first), its token, `invalidated`
        // when the stream ended in this batch, the id, the namespace. A resume
        // token belongs to a change stream; a tailable cursor on a capped
        // collection has none.
        let mut cursor_doc = Document::new();
        if let Some(tok) = pbrt.filter(|_| info.change_stream) {
            cursor_doc.insert("postBatchResumeToken", tok);
        }
        if closed && info.change_stream {
            cursor_doc.insert("invalidated", true);
        }
        cursor_doc.insert("id", Bson::Int64(if closed { 0 } else { cursor_id }));
        cursor_doc.insert("ns", ns);
        // Raw splice, same as the plain getMore below: the event blobs go to
        // the wire encoder undecoded. The postBatchResumeToken only ever
        // needed the LAST blob (`post_batch_resume_token`), so nothing here
        // requires materialising the whole batch any more; the splice keeps
        // the exact old field order (nextBatch, id, ns, postBatchResumeToken).
        ctx.pending_batch = Some(crate::PendingBatch {
            batch_field: "nextBatch",
            batch,
        });
        return Ok(doc! { "cursor": cursor_doc, "ok": 1.0 });
    }

    let counts = cursors.counts(cursor_id);
    let (batch, exhausted) =
        match cursors.next_batch(cursor_id, batch_size.unwrap_or(0), MAX_GETMORE_BATCH_BYTES) {
            Ok(x) => x,
            Err(_) => return Ok(cursor_not_found(cursor_id)),
        };
    if let Some(counts) = counts {
        report_counts(
            cursors,
            cursor_id,
            &counts,
            batch.len(),
            exhausted,
            batch_size,
        )?;
        if let Some(examined) = counts.examined {
            let (keys, docs) = examined.batch(batch.len(), exhausted);
            let returned = examined.returned + batch.len();
            cursors.update_counts(cursor_id, |c| {
                if let Some(e) = c.examined.as_mut() {
                    e.returned = returned;
                }
            });
            ctx.exec_stats = Some(crate::ExecStats {
                keys_examined: keys,
                docs_examined: docs,
                cursor_id,
                exhausted,
                plan_summary: examined.plan_summary,
                originating_command: Some(examined.command),
                write_concern: info.write_concern,
                has_sort_stage: counts.has_sort_stage,
                exec_stages: None,
                write_run: None,
            });
        } else if let Some(origin) = counts.origin {
            let mut unions = counts.unions;
            let (keys_examined, docs_examined) = crate::union_reads::take_due(
                &mut unions,
                counts.returned,
                batch.len(),
                batch_size.unwrap_or(0).max(0) as usize,
            );
            cursors.update_counts(cursor_id, |c| {
                c.unions = unions;
                c.returned += batch.len();
            });
            // A cursor whose documents were all read for its first batch: its
            // `getMore` names the command that opened it, and examines nothing
            // (measured 8.2.11).
            ctx.exec_stats = Some(crate::ExecStats {
                keys_examined,
                docs_examined,
                cursor_id,
                exhausted,
                plan_summary: counts.plan_summary,
                originating_command: Some(origin),
                write_concern: info.write_concern,
                has_sort_stage: counts.has_sort_stage,
                exec_stages: None,
                write_run: None,
            });
        }
    }
    // The registry already holds the batch as pre-encoded blobs; hand them to
    // the server (`ctx.pending_batch`) to splice onto the wire without the
    // decode→re-encode round-trip `docs_to_bson` would cost. The reply carries
    // only the cursor envelope. (The tailable branch above splices the same
    // way; its postBatchResumeToken decodes only the last blob.)
    ctx.pending_batch = Some(crate::PendingBatch {
        batch_field: "nextBatch",
        batch,
    });
    Ok(doc! {
        "cursor": {
            "id": Bson::Int64(if exhausted { 0 } else { cursor_id }),
            "ns": ns,
        },
        "ok": 1.0,
    })
}

/// A `getMore` on a streaming cursor: the next batch read now, from where
/// the last one stopped, outside the registry's lock.
/// Another `getMore` is reading the cursor.
fn cursor_in_use(cursor_id: i64) -> Document {
    in_use_error(cursor_id).into_reply()
}

pub(crate) fn in_use_error(cursor_id: i64) -> CommandError {
    CommandError::new(
        143,
        "CursorInUse",
        format!("cursor id {cursor_id} is already in use"),
    )
}

/// The cursor was killed while this `getMore` read it or waited on it.
fn cursor_killed() -> Document {
    CommandError::new(
        237,
        "CursorKilled",
        "Executor error during getMore :: caused by :: operation was interrupted",
    )
    .into_reply()
}

fn stream_get_more(
    cursor_id: i64,
    batch_size: Option<i64>,
    ns: &str,
    dropped: Option<String>,
    write_concern: bool,
    ctx: &mut CommandContext,
) -> HandlerResult {
    let cursors = ctx
        .cursors
        .clone()
        .ok_or_else(|| CommandError::new(1, "InternalError", "cursor registry not configured"))?;
    let mut stream = match cursors.take_stream(cursor_id) {
        Ok(Some(s)) => s,
        Ok(None) | Err(CursorError::NotFound(_)) => return Ok(cursor_not_found(cursor_id)),
        Err(_) => {
            return Ok(cursor_in_use(cursor_id));
        }
    };
    // Dropped under it: a cursor stage still returns what it buffered.
    if let Some(reason) = dropped {
        if !stream.source_gone(&reason) {
            cursors.return_stream(cursor_id, stream, true);
            return Ok(CommandError::new(175, "QueryPlanKilled", reason).into_reply());
        }
    }
    if let Some(command) = stream.deferred() {
        let reply = deferred_get_more(cursor_id, batch_size, ns, command, stream, &cursors, ctx);
        if let Some(e) = ctx.exec_stats.as_mut() {
            e.write_concern = write_concern;
        }
        return reply;
    }
    let storage = ctx
        .storage
        .clone()
        .ok_or_else(|| CommandError::new(1, "InternalError", "no storage configured"))?;
    let want = batch_size.unwrap_or(0).max(0) as usize;
    let counts = cursors.counts(cursor_id);
    let batch = match stream.next_batch(storage.as_ref(), want, MAX_GETMORE_BATCH_BYTES) {
        Ok(b) => b,
        Err(e) => {
            // A read that failed ends the cursor, as on mongod.
            cursors.return_stream(cursor_id, stream, true);
            return Err(get_more_error(e));
        }
    };
    if let Some(counts) = counts {
        report_counts(
            &cursors,
            cursor_id,
            &counts,
            batch.docs.len(),
            batch.exhausted,
            batch_size,
        )?;
    }
    let open = !batch.exhausted;
    ctx.exec_stats = Some(crate::ExecStats {
        keys_examined: batch.keys_examined,
        docs_examined: batch.docs_examined,
        // mongod names the cursor on every getMore line, the last one too.
        cursor_id,
        exhausted: batch.exhausted,
        plan_summary: stream.plan_summary(),
        originating_command: Some(stream.originating_command()),
        write_concern,
        has_sort_stage: stream.has_sort_stage(),
        exec_stages: ctx
            .profiling
            .is_some()
            .then(|| stream.exec_stages())
            .flatten(),
        write_run: None,
    });
    cursors.return_stream(cursor_id, stream, batch.exhausted);
    ctx.pending_batch = Some(crate::PendingBatch {
        batch_field: "nextBatch",
        batch: batch.docs,
    });
    Ok(doc! {
        "cursor": {
            "id": Bson::Int64(if open { cursor_id } else { 0 }),
            "ns": ns,
        },
        "ok": 1.0,
    })
}

/// What a `getMore` of a cursor reports of its plan (RM-400): mongod 8.2.11
/// profiles it with what the cursor's operations have counted so far --
/// its own work added to what the last one reported -- and a query-layer
/// sort read through the cursor stage once more for each buffer the stage
/// loaded for this batch. `returned`: the batch's documents; a batch that
/// came up short of `batch_size` (none: as many as fit) found the end, and
/// asked the stages for one more.
fn report_counts(
    cursors: &CursorRegistry,
    cursor_id: i64,
    counts: &CursorCounts,
    returned: usize,
    exhausted: bool,
    batch_size: Option<i64>,
) -> Result<(), CommandError> {
    secantus_core::memlimit::add_report(&counts.reported);
    let found_end = exhausted && batch_size.is_none_or(|n| (returned as i64) < n);
    // A slot-based plan's `getMore` pings once for each result its last
    // stage hands over and once for the end it finds, and its tracker goes
    // on from the batch before (RM-355).
    if let Some(pings) = counts.sbe_pings {
        secantus_core::deadline::set_yield_pings(pings);
        if !counts.sbe_quiet {
            secantus_core::deadline::work_units((returned + usize::from(found_end)) as i64)
                .map_err(|_| CommandError::max_time_expired())?;
        }
        // (The tracker is kept below, once the buffers the batch loaded
        // have pinged over it.)
        if counts.sbe_counted {
            secantus_core::deadline::pipeline_counted();
        }
    }
    // A `$group` and its `$project` outside a transaction: the stages pull
    // through the cursor stage, which loads a buffer, a global lock, as they
    // reach the end of the last one; a `getMore` that loads any restores its
    // saved executor, one check more (RM-1101).
    let mut group_loads = counts.group_loads.clone();
    // The `$sort` after the cursor stage passes on each document with one
    // `getNext`, and one more finds its end, each a tick of the pipeline's
    // checker, which goes on from the batch before (RM-360).
    if let Some(ticks) = counts.ticks {
        let mut tail = counts.tail.clone();
        let mut pulls = returned + usize::from(found_end);
        let n = match tail.as_mut() {
            Some(t) => {
                let before = t.pulled;
                let (n, _) = t.batch(batch_size.filter(|n| *n > 0).map(|n| n as usize));
                // The buffers are loaded for what the `$skip`s and
                // `$limit`s pulled from the groups, not for what they
                // returned (RM-1101).
                pulls = t.pulled - before;
                n
            }
            None => (counts.tick_streams.max(1) * (returned + usize::from(found_end))) as u64,
        };
        // A `$group` and its `$project` outside a transaction: the stages
        // pull through the cursor stage, which loads a buffer, a global
        // lock, as they reach the end of the last one; a `getMore` that
        // loads any restores its saved executor, one check more (RM-1101).
        if let Some(loads) = group_loads.as_mut() {
            loads.pull(pulls)?;
        }
        secantus_core::deadline::resume_ticks(ticks);
        secantus_core::deadline::tick_stages(n)?;
        secantus_core::deadline::pipeline_counted();
        let left = secantus_core::deadline::ticks_to_check();
        cursors.update_counts(cursor_id, |c| {
            c.ticks = Some(left);
            c.tail = tail;
        });
    } else if let Some(loads) = group_loads.as_mut() {
        loads.pull(returned + usize::from(found_end))?;
    }
    if counts.sbe_pings.is_some() {
        let left = secantus_core::deadline::yield_pings();
        cursors.update_counts(cursor_id, |c| c.sbe_pings = Some(left));
    }
    if let Some(loads) = group_loads {
        cursors.update_counts(cursor_id, |c| c.group_loads = Some(loads));
    }
    if let Some(mut foreign) = counts.foreign.clone() {
        take_loads(foreign.pull(returned + usize::from(found_end)))?;
        cursors.update_counts(cursor_id, |c| c.foreign = Some(foreign));
    }
    let Some(mut loads) = counts.loads.clone() else {
        return Ok(());
    };
    if let Some(extra) = loads.pull(returned + usize::from(found_end)) {
        secantus_core::memlimit::add_sort_counts(&loads.sort, extra);
        if loads.locks {
            take_loads(usize::try_from(extra).unwrap_or(0))?;
        }
    }
    cursors.update_counts(cursor_id, |c| c.loads = Some(loads));
    Ok(())
}

/// The operation ended with cursor `cursor_id` open: keep what it reported
/// of its plan, which the cursor's next operation reports again (RM-400).
pub(crate) fn keep_reported(cursors: &CursorRegistry, cursor_id: i64) {
    let reported = secantus_core::memlimit::report();
    cursors.update_counts(cursor_id, |c| c.reported = reported);
}

/// An executor's error met by a `getMore`, which mongod names rather than
/// the command that opened the cursor (measured 8.2.11, 2026-10-24).
fn get_more_error(mut e: CommandError) -> CommandError {
    if let Some((_, cause)) = e
        .errmsg
        .strip_prefix("Executor error during ")
        .and_then(|m| m.split_once(" :: caused by :: "))
    {
        e.errmsg = format!("Executor error during getMore :: caused by :: {cause}");
    }
    e
}

/// The first `getMore` of an `aggregate` asked for a first batch of none,
/// which mongod runs nothing of until now (measured 8.2.11, 2026-10-25):
/// the pipeline runs here, its first batch is this `getMore`'s, and what it
/// leaves reads on under the id the client holds.
fn deferred_get_more(
    cursor_id: i64,
    batch_size: Option<i64>,
    ns: &str,
    command: Document,
    stream: Box<dyn StreamCursor>,
    cursors: &CursorRegistry,
    ctx: &mut CommandContext,
) -> HandlerResult {
    let mut run = command.clone();
    let mut cursor = run.get_document("cursor").cloned().unwrap_or_default();
    // A `getMore` with no batch size takes what fits.
    let size = batch_size.filter(|n| *n > 0).unwrap_or(i64::MAX);
    cursor.insert("batchSize", Bson::Int64(size));
    run.insert("cursor", cursor);
    crate::aggregate::express_get_more_check(&command, ctx);
    let _first = crate::stage_locks::first_get_more(!cursors.locks_internally(cursor_id));
    // The `aggregate` itself counted what the pipeline mentions.
    let ran = crate::operator_counters::quietly(|| crate::aggregate::aggregate(&run, ctx));
    let reply = match ran {
        Ok(reply) if reply.ok_number() != Ok(0.0) => reply,
        Ok(reply) => {
            cursors.return_stream(cursor_id, stream, true);
            return Ok(reply);
        }
        Err(e) => {
            cursors.return_stream(cursor_id, stream, true);
            return Err(get_more_error(e));
        }
    };
    let opened = reply
        .get_document("cursor")
        .ok()
        .and_then(|c| c.get_i64("id").ok())
        .unwrap_or(0);
    if opened == 0 {
        cursors.return_stream(cursor_id, stream, true);
    } else if !cursors.adopt(opened, cursor_id) {
        // Killed while its pipeline ran.
        cursors.return_stream(cursor_id, stream, true);
        return Ok(cursor_not_found(cursor_id));
    }
    ctx.exec_stats = Some(crate::ExecStats {
        keys_examined: 0,
        docs_examined: 0,
        cursor_id,
        exhausted: opened == 0,
        plan_summary: None,
        originating_command: Some(command),
        // The caller's: the cursor the client holds.
        write_concern: false,
        has_sort_stage: false,
        exec_stages: None,
        write_run: None,
    });
    let id = Bson::Int64(if opened == 0 { 0 } else { cursor_id });
    // A batch the pipeline streamed rides beside the reply.
    if let Some(pending) = ctx.pending_batch.as_mut() {
        pending.batch_field = "nextBatch";
        return Ok(doc! { "cursor": { "id": id, "ns": ns }, "ok": 1.0 });
    }
    let batch = reply
        .get_document("cursor")
        .ok()
        .and_then(|c| c.get_array("firstBatch").ok())
        .cloned()
        .unwrap_or_default();
    Ok(doc! { "cursor": { "nextBatch": batch, "id": id, "ns": ns }, "ok": 1.0 })
}

/// `killCursors` as mongod's IDL parses it, before the command runs: its
/// fields, and each cursor id's type. A command refused here never ran --
/// no `Slow query` line, no profile entry, not a connection's first command
/// (RM-386, measured 8.2.11). The ids it names.
pub(crate) fn kill_cursors_parse(doc: &Document) -> Result<Vec<i64>, CommandError> {
    // A non-array `cursors` used to fall through to an empty list and report
    // ok:1 — the caller was told cursors it named were killed when none were.
    argtypes::require_required_array(doc, "cursors", "killCursors.cursors")?;
    if let Some(key) = argtypes::unknown_field(doc, &["killCursors", "cursors"]) {
        return Err(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'killCursors.{key}' is an unknown field."),
        ));
    }
    let mut cursor_ids: Vec<i64> = Vec::new();
    if let Some(Bson::Array(listed)) = doc.get("cursors") {
        for (i, id) in listed.iter().enumerate() {
            match id {
                Bson::Int64(id) => cursor_ids.push(*id),
                // A null names no cursor and is passed over (measured).
                Bson::Null => {}
                other => {
                    return Err(CommandError::new(
                        14,
                        "TypeMismatch",
                        format!(
                            "BSON field 'killCursors.cursors.{i}' is the wrong type '{}', \
                             expected type 'long'",
                            secantus_core::query::bson_type_name(other)
                        ),
                    ))
                }
            }
        }
    }
    Ok(cursor_ids)
}

/// `killCursors` — explicitly close cursors.
pub fn kill_cursors(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let cursor_ids = kill_cursors_parse(doc)?;
    // A blocked tailable getMore waits on the STORAGE oplog condvar, not the
    // registry, so wake it via the storage's notify (best-effort: a cursorless
    // or storageless context just skips it).
    let storage = ctx.storage.clone();
    let cursors = ctx.cursors()?;
    // A user kills its own cursors; another user's take `killAnyCursor` on
    // the cluster (measured 8.2.11: `killCursors` on the collection does not
    // do it). A cursor that does not exist is reported, not refused.
    if let Some(az) = crate::rbac::enforced(ctx)? {
        if !az.is_authorized(&crate::privileges::Resource::Cluster, &["killAnyCursor"]) {
            for &cid in &cursor_ids {
                if let Some(opened_by) = cursors.users_of(cid) {
                    if !crate::rbac::coauthorized(&opened_by, &az.principals) {
                        // mongod's refusal is the command's, as for any
                        // other it does not allow (measured 8.2.11).
                        return Err(crate::authz::unauthorized(&ctx.db_name, doc));
                    }
                }
            }
        }
    }
    // Invalidate + remove first so the woken getMore re-polls and sees the
    // cursor gone (CursorNotFound) or invalidated, rather than reporting it
    // still alive after the client killed it.
    for &cid in &cursor_ids {
        cursors.invalidate(cid);
    }
    let (killed, not_found) = cursors.kill(&cursor_ids);
    if let Some(s) = storage {
        s.notify_oplog_waiters();
    }
    Ok(doc! {
        "cursorsKilled": int64_array(killed),
        "cursorsNotFound": int64_array(not_found),
        "cursorsAlive": Vec::<Bson>::new(),
        "cursorsUnknown": Vec::<Bson>::new(),
        "ok": 1.0,
    })
}

fn cursor_not_found(cursor_id: i64) -> Document {
    CommandError::new(
        43,
        "CursorNotFound",
        format!("cursor id {cursor_id} not found"),
    )
    .into_reply()
}

fn int64_array(ids: Vec<i64>) -> Vec<Bson> {
    ids.into_iter().map(Bson::Int64).collect()
}

/// The oplog position (the `clusterTime`, as a RecordId) a resume token starts
/// with, or -1 when it can't be read -- an unreadable token must never look
/// newer than a real one.
fn token_position(tok: &Bson) -> i64 {
    tok.as_document()
        .and_then(secantus_core::resume_token::leading_time)
        .map_or(-1, crate::storage::ts_position)
}

/// The `postBatchResumeToken` for a tailable batch: the `_id` (resume token) of
/// the last event in the batch. `None` for an empty batch: the token is then
/// the one remembered, or a high-water mark newer than it.
fn post_batch_resume_token(batch: &[Vec<u8>]) -> Option<Bson> {
    let last = batch.last()?;
    let doc = secantus_core::bsondoc::from_bytes(last.as_slice()).ok()?;
    doc.get("_id").cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch;
    use std::sync::{Arc, Mutex as StdMutex};

    /// Each batch counts as far as its last document, the last to the end
    /// of the read (RM-708: ten documents, two of them filtered out after
    /// the last match, read four at a time).
    #[test]
    fn a_batch_examines_as_far_as_it_went() {
        let mut e = BatchExamined {
            marks: (1..=8).map(|d| (0, d)).collect(),
            all: (0, 10),
            returned: 4,
            plan_summary: None,
            command: Document::new(),
        };
        assert_eq!(e.batch(0, false), (0, 0));
        assert_eq!(e.batch(4, true), (0, 6));
        e.returned = 0;
        assert_eq!(e.batch(4, false), (0, 4));
    }

    fn enc(d: &Document) -> Vec<u8> {
        let mut v = Vec::new();
        d.to_writer(&mut v).unwrap();
        v
    }

    fn manual_clock() -> (Arc<StdMutex<f64>>, Box<dyn Fn() -> f64 + Send + Sync>) {
        let t = Arc::new(StdMutex::new(0.0));
        let t2 = t.clone();
        (
            t,
            Box::new(move || *t2.lock().unwrap_or_else(|e| e.into_inner())),
        )
    }

    /// A cursor's listing counts every batch it returns and keeps the
    /// command that opened it, not a later one (RM-216).
    #[test]
    fn listing_counts_batches_and_keeps_the_opener() {
        let reg = CursorRegistry::new();
        let docs: Vec<Vec<u8>> = (0..5).map(|i| enc(&doc! {"_id": i})).collect();
        let id = reg.register("t.c", docs).unwrap();
        reg.note_returned(id, 2, Some((doc! {"find": "c"}, None)));
        reg.note_returned(id, 3, Some((doc! {"find": "other"}, None)));
        let listing = reg.listing(id).unwrap();
        assert_eq!((listing.docs_returned, listing.batches_returned), (5, 2));
        assert_eq!(listing.origin, Some(doc! {"find": "c"}));
        assert!(listing.created <= listing.last_access);
    }

    #[test]
    fn register_and_drain_in_batches() {
        let reg = CursorRegistry::new();
        let docs: Vec<Vec<u8>> = (0..5).map(|i| enc(&doc! {"_id": i})).collect();
        let id = reg.register("t.c", docs).unwrap();
        assert_eq!(reg.len(), 1);
        let (b1, ex1) = reg.next_batch(id, 2, usize::MAX).unwrap();
        assert_eq!(b1.len(), 2);
        assert!(!ex1);
        let (b2, ex2) = reg.next_batch(id, 2, usize::MAX).unwrap();
        assert_eq!(b2.len(), 2);
        assert!(!ex2);
        let (b3, ex3) = reg.next_batch(id, 2, usize::MAX).unwrap();
        assert_eq!(b3.len(), 1);
        assert!(ex3, "exhausted on the final partial batch");
        // Exhausted non-tailable cursor is gone.
        assert_eq!(reg.len(), 0);
        assert_eq!(
            reg.next_batch(id, 2, usize::MAX),
            Err(CursorError::NotFound(id))
        );
    }

    #[test]
    fn batch_size_zero_drains_all() {
        let reg = CursorRegistry::new();
        let docs: Vec<Vec<u8>> = (0..3).map(|i| enc(&doc! {"_id": i})).collect();
        let id = reg.register("t.c", docs).unwrap();
        let (b, ex) = reg.next_batch(id, 0, usize::MAX).unwrap();
        assert_eq!(b.len(), 3);
        assert!(ex);
    }

    #[test]
    fn byte_budget_caps_a_batch_but_always_makes_progress() {
        let reg = CursorRegistry::new();
        let docs: Vec<Vec<u8>> = (0..4)
            .map(|i| enc(&doc! {"_id": i, "pad": "x".repeat(100)}))
            .collect();
        let per_doc = docs[0].len();
        let id = reg.register("t.c", docs).unwrap();
        // Budget for two docs: the drain stops before the third.
        let (b1, ex1) = reg.next_batch(id, 0, per_doc * 2).unwrap();
        assert_eq!(b1.len(), 2);
        assert!(!ex1);
        // A budget smaller than one document still yields one doc (progress).
        let (b2, ex2) = reg.next_batch(id, 0, 1).unwrap();
        assert_eq!(b2.len(), 1);
        assert!(!ex2);
        // Explicit count limit still byte-capped.
        let (b3, ex3) = reg.next_batch(id, 5, per_doc).unwrap();
        assert_eq!(b3.len(), 1);
        assert!(ex3);
    }

    #[test]
    fn kill_reports_killed_and_not_found() {
        let reg = CursorRegistry::new();
        let id = reg.register("t.c", vec![enc(&doc! {"_id": 1})]).unwrap();
        let (killed, not_found) = reg.kill(&[id, 999]);
        assert_eq!(killed, vec![id]);
        assert_eq!(not_found, vec![999]);
    }

    #[test]
    fn ids_are_positive_and_odd_for_regular() {
        let reg = CursorRegistry::new();
        for _ in 0..50 {
            let id = reg.register("t.c", vec![]).unwrap();
            assert!(id > 0);
            assert_eq!(id & 1, 1, "regular ids are odd");
        }
    }

    #[test]
    fn tailable_ids_above_2_pow_32_and_persist_on_empty() {
        struct Noop;
        impl CursorProducer for Noop {
            fn produce(&mut self, _want: usize) -> Vec<Vec<u8>> {
                vec![]
            }
            fn position(&self) -> i64 {
                0
            }
            fn invalidated(&self) -> bool {
                false
            }
        }
        let reg = CursorRegistry::new();
        let id = reg
            .register_tailable("t.c", Box::new(Noop), TailableOptions::default())
            .unwrap();
        assert!(id > (1i64 << 32));
        // Draining a tailable cursor never exhausts/removes it.
        let (b, ex) = reg.next_batch(id, 10, usize::MAX).unwrap();
        assert!(b.is_empty());
        assert!(!ex);
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn tailable_next_batch_polls_producer_and_advances() {
        // A producer that yields two events on the first poll (advancing to
        // seq 5, then flags invalidated), then nothing.
        struct Two {
            calls: u32,
        }
        impl CursorProducer for Two {
            fn produce(&mut self, _want: usize) -> Vec<Vec<u8>> {
                self.calls += 1;
                if self.calls == 1 {
                    vec![enc(&doc! {"_id": "a", "operationType": "insert"})]
                } else {
                    vec![]
                }
            }
            fn position(&self) -> i64 {
                if self.calls >= 1 {
                    5
                } else {
                    0
                }
            }
            fn invalidated(&self) -> bool {
                false
            }
        }
        let reg = CursorRegistry::new();
        let id = reg
            .register_tailable(
                "d.c",
                Box::new(Two { calls: 0 }),
                TailableOptions::default(),
            )
            .unwrap();
        // First poll produces the event; position advances; cursor stays open.
        let (batch, pos, closed, _fatal) = reg.tailable_next_batch(id, 10).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(pos, 5);
        assert!(!closed);
        // Second poll: nothing new, cursor persists (not exhausted).
        let (batch2, _pos2, closed2, _f2) = reg.tailable_next_batch(id, 10).unwrap();
        assert!(batch2.is_empty());
        assert!(!closed2);
        assert_eq!(reg.len(), 1);
    }

    /// A read of the oplog can be long: every other cursor's operations go on
    /// meanwhile, and the cursor itself is refused to a second `getMore`.
    #[test]
    fn a_producer_reads_outside_the_registrys_lock() {
        struct Slow {
            reading: std::sync::mpsc::Sender<()>,
            go: std::sync::mpsc::Receiver<()>,
        }
        impl CursorProducer for Slow {
            fn produce(&mut self, _want: usize) -> Vec<Vec<u8>> {
                self.reading.send(()).unwrap();
                self.go.recv_timeout(Duration::from_secs(20)).unwrap();
                vec![enc(&doc! {"_id": 1})]
            }
            fn position(&self) -> i64 {
                0
            }
            fn invalidated(&self) -> bool {
                false
            }
        }
        let (reading, is_reading) = std::sync::mpsc::channel();
        let (go_on, go) = std::sync::mpsc::channel();
        let reg = Arc::new(CursorRegistry::new());
        let slow = Box::new(Slow { reading, go });
        let id = reg
            .register_tailable("d.c", slow, TailableOptions::default())
            .unwrap();
        let other = reg.register("d.o", vec![enc(&doc! {"_id": 1})]).unwrap();
        let reader = reg.clone();
        let read = std::thread::spawn(move || {
            let _claim = reader.claim(id).unwrap();
            reader.tailable_next_batch(id, 10).unwrap().0.len()
        });
        is_reading.recv().unwrap();
        assert_eq!(reg.next_batch(other, 1, usize::MAX).unwrap().0.len(), 1);
        assert!(matches!(reg.claim(id), Err(CursorError::InUse(_))));
        go_on.send(()).unwrap();
        assert_eq!(read.join().unwrap(), 1);
        assert!(reg.claim(id).is_ok());
    }

    #[test]
    fn tailable_closes_after_invalidation_drains() {
        // Producer flags invalidated immediately, yielding one final event.
        struct Inv;
        impl CursorProducer for Inv {
            fn produce(&mut self, _want: usize) -> Vec<Vec<u8>> {
                vec![enc(&doc! {"_id": "x", "operationType": "invalidate"})]
            }
            fn position(&self) -> i64 {
                9
            }
            fn invalidated(&self) -> bool {
                true
            }
        }
        let reg = CursorRegistry::new();
        let id = reg
            .register_tailable("d.c", Box::new(Inv), TailableOptions::default())
            .unwrap();
        // The invalidate event is delivered; buffer now empty + invalidated =>
        // the cursor closes (id 0) and is removed.
        let (batch, _pos, closed, _fatal) = reg.tailable_next_batch(id, 10).unwrap();
        assert_eq!(batch.len(), 1);
        assert!(closed);
        assert_eq!(reg.len(), 0);
    }

    #[test]
    fn idle_cursors_pruned_after_ttl() {
        let (clock, f) = manual_clock();
        let reg = CursorRegistry::with_clock(f, 100.0);
        let id = reg.register("t.c", vec![enc(&doc! {"_id": 1})]).unwrap();
        // Advance past the TTL; the next operation prunes it.
        *clock.lock().unwrap_or_else(|e| e.into_inner()) = 1000.0;
        assert_eq!(reg.len(), 0);
        assert_eq!(
            reg.next_batch(id, 1, usize::MAX),
            Err(CursorError::NotFound(id))
        );
    }

    fn ctx_with_cursors(reg: Arc<CursorRegistry>) -> CommandContext {
        CommandContext::new(1).with_cursors(reg)
    }

    #[test]
    fn get_more_command_drains_and_signals_exhaustion() {
        let reg = Arc::new(CursorRegistry::new());
        let docs: Vec<Vec<u8>> = (0..3).map(|i| enc(&doc! {"_id": i})).collect();
        let id = reg.register("t.c", docs).unwrap();
        let mut c = ctx_with_cursors(reg);
        c.db_name = "t".into();

        // Non-tailable getMore hands the batch to the server via
        // `ctx.pending_batch` (pre-encoded blobs, spliced onto the wire) rather
        // than an owned `nextBatch` array in the reply; the reply carries only
        // the cursor envelope (`id` / `ns`).
        let reply = dispatch(
            &doc! {"getMore": id, "collection": "c", "batchSize": 2},
            &mut c,
        );
        let cur = reply.get_document("cursor").unwrap();
        assert!(
            !cur.contains_key("nextBatch"),
            "batch goes to pending_batch"
        );
        let pending = c
            .pending_batch
            .as_ref()
            .expect("getMore sets pending_batch");
        assert_eq!(pending.batch_field, "nextBatch");
        assert_eq!(pending.batch.len(), 2);
        assert_eq!(
            cur.get_i64("id").unwrap(),
            id,
            "more to come ⇒ id preserved"
        );
        assert_eq!(cur.get_str("ns").unwrap(), "t.c");

        let reply = dispatch(
            &doc! {"getMore": id, "collection": "c", "batchSize": 2},
            &mut c,
        );
        let cur = reply.get_document("cursor").unwrap();
        assert_eq!(c.pending_batch.as_ref().unwrap().batch.len(), 1);
        assert_eq!(cur.get_i64("id").unwrap(), 0, "exhausted ⇒ id 0");
    }

    #[test]
    fn a_cursor_keeps_its_openers_write_concern() {
        // mongod's `ClientCursor` keeps its opener's write concern, which
        // its `getMore`s run under; a deferred cursor's pipeline, run by its
        // first `getMore`, reads on under the client's id with the client's
        // opener's (RM-489).
        let reg = CursorRegistry::new();
        let concerned = with_opener(None, Vec::new(), true, || {
            reg.register("db.c", vec![b"x".to_vec(), b"y".to_vec()])
                .unwrap()
        });
        let plain = with_owner(None, || {
            reg.register("db.c", vec![b"x".to_vec(), b"y".to_vec()])
                .unwrap()
        });
        assert!(reg.info(concerned).unwrap().write_concern);
        assert!(!reg.info(plain).unwrap().write_concern);
        assert!(reg.adopt(plain, concerned));
        assert!(reg.info(concerned).unwrap().write_concern);
    }

    #[test]
    fn get_more_unknown_cursor_is_cursor_not_found() {
        let reg = Arc::new(CursorRegistry::new());
        let mut c = ctx_with_cursors(reg);
        let reply = dispatch(&doc! {"getMore": 12345_i64, "collection": "c"}, &mut c);
        assert_eq!(reply.get_i32("code").unwrap(), 43);
        assert_eq!(reply.get_str("codeName").unwrap(), "CursorNotFound");
    }

    #[test]
    fn get_more_for_another_namespace_is_refused_by_name() {
        let reg = Arc::new(CursorRegistry::new());
        let id = reg.register("t.c", vec![enc(&doc! {"_id": 1})]).unwrap();
        let mut c = ctx_with_cursors(reg);
        c.db_name = "t".into();
        let reply = dispatch(&doc! {"getMore": id, "collection": "other"}, &mut c);
        assert_eq!(reply.get_i32("code").unwrap(), 13);
        assert_eq!(
            reply.get_str("errmsg").unwrap(),
            "Requested getMore on namespace 't.other', but cursor belongs to a different \
             namespace t.c"
        );
        // And the cursor is still there for its own namespace.
        let reply = dispatch(&doc! {"getMore": id, "collection": "c"}, &mut c);
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0);
    }

    #[test]
    fn kill_namespace_drops_matching_cursors() {
        // kill_namespace removes only cursors on the exact ns; a later getMore on
        // a killed cursor is CursorNotFound (43). Guards the drop/rename → getMore
        // path the mongo-c-driver error_document/getmore test exercises.
        let reg = Arc::new(CursorRegistry::new());
        let a = reg
            .register("t.c", vec![enc(&doc! {"_id": 1}), enc(&doc! {"_id": 2})])
            .unwrap();
        let b = reg
            .register("t.other", vec![enc(&doc! {"_id": 1})])
            .unwrap();
        assert_eq!(reg.kill_namespace("t.c", "collection dropped. UUID x"), 1);
        let mut c = ctx_with_cursors(reg);
        c.db_name = "t".into();
        // The dropped-ns cursor says why it ended, once, and is then gone.
        let reply = dispatch(&doc! {"getMore": a, "collection": "c"}, &mut c);
        assert_eq!(reply.get_i32("code").unwrap(), 175);
        assert_eq!(
            reply.get_str("errmsg").unwrap(),
            "collection dropped. UUID x"
        );
        let reply = dispatch(&doc! {"getMore": a, "collection": "c"}, &mut c);
        assert_eq!(reply.get_i32("code").unwrap(), 43);
        // The other-ns cursor survives.
        let reply = dispatch(&doc! {"getMore": b, "collection": "other"}, &mut c);
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0);
    }

    #[test]
    fn kill_cursors_command() {
        let reg = Arc::new(CursorRegistry::new());
        let id = reg.register("t.c", vec![enc(&doc! {"_id": 1})]).unwrap();
        let mut c = ctx_with_cursors(reg.clone());
        let reply = dispatch(&doc! {"killCursors": "c", "cursors": [id, 42_i64]}, &mut c);
        assert_eq!(
            reply.get_array("cursorsKilled").unwrap(),
            &vec![Bson::Int64(id)]
        );
        assert_eq!(
            reply.get_array("cursorsNotFound").unwrap(),
            &vec![Bson::Int64(42)]
        );
        assert_eq!(reg.len(), 0);
    }
}

#[cfg(test)]
mod drop_tombstone_tests {
    use super::*;

    struct Noop;
    impl CursorProducer for Noop {
        fn produce(&mut self, _want: usize) -> Vec<Vec<u8>> {
            vec![]
        }
        fn position(&self) -> i64 {
            0
        }
        fn invalidated(&self) -> bool {
            false
        }
    }

    fn tailable(reg: &CursorRegistry, ns: &str, change_stream: bool) -> i64 {
        reg.register_tailable(
            ns,
            Box::new(Noop),
            TailableOptions {
                change_stream,
                ..Default::default()
            },
        )
        .unwrap()
    }

    /// A plain tail is tombstoned, not removed: the next getMore has to be able
    /// to say *why* the tail ended. mongo-php-driver's
    /// `cursor-tailable_error-001` asserts on "collection dropped", which a
    /// bare CursorNotFound cannot convey.
    #[test]
    fn a_dropped_collection_tombstones_a_plain_tailable_cursor() {
        let reg = CursorRegistry::new();
        let cid = tailable(&reg, "t.c", false);
        assert_eq!(reg.kill_namespace("t.c", "gone"), 1);
        assert!(
            reg.was_dropped(cid).is_some(),
            "the entry must survive, flagged dropped"
        );
        assert!(reg.info(cid).is_ok(), "tombstoned, not removed");
    }

    /// A non-tailable cursor is tombstoned too: mongod answers its next
    /// getMore 175 with the reason, not CursorNotFound.
    #[test]
    fn a_dropped_collection_tombstones_a_non_tailable_cursor() {
        let reg = CursorRegistry::new();
        let cid = reg.register("t.c", vec![vec![1, 2, 3]]).unwrap();
        assert_eq!(reg.kill_namespace("t.c", "gone"), 1);
        assert_eq!(reg.was_dropped(cid).as_deref(), Some("gone"));
    }

    /// Change streams are left alone: they signal a drop through their own
    /// final `invalidate` event, and a tombstone would replace that event with
    /// an error.
    #[test]
    fn a_dropped_collection_leaves_change_streams_alone() {
        let reg = CursorRegistry::new();
        let cid = tailable(&reg, "t.c", true);
        assert_eq!(
            reg.kill_namespace("t.c", "gone"),
            0,
            "change streams are not counted"
        );
        assert!(
            reg.was_dropped(cid).is_none(),
            "no tombstone on a change stream"
        );
        assert!(reg.info(cid).is_ok(), "and it stays alive");
    }

    /// Only the dropped namespace is affected.
    #[test]
    fn other_namespaces_are_untouched() {
        let reg = CursorRegistry::new();
        let other = tailable(&reg, "t.other", false);
        assert_eq!(reg.kill_namespace("t.c", "gone"), 0);
        assert!(reg.was_dropped(other).is_none());
    }
}

#[cfg(test)]
mod exhaustion_parity_tests {
    use super::*;

    fn blobs(n: usize) -> Vec<Vec<u8>> {
        (0..n).map(|i| vec![i as u8; 4]).collect()
    }

    fn reg() -> CursorRegistry {
        CursorRegistry::new()
    }

    /// A batch that exactly fills the request proves nothing about what follows,
    /// so mongod keeps the cursor open for one more empty getMore.
    #[test]
    fn exact_fill_keeps_an_unbounded_cursor_open() {
        let r = reg();
        let id = r.register("db.c", blobs(4)).unwrap();
        let (b1, done1) = r.next_batch(id, 2, usize::MAX).unwrap();
        assert_eq!((b1.len(), done1), (2, false));
        let (b2, done2) = r.next_batch(id, 2, usize::MAX).unwrap();
        assert_eq!((b2.len(), done2), (2, false), "exact fill must not close");
        let (b3, done3) = r.next_batch(id, 2, usize::MAX).unwrap();
        assert_eq!((b3.len(), done3), (0, true), "trailing empty batch closes");
    }

    /// A short batch tells the client it is finished, so no extra round trip.
    #[test]
    fn short_batch_closes_immediately() {
        let r = reg();
        let id = r.register("db.c", blobs(3)).unwrap();
        assert!(!r.next_batch(id, 2, usize::MAX).unwrap().1);
        let (b2, done2) = r.next_batch(id, 2, usize::MAX).unwrap();
        assert_eq!((b2.len(), done2), (1, true));
    }

    /// `limit` / `singleBatch` / catalog enumerations make the size knowable.
    #[test]
    fn bounded_cursor_closes_on_exact_fill() {
        let r = reg();
        let id = r.register_bounded("db.c", blobs(4), true).unwrap();
        assert!(!r.next_batch(id, 2, usize::MAX).unwrap().1);
        let (b2, done2) = r.next_batch(id, 2, usize::MAX).unwrap();
        assert_eq!((b2.len(), done2), (2, true), "bounded must close on drain");
    }

    /// A non-positive batchSize means "server default" -- no size was asked
    /// for, so mongod drains AND closes.
    #[test]
    fn unspecified_batch_size_drains_and_closes() {
        let r = reg();
        let id = r.register("db.c", blobs(3)).unwrap();
        let (batch, done) = r.next_batch(id, 0, usize::MAX).unwrap();
        assert_eq!((batch.len(), done), (3, true));
    }
}

#[cfg(test)]
mod tick_tail_tests {
    use super::{TailStage, TickTail};

    #[test]
    fn a_skip_pulls_what_it_drops_and_a_limit_stops_asking() {
        // `[{$group}, {$skip: 7}]` of 300 groups, one batch: the `$skip`
        // is asked 294 times, the group 301.
        let mut t = TickTail {
            stages: vec![TailStage::Skip(7)],
            left: 300,
            pulled: 0,
            each: Vec::new(),
        };
        assert_eq!(t.batch(None), (294 + 301, 293));
        // `[{$group}, {$limit: 2}]` of 3 groups: the limit is asked 3
        // times and asks the group twice.
        let mut t = TickTail {
            stages: vec![TailStage::Limit(2)],
            left: 3,
            pulled: 0,
            each: Vec::new(),
        };
        assert_eq!(t.batch(None), (5, 2));
        // Batches go on where the last stopped.
        let mut t = TickTail {
            stages: vec![TailStage::Limit(5)],
            left: 10,
            pulled: 0,
            each: Vec::new(),
        };
        assert_eq!(t.batch(Some(3)), (6, 3));
        assert_eq!(t.batch(None), (5, 2));
    }

    #[test]
    fn a_match_pulls_until_one_passes() {
        // `[{$group}, {$match}]` of 4 groups, the second and fourth
        // passing: the `$match` is asked 3 times (twice to pass one on,
        // once for the end) and asks the group 5 times.
        let mut t = TickTail {
            stages: vec![TailStage::Many {
                each: 0,
                pending: 0,
                keeps: false,
            }],
            left: 4,
            pulled: 0,
            each: vec![([0, 1, 0, 1].into(), 0)],
        };
        assert_eq!(t.batch(None), (3 + 5, 2));
    }

    #[test]
    fn an_unwind_pulls_once_its_array_is_passed_on() {
        // Three groups of arrays of 2, 0 and 3: 5 documents and the end ask
        // the `$unwind` 6 times, and it asks the group 4; a batch that ends
        // inside an array goes on with it.
        let mut t = TickTail {
            stages: vec![TailStage::Many {
                each: 0,
                pending: 0,
                keeps: false,
            }],
            left: 3,
            pulled: 0,
            each: vec![([2, 0, 3].into(), 0)],
        };
        assert_eq!(t.batch(Some(3)), (3 + 3, 3));
        assert_eq!(t.batch(None), (3 + 1, 2));
    }
}
