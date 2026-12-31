//! Reads at a point in time.
//!
//! A `readConcern: {level: "snapshot"}` read outside a transaction, with or
//! without `atClusterTime`, and the `getMore`s of the cursor it opens read at
//! one timestamp (RM-210); a `"majority"` one reads at the majority-commit
//! point, and its `getMore`s at wherever that point has moved to. mongod reads
//! both from WiredTiger's history; so does this server, on a store that keeps
//! one (its data tables are not logged, see `Storage::snapshot_clock`).
//!
//! The majority-commit point is the durable one on a set of one member: what
//! a client reads at it, a crash does not take back. A read that asks for a
//! time after it waits for it, and a `"linearizable"` read answers once it
//! has passed everything the read saw.

use std::cell::Cell;
use std::time::Duration;

use bson::{doc, Bson, Document};

use crate::storage::Storage;
use crate::{CommandContext, CommandError};

/// Where a command reads, and the `getMore`s of a cursor it opens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ReadPoint {
    /// A snapshot read's timestamp, kept for the cursor's life.
    At(bson::Timestamp),
    /// The majority-commit point, wherever it is when each batch is read.
    Majority,
    /// The latest data, answered once it is majority-committed.
    Linearizable,
}

/// Where a command reads: its point, and the timestamp of it to read
/// WiredTiger's history at, unless it reads the latest data.
type Chosen = Option<(ReadPoint, Option<bson::Timestamp>)>;

thread_local! {
    /// Where the command running on this thread reads, with the timestamp of
    /// it when it reads at one.
    static READ_AT: Cell<Chosen> = const { Cell::new(None) };
}

/// Where the command running on this thread reads, if not simply the latest
/// data: what a cursor it opens keeps for its `getMore`s.
pub(crate) fn current() -> Option<ReadPoint> {
    READ_AT.with(|c| c.get()).map(|(point, _)| point)
}

/// The newest oplog position the command running on this thread sees.
pub(crate) fn tail_seq(storage: &dyn Storage) -> i64 {
    match READ_AT.with(|c| c.get()) {
        Some((ReadPoint::Majority, Some(at))) => crate::storage::ts_position(at),
        _ => storage.oplog_tail_seq(),
    }
}

/// The thread reads at `point` until this drops.
struct Entered(Chosen);

impl Entered {
    fn at(point: ReadPoint, at: Option<bson::Timestamp>) -> Self {
        Entered(READ_AT.with(|c| c.replace(Some((point, at)))))
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        READ_AT.with(|c| c.set(self.0));
    }
}

/// The snapshot read concern of a command outside a transaction, if it has
/// one.
pub(crate) fn snapshot_concern(doc: &Document) -> Option<&Document> {
    if doc.get("autocommit") == Some(&Bson::Boolean(false)) {
        return None;
    }
    let rc = doc.get_document("readConcern").ok()?;
    (rc.get_str("level").ok() == Some("snapshot")).then_some(rc)
}

/// Whether `doc` is an `aggregate` of a change stream, which reads the oplog
/// up to the majority-commit point by itself.
fn is_change_stream(doc: &Document) -> bool {
    doc.get_array("pipeline")
        .ok()
        .and_then(|p| p.first())
        .and_then(Bson::as_document)
        .is_some_and(|stage| stage.contains_key("$changeStream"))
}

/// Where the read `doc` reads by its read concern, `None` for the latest
/// data. `Some(At(0))` stands for a snapshot whose time is not chosen yet.
///
/// The default read concern (`setDefaultRWConcern`) is that of a command
/// that gives none; one that gives any part of a read concern and no level
/// reads at `local` (measured 8.2.11). A transaction's statements read at
/// its snapshot, whatever its read concern: its commit is what waits.
fn concern_of(doc: &Document, name: &str, ctx: &CommandContext) -> Option<ReadPoint> {
    if !matches!(
        name,
        "find" | "aggregate" | "distinct" | "count" | "explain"
    ) || ctx.replica_set_name.is_none()
        || doc.contains_key("autocommit")
    {
        return None;
    }
    let given = doc
        .get_document("readConcern")
        .ok()
        .filter(|rc| !rc.is_empty());
    let default;
    let level = match given {
        Some(rc) => rc.get_str("level").ok()?,
        None if name == "explain" => return None,
        None => {
            default = crate::rwconcern::default_read_level(ctx)?;
            default.as_str()
        }
    };
    match level {
        "majority" => Some(ReadPoint::Majority),
        "linearizable" => Some(ReadPoint::Linearizable),
        "snapshot" if name != "count" => Some(ReadPoint::At(bson::Timestamp {
            time: 0,
            increment: 0,
        })),
        _ => None,
    }
}

/// Where the cursor a `getMore` names reads.
fn cursor_point(doc: &Document, ctx: &CommandContext) -> Option<ReadPoint> {
    let id = doc.get("getMore").and_then(crate::util::as_i64)?;
    ctx.cursors.as_ref()?.read_point(id)
}

/// Whether `count` is answered from the collection's kept size, which is of
/// the latest data whatever the read concern (measured 8.2.11: a majority
/// `count` with no query and no hint counts a write that is not committed).
fn counts_kept_size(doc: &Document, ctx: &CommandContext) -> bool {
    let coll = doc.get_str("count").unwrap_or("");
    doc.get_document("query").map_or(true, Document::is_empty)
        && matches!(doc.get("hint"), None | Some(Bson::Null))
        && !ctx
            .storage
            .as_ref()
            .is_some_and(|s| crate::views::is_view(s.as_ref(), &ctx.db_name, coll))
}

/// Wait for the majority-commit point to reach the time `doc`'s read concern
/// names, before the command takes a lock or a ticket: a majority or
/// snapshot read's `afterClusterTime`, a snapshot's `atClusterTime`. The wait
/// is for the journal flusher's next round (100 ms at most), as mongod's is.
pub(crate) fn await_read_concern(
    doc: &Document,
    name: &str,
    ctx: &CommandContext,
) -> Result<(), CommandError> {
    if !matches!(
        concern_of(doc, name, ctx),
        Some(ReadPoint::Majority | ReadPoint::At(_))
    ) {
        return Ok(());
    }
    let Ok(rc) = doc.get_document("readConcern") else {
        return Ok(());
    };
    let Some(storage) = ctx.storage.as_deref() else {
        return Ok(());
    };
    for field in ["afterClusterTime", "atClusterTime"] {
        if let Some(Bson::Timestamp(at)) = rc.get(field) {
            await_majority(storage, *at).map_err(|e| {
                let relevant = position_ts(storage.majority_tail_seq());
                CommandError::new(
                    e.code,
                    e.code_name.clone(),
                    format!(
                        "Error waiting for snapshot not less than {{ ts: Timestamp({}, {}), t: \
                         -1 }}, current relevant optime is {{ ts: Timestamp({}, {}), t: {} }}. \
                         :: caused by :: {}",
                        at.time,
                        at.increment,
                        relevant.time,
                        relevant.increment,
                        storage.current_term(),
                        e.errmsg
                    ),
                )
            })?;
        }
    }
    Ok(())
}

fn position_ts(seq: i64) -> bson::Timestamp {
    crate::storage::position_ts(seq.max(0))
}

/// Wait for the majority-commit point to reach `at`, or for `killOp` or
/// `maxTimeMS` to end the wait.
fn await_majority(storage: &dyn Storage, at: bson::Timestamp) -> Result<(), CommandError> {
    loop {
        // Short waits: a kill or a spent budget is seen between them.
        if storage
            .wait_for_majority(at, Duration::from_millis(10))
            .map_err(crate::util::command_error)?
        {
            return Ok(());
        }
        interrupted()?;
    }
}

fn interrupted() -> Result<(), CommandError> {
    if crate::ops::current_killed() {
        return Err(crate::ops::kill_error());
    }
    secantus_core::deadline::check_now()
        .map_err(|_| CommandError::new(50, "MaxTimeMSExpired", "operation exceeded time limit"))
}

/// Where `doc` reads. A snapshot read's time is its `atClusterTime`, else
/// the majority-commit point; a `getMore` reads where its cursor does.
///
/// An `atClusterTime` waits until every write at or below it has committed,
/// so a read at a time answers the same however often it is made.
fn read_point(doc: &Document, name: &str, ctx: &CommandContext) -> Result<Chosen, CommandError> {
    let point = if name == "getMore" {
        match cursor_point(doc, ctx) {
            Some(ReadPoint::At(at)) => return Ok(Some((ReadPoint::At(at), Some(at)))),
            // A tail waits for data between its reads, each of which is at
            // the point ([`at_majority`]).
            Some(ReadPoint::Majority) if tails(doc, ctx) => return Ok(None),
            point => point,
        }
    } else {
        concern_of(doc, name, ctx)
    };
    let (Some(point), Some(storage)) = (point, ctx.storage.as_deref()) else {
        return Ok(None);
    };
    let clock = storage.snapshot_clock();
    match point {
        ReadPoint::Linearizable => Ok(Some((point, None))),
        ReadPoint::Majority => {
            if (name == "aggregate" && is_change_stream(doc))
                || (name == "count" && counts_kept_size(doc, ctx))
            {
                return Ok(None);
            }
            let at = storage
                .majority_point()
                .map_err(crate::util::command_error)?;
            // With no history to read, the answer waits instead (`settle`).
            Ok(at.map(|at| (point, clock.map(|_| at))))
        }
        ReadPoint::At(_) => {
            let Some((committed, _)) = clock else {
                return Ok(None);
            };
            let at = match snapshot_concern(doc).and_then(|rc| rc.get("atClusterTime")) {
                Some(Bson::Timestamp(at)) => {
                    // Past the wait before the locks already, but on a store
                    // that keeps no majority-commit point.
                    crate::lock_manager::without_ticket(|| {
                        while storage.snapshot_clock().is_some_and(|(c, _)| c < *at) {
                            interrupted()?;
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Ok::<(), CommandError>(())
                    })?;
                    *at
                }
                _ => storage
                    .majority_point()
                    .map_err(crate::util::command_error)?
                    .unwrap_or(committed),
            };
            Ok(Some((ReadPoint::At(at), Some(at))))
        }
    }
}

fn tails(doc: &Document, ctx: &CommandContext) -> bool {
    doc.get("getMore")
        .and_then(crate::util::as_i64)
        .is_some_and(|id| ctx.cursors.as_ref().is_some_and(|c| c.is_tailable(id)))
}

/// Run `f` -- one read of a tailing majority cursor -- at the
/// majority-commit point.
pub(crate) fn at_majority<T>(
    storage: &dyn Storage,
    f: impl FnOnce() -> T,
) -> Result<T, CommandError> {
    let at = storage
        .majority_point()
        .map_err(crate::util::command_error)?
        .filter(|_| storage.snapshot_clock().is_some());
    let _entered = Entered::at(ReadPoint::Majority, at);
    match at {
        Some(at) => run_at(storage, at, f),
        None => Ok(f()),
    }
}

fn run_at<T>(
    storage: &dyn Storage,
    at: bson::Timestamp,
    f: impl FnOnce() -> T,
) -> Result<T, CommandError> {
    let mut f = Some(f);
    let mut out = None;
    storage
        .read_at(at, &mut || {
            if let Some(f) = f.take() {
                out = Some(f());
            }
        })
        .map_err(crate::util::command_error)?;
    out.ok_or_else(|| CommandError::new(1, "InternalError", "snapshot read did not run"))
}

/// Run `f` -- a command's handler -- where `doc` reads. A snapshot read's
/// timestamp comes back beside the result, unless the reply should not
/// report it: mongod's `find` of a namespace that was neither a collection
/// nor a view at that time reads nothing, and says nothing of when (measured
/// 8.2.11, 2026-10-25; `aggregate` and `distinct` still report it).
pub(crate) fn run<T>(
    doc: &Document,
    name: &str,
    ctx: &mut CommandContext,
    f: impl FnOnce(&mut CommandContext) -> Result<T, CommandError>,
) -> (Result<T, CommandError>, Option<bson::Timestamp>) {
    let (point, at) = match read_point(doc, name, ctx) {
        Ok(Some(chosen)) => chosen,
        Ok(None) => return (f(ctx), None),
        Err(e) => return (Err(e), None),
    };
    let _entered = Entered::at(point, at);
    let (Some(storage), Some(at)) = (ctx.storage.clone(), at) else {
        return (f(ctx), None);
    };
    let snapshot = matches!(point, ReadPoint::At(_)) && name != "explain";
    let mut reported = snapshot;
    let ran = run_at(storage.as_ref(), at, || {
        let out = f(ctx);
        if let (true, "find", Ok(coll)) = (snapshot, name, doc.get_str("find")) {
            let db = ctx.db_name.clone();
            reported = storage.collection_exists(&db, coll).unwrap_or(true)
                || crate::views::is_view(storage.as_ref(), &db, coll);
        }
        out
    });
    (ran.and_then(|out| out), reported.then_some(at))
}

/// What a read owes before its reply is sent, known before it runs.
pub(crate) struct Owed {
    /// Linearizable: this many no-op entries, each waited for.
    noops: u32,
    /// Majority: the reply's `operationTime` is the last committed optime.
    committed_time: bool,
    /// Majority, on a store that keeps no history: the latest data was read,
    /// and all of it must be committed first.
    settles: bool,
}

pub(crate) fn owed(doc: &Document, name: &str, ctx: &CommandContext) -> Option<Owed> {
    let get_more = name == "getMore";
    let point = match name {
        "getMore" => cursor_point(doc, ctx),
        "aggregate" if is_change_stream(doc) && ctx.replica_set_name.is_some() => {
            Some(ReadPoint::Majority)
        }
        _ => concern_of(doc, name, ctx),
    }?;
    match point {
        ReadPoint::At(_) => None,
        ReadPoint::Linearizable => Some(Owed {
            // Measured 8.2.11: one for the command that opens the cursor,
            // two for each `getMore` of it.
            noops: if get_more { 2 } else { 1 },
            committed_time: false,
            settles: false,
        }),
        ReadPoint::Majority => Some(Owed {
            noops: 0,
            // A `$out` or `$merge` answers the time of its own write.
            committed_time: !crate::takes_default_write_concern(name, doc),
            settles: ctx
                .storage
                .as_ref()
                .is_some_and(|s| s.snapshot_clock().is_none())
                && !(name == "aggregate" && is_change_stream(doc)),
        }),
    }
}

/// Do what a read that succeeded owes, holding no lock: a linearizable
/// read's no-op entries, and the wait for the majority-commit point to pass
/// what it saw.
pub(crate) fn settle(
    owed: &Owed,
    reply: &mut Document,
    ctx: &CommandContext,
) -> Result<(), CommandError> {
    let Some(storage) = ctx.storage.as_deref() else {
        return Ok(());
    };
    for _ in 0..owed.noops {
        storage
            .append_oplog_note(doc! {"msg": "linearizable read"})
            .map_err(crate::util::command_error)?;
        let noop = i64::try_from(storage.latest_oplog_entry()).unwrap_or(i64::MAX);
        await_majority(storage, position_ts(noop))?;
    }
    if owed.settles {
        let seen = position_ts(i64::try_from(storage.latest_oplog_entry()).unwrap_or(i64::MAX));
        await_majority(storage, seen)?;
    }
    if owed.committed_time {
        // None on a standalone, whose replies have no such time.
        let tracked = storage
            .majority_point()
            .map_err(crate::util::command_error)?
            .is_some();
        let committed = storage.majority_tail_seq();
        if tracked && committed > 0 {
            reply.insert("operationTime", Bson::Timestamp(position_ts(committed)));
        }
    }
    Ok(())
}

/// Report the time a snapshot read read at, where mongod reports it: in the
/// cursor document of a cursor reply, else just before `ok`.
pub(crate) fn place_at_cluster_time(reply: &mut Document, ts: bson::Timestamp) {
    match reply.get_mut("cursor") {
        Some(Bson::Document(cur)) => {
            if !cur.contains_key("atClusterTime") {
                cur.insert("atClusterTime", Bson::Timestamp(ts));
            }
        }
        _ => {
            if !reply.contains_key("atClusterTime") {
                let mut out = Document::new();
                for (k, v) in std::mem::take(reply) {
                    if k == "ok" {
                        out.insert("atClusterTime", Bson::Timestamp(ts));
                    }
                    out.insert(k, v);
                }
                *reply = out;
            }
        }
    }
}

/// mongod's checks of an `atClusterTime`, in its order: a null one, one
/// later than any time this server has handed out, and one older than the
/// history kept (239). A store that keeps no history reads only the latest
/// data, and refuses one in the past by name rather than answer it as of
/// now.
pub(crate) fn check_at(rc: &Document, ctx: &CommandContext) -> Result<(), CommandError> {
    let Some(Bson::Timestamp(at)) = rc.get("atClusterTime") else {
        return Ok(());
    };
    if at.time == 0 {
        return Err(CommandError::new(
            72,
            "InvalidOptions",
            "atClusterTime cannot be a null timestamp",
        ));
    }
    let Some(storage) = ctx.storage.as_deref() else {
        return Ok(());
    };
    let current = storage.peek_cluster_time();
    if *at > current {
        return Err(CommandError::new(
            72,
            "InvalidOptions",
            format!(
                "readConcern atClusterTime value must not be greater than the current \
                 clusterTime. Requested clusterTime: {{ ts: Timestamp({}, {}) }}; current \
                 clusterTime: {{ ts: Timestamp({}, {}) }}",
                at.time, at.increment, current.time, current.increment
            ),
        ));
    }
    let too_old = || {
        CommandError::new(
            239,
            "SnapshotTooOld",
            format!(
                "Read timestamp Timestamp({}, {}) is older than the oldest available timestamp.",
                at.time, at.increment
            ),
        )
    };
    match storage.snapshot_clock() {
        Some((_, oldest)) => {
            if *at < oldest {
                return Err(too_old());
            }
        }
        None => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            if u64::from(at.time) + 300 < now {
                return Err(too_old());
            }
            if *at < current {
                return Err(CommandError::new(
                    246,
                    "SnapshotUnavailable",
                    format!(
                        "Cannot read at Timestamp({}, {}): this store's data tables are \
                         logged, and keep no history to read a past time from. A store \
                         secantusd-mdb creates keeps it.",
                        at.time, at.increment
                    ),
                ));
            }
        }
    }
    Ok(())
}
