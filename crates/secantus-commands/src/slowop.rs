//! Slow-operation logging: the server-wide threshold and the log line.
//!
//! mongod logs every operation that runs for `slowms` or longer (default 100)
//! as a `Slow query` line at severity `I`, whatever the profiling level. The
//! threshold and the sample rate are SERVER-WIDE -- `profile` sets them through
//! any database and every database reads them back (probed on 8.2.11) -- and
//! are not persisted across a restart.

use crate::util::ReplyOk;
use bson::{Bson, Document};

use crate::CommandContext;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::Duration;

/// mongod's default `slowms`.
pub const DEFAULT_SLOW_MS: i32 = 100;

/// The server-wide slow-operation settings, shared by every connection.
#[derive(Debug)]
pub struct SlowOpSettings {
    slow_ms: AtomicI32,
    sample_rate_bits: AtomicU64,
}

impl Default for SlowOpSettings {
    fn default() -> Self {
        SlowOpSettings {
            slow_ms: AtomicI32::new(DEFAULT_SLOW_MS),
            sample_rate_bits: AtomicU64::new(1.0_f64.to_bits()),
        }
    }
}

impl SlowOpSettings {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn slow_ms(&self) -> i32 {
        self.slow_ms.load(Ordering::Relaxed)
    }

    pub fn sample_rate(&self) -> f64 {
        f64::from_bits(self.sample_rate_bits.load(Ordering::Relaxed))
    }

    pub fn set(&self, slow_ms: i32, sample_rate: f64) {
        self.slow_ms.store(slow_ms, Ordering::Relaxed);
        self.sample_rate_bits
            .store(sample_rate.to_bits(), Ordering::Relaxed);
    }

    /// Whether an operation that ran for `worked` is to be logged. `sample` is
    /// a uniform draw from `[0, 1)`, taken by the caller so this stays pure.
    /// A negative `slowms` makes every operation slow (mongod 8.2.11 logs
    /// and profiles all of them).
    pub fn should_log(&self, worked: Duration, sample: f64) -> bool {
        if (worked.as_millis() as i128) < i128::from(self.slow_ms()) {
            return false;
        }
        sample < self.sample_rate()
    }
}

/// Where the statements of the running command log themselves: the server's
/// settings, its log and its locks. mongod logs each update and delete
/// statement on a `Slow query` line of its own, component `WRITE`, beside the
/// command's, a `$merge`'s writes included (measured 8.2.11, 2026-10-24).
struct Sink {
    settings: std::sync::Arc<SlowOpSettings>,
    /// The connection the command came in on: the lines' `ctx`.
    connection_id: i64,
    logs: Option<std::sync::Arc<crate::logbuf::LogBuffer>>,
    locks: Option<std::sync::Arc<crate::lock_manager::LockManager>>,
    /// The client's address and port: the lines' `remote`.
    remote: Option<String>,
    /// The server is a member of a replica set, whose lines print the
    /// operation's read concern.
    replicated: bool,
    /// The command's ingress admissions, which its statements' lines print.
    admission: std::sync::Arc<crate::admission::AdmissionContext>,
}

thread_local! {
    static SINK: std::cell::RefCell<Option<Sink>> = const { std::cell::RefCell::new(None) };
}

/// Makes the command's slow-operation sink current until dropped.
pub struct SinkScope(Option<Sink>);

/// Enter a command: its statements log through `ctx`'s settings.
pub fn enter(ctx: &CommandContext) -> SinkScope {
    let sink = ctx.slow_ops.as_ref().map(|settings| Sink {
        settings: settings.clone(),
        connection_id: ctx.connection_id,
        logs: ctx.logs.clone(),
        locks: ctx.locks.clone(),
        remote: crate::opdebug::remote(ctx),
        replicated: ctx.replica_set_name.is_some(),
        admission: ctx.ingress_admission.clone(),
    });
    SinkScope(SINK.with(|s| s.replace(sink)))
}

impl Drop for SinkScope {
    fn drop(&mut self) {
        let previous = self.0.take();
        SINK.with(|s| *s.borrow_mut() = previous);
    }
}

/// Whether a statement of the running command can be logged at all.
pub(crate) fn armed() -> bool {
    SINK.with(|s| s.borrow().is_some())
}

/// The running command's client address and port, for a statement's line.
pub(crate) fn remote() -> Option<String> {
    SINK.with(|s| s.borrow().as_ref().and_then(|s| s.remote.clone()))
}

/// Whether the running command's server is a member of a replica set.
pub(crate) fn replicated() -> bool {
    SINK.with(|s| s.borrow().as_ref().is_some_and(|s| s.replicated))
}

/// mongod's id for a `Slow query` line, whoever writes it.
pub const SLOW_QUERY_ID: i32 = 51803;

/// Log one statement of the running command that ran for `worked`, if that
/// is slow: a `Slow query` line under `component`, and the global IS mongod
/// takes for it (`lock_manager::log_lock`). `attr` is the line's attributes
/// before its durations. An index build's line is its build thread's.
pub(crate) fn statement(component: &'static str, attr: Document, worked: Duration) {
    if will_log(worked) {
        statement_line(component, attr, worked);
    }
}

/// Whether a statement of the running command that ran for `worked` is
/// logged, decided once (it samples): a caller that knows can skip working
/// out what the line would say.
pub(crate) fn will_log(worked: Duration) -> bool {
    SINK.with(|s| {
        s.borrow()
            .as_ref()
            .is_some_and(|sink| sink.settings.should_log(worked, rand::random::<f64>()))
    })
}

/// Log a statement [`will_log`] said is logged.
pub(crate) fn statement_line(component: &'static str, mut attr: Document, worked: Duration) {
    SINK.with(|s| {
        let sink = s.borrow();
        let Some(sink) = sink.as_ref() else {
            return;
        };
        // An index build's line is logged on its own thread: the global IS
        // taken for it is the server's (`serverStatus.locks`), not the
        // connection's.
        if let Some(lm) = &sink.locks {
            if component == "STORAGE" {
                crate::lock_manager::note_server_grant("Global", crate::lock_manager::Mode::Is);
            } else if !crate::lock_manager::in_transaction_command() {
                // A transaction's statement line reads no storage
                // statistics under a lock of its own (RM-355).
                crate::lock_manager::log_lock(lm);
            }
        }
        // A statement's line has its command's admissions; an index
        // build's thread was admitted by no command.
        let admitted = (component != "STORAGE").then(|| sink.admission.as_ref());
        let execution = crate::lock_manager::execution_admission();
        let execution = admitted.and(execution.as_deref());
        // An index build's line brings the admissions its own locker took.
        if !attr.contains_key("queues") {
            attr.insert("queues", crate::admission::line_queues(admitted, execution));
        }
        attr.insert("workingMillis", worked.as_millis() as i64);
        attr.insert("durationMillis", worked.as_millis() as i64);
        let attr = crate::opdebug::reorder(attr, crate::opdebug::LINE_ORDER);
        let thread = if component == "STORAGE" {
            "IndexBuildsCoordinatorMongod-0".to_string()
        } else {
            format!("conn{}", sink.connection_id)
        };
        let entry =
            crate::logbuf::LogEntry::new("I", component, SLOW_QUERY_ID, thread, "Slow query")
                .attr(attr);
        log::info!("{}", entry.render());
        if let Some(logs) = &sink.logs {
            logs.log(entry);
        }
    });
}

/// The reply fields worth a place on the line: what the operation did, or how
/// it failed. Names follow mongod's `Slow query` attributes. An `update` or
/// `delete` reports its counts on each statement's line
/// (`profiler::record`), not the command's.
fn outcome(name: &str, reply: &Document, out: &mut Document) {
    if reply.ok_number().unwrap_or(1.0) != 1.0 {
        failure(reply, out);
        return;
    }
    if matches!(name, "findAndModify" | "findandmodify") {
        return;
    }
    if name == "insert" {
        let n = match reply.get("n") {
            Some(bson::Bson::Int32(n)) => Some(i64::from(*n)),
            Some(bson::Bson::Int64(n)) => Some(*n),
            _ => None,
        };
        if let Some(n) = n {
            out.insert("ninserted", n);
        }
    }
}

/// mongod's error attributes, in its order: `ok: 0`, `errMsg`, `errName`,
/// `errCode` (measured 8.2.11).
pub(crate) fn failure(reply: &Document, out: &mut Document) {
    out.insert("ok", 0_i32);
    out.insert("errMsg", reply.get_str("errmsg").unwrap_or(""));
    let code = reply.get_i32("code").unwrap_or(0);
    let name = match reply.get_str("codeName") {
        Ok(name) => name.to_string(),
        Err(_) => crate::mongod_codes::code_name(code)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Location{code}")),
    };
    out.insert("errName", name);
    out.insert("errCode", code);
}

/// The collection a command names: its own value when it is one of
/// [`names_its_collection`], `getMore`'s `collection`, or the collection of
/// the read an `explain` explains (`find`, `aggregate`, `count`, `distinct`;
/// mongod's line for an `explain` of a write names `<db>.$cmd`, measured
/// 8.2.11, RM-380). Any other command names none, whatever its value says:
/// a `dataSize`'s full namespace, a `getLog`'s log, a `ping: "c"`
/// (RM-495).
fn target_collection<'a>(name: &str, request: &'a Document) -> Option<&'a str> {
    let target = match name {
        "getMore" => request.get("collection"),
        "explain" => {
            let inner = request.get_document("explain").ok()?;
            let read = inner.keys().next()?;
            if !is_read(read) {
                return None;
            }
            inner.get(read)
        }
        _ if names_its_collection(name) => request.get(name),
        _ => return None,
    };
    match target {
        Some(bson::Bson::String(coll)) if !coll.is_empty() => Some(coll.as_str()),
        _ => None,
    }
}

/// Whether mongod's operation for `name` takes the collection its value
/// names as its namespace, so the line names `<db>.<value>`: the commands
/// whose line mongod 8.2.11 writes so (a sweep of every command in its
/// `listCommands` with a string value, 2026-11-13, RM-495). Every other
/// command -- `validate` (RM-485), `dataSize`, `getLog`, `dbCheck`,
/// `setIndexCommitQuorum`, and those whose value is not a collection at all
/// (`ping: "c"`) -- names `<db>.$cmd`. An `update` or a `delete` names
/// its collection here and `<db>.$cmd` on the line ([`attributes`]).
fn names_its_collection(name: &str) -> bool {
    matches!(
        name,
        "find"
            | "aggregate"
            | "count"
            | "distinct"
            | "insert"
            | "update"
            | "delete"
            | "findAndModify"
            | "findandmodify"
            | "mapReduce"
            | "mapreduce"
            | "create"
            | "drop"
            | "collMod"
            | "collStats"
            | "collstats"
            | "createIndexes"
            | "dropIndexes"
            | "deleteIndexes"
            | "listIndexes"
            | "killCursors"
            | "planCacheClear"
            | "planCacheClearFilters"
            | "planCacheListFilters"
            | "planCacheSetFilter"
            | "compact"
            | "reIndex"
            | "convertToCapped"
    )
}

/// The database and collection a line names. A `renameCollection` runs
/// against `admin` and names a full namespace: mongod's line names the
/// collection it renamed once it has, and the command's own `admin.$cmd`
/// when it failed -- a source that does not exist, a target that does, a
/// view, a bad name (measured 8.2.1, 2026-11-09). A command refused before
/// it acquired its collection names none
/// (`opdebug::refused_before_acquiring`, RM-485).
fn line_target<'a>(
    name: &str,
    request: &'a Document,
    reply: &Document,
    db: &'a str,
) -> (&'a str, Option<&'a str>) {
    if crate::opdebug::refused_before_acquiring(name, reply) {
        return (db, None);
    }
    let ran = reply.ok_number().unwrap_or(1.0) == 1.0;
    match name {
        "renameCollection" => {}
        // These take a collection's namespace only once they have run: one
        // that failed -- `compact` or `reIndex` on a replica-set member
        // (IllegalOperation), a source that does not exist, a missing
        // `size`, a clone's target that exists or is no name -- names
        // `<db>.$cmd`, and a clone that ran names the collection it made
        // (measured 8.2.11, RM-495).
        "cloneCollectionAsCapped" => {
            let target = request
                .get_str("toCollection")
                .ok()
                .filter(|c| !c.is_empty());
            return (db, target.filter(|_| ran));
        }
        "compact" | "reIndex" | "convertToCapped" if !ran => return (db, None),
        // A `createIndexes` that built nothing -- every index it asked for
        // is there already -- names `<db>.$cmd`, a time-series collection's
        // too (measured 8.2.11, RM-582).
        "createIndexes" if reply.get_str("note") == Ok("all indexes already exist") => {
            return (db, None)
        }
        _ => return (db, target_collection(name, request)),
    }
    match request.get_str(name).ok().and_then(|ns| ns.split_once('.')) {
        Some((source_db, coll)) if ran && !source_db.is_empty() && !coll.is_empty() => {
            (source_db, Some(coll))
        }
        _ => (db, None),
    }
}

/// Whether `name` reads a namespace that may be a view, as mongod's reads
/// acquire one: a view, or a time-series collection, is named as such on the
/// line of a read of it that succeeds.
fn is_read(name: &str) -> bool {
    matches!(name, "find" | "aggregate" | "count" | "distinct")
}

/// The kind of namespace the line names, as mongod's operation acquired it
/// (measured 8.2.11, RM-380): `view` or `timeseries` only for a read of one
/// that succeeded. Everything else acquires a collection, or fails, and
/// names its namespace by its name alone (`opdebug::namespace_kind`:
/// `system`, `admin`, `local`, `config`, RM-478), or `normal` whatever it
/// is -- a `getMore` of a view's cursor, a write to a view (refused) or to a
/// time-series collection, a `drop` or `collMod` of a view, a read that
/// failed (before it resolved a view it names the view, after it the
/// collection beneath: `opdebug::beneath_view`). A `system.` collection is
/// `system` even to a read (`<db>.system.views` is no view to mongod).
fn line_kind(
    name: &str,
    ok: bool,
    ctx: &CommandContext,
    db: &str,
    coll: Option<&str>,
    raw: bool,
) -> &'static str {
    // One over a time-series collection's buckets finds no view.
    let looked_up = ok && ctx.raw_data.is_none() && (is_read(name) || name == "explain");
    match crate::opdebug::line_collection_type(ctx, db, coll.unwrap_or("$cmd"), looked_up) {
        "timeseries" if raw => "normal",
        kind => kind,
    }
}

/// Whether `name` plans a query of its own, so its line has the planner's
/// fields (`planningTimeMicros`).
fn plans(name: &str) -> bool {
    matches!(
        name,
        "find" | "aggregate" | "count" | "distinct" | "findAndModify" | "findandmodify" | "explain"
    )
}

/// What the line says beyond the command and its outcome (RM-023), each
/// field placed by [`attributes`] in mongod's order: what the plan was and
/// what it examined, as the operation counted them while it ran; the index
/// keys its writes inserted and deleted; the read and write concern it ran
/// under; the locks it took; WiredTiger's statistics for the sessions it
/// used (`storage`); and who asked (`remote`, `protocol`). Measured 8.2.11,
/// 2026-10-27.
pub fn read_attributes(request: &Document, reply: &Document, ctx: &CommandContext) -> Document {
    let name = request.keys().next().map(String::as_str).unwrap_or("");
    let mut out = Document::new();
    out.insert("isFromUserConnection", true);
    let (db, coll) = line_target(name, request, reply, &ctx.db_name);
    // An operation that ended before it acquired its collection names
    // `<db>.$cmd` (RM-595).
    let coll = coll.filter(|_| !ctx.unacquired);
    if ctx.unacquired {
        out.insert("ns", format!("{db}.$cmd"));
    }
    let ok = reply.ok_number().unwrap_or(1.0) == 1.0;
    // The namespace [`attributes`] names, moved beneath a view the read
    // failed under.
    if let (false, Some(coll)) = (ok, coll) {
        if let Some(ns) = crate::opdebug::beneath_view(ctx, &format!("{db}.{coll}")) {
            out.insert("ns", ns);
        }
    }
    // Or to the collection the command worked through (RM-596).
    if let Some(ns) = &ctx.worked_through {
        out.insert("ns", ns.clone());
    }
    // Or to the view an `$out` was refused for (RM-591).
    if let Some(ns) = &ctx.refused_out_view {
        out.insert("ns", ns.clone());
    }
    // Or to the buckets a time-series collection's DDL runs on (RM-484).
    // or a `rawData` command.
    let buckets = crate::raw_data::line_collection(ctx, name)
        .or_else(|| crate::raw_data::explained_count(ctx, request))
        .or_else(|| coll.and_then(|coll| crate::opdebug::buckets_of(ctx, name, db, coll)));
    if let Some(buckets) = &buckets {
        out.insert("ns", format!("{db}.{buckets}"));
    }
    // The statements of an `update` and a `delete` name the collection, and
    // the command itself `<db>.$cmd`.
    let coll = (buckets.as_deref().or(coll)).filter(|_| !matches!(name, "update" | "delete"));
    let raw = request
        .get_document("explain")
        .is_ok_and(crate::raw_data::asked);
    out.insert("collectionType", line_kind(name, ok, ctx, db, coll, raw));
    // A query that parsed has its shape, whether or not it then ran (RM-358).
    if let Some(shape) = crate::raw_data::shape_hash(ctx, request) {
        out.insert("queryShapeHash", shape);
    }
    // The views it resolved, whether or not it then failed (RM-362).
    if let Some(views) = &ctx.resolved_views {
        out.insert("resolvedViews", views.clone());
    }
    let exec = ctx.exec_stats.as_ref().filter(|_| ok);
    if !ok {
        if let Some((summary, hashes)) = crate::opdebug::failed_write_plan(name, request, ctx) {
            out.insert("planSummary", summary);
            if let Some((shape, key)) = hashes {
                out.insert("planCacheShapeHash", shape.clone());
                out.insert("queryHash", shape);
                out.insert("planCacheKey", key);
            }
        }
        if let Some(micros) = crate::opdebug::failed_planning(name, reply, ctx) {
            out.insert("planningTimeMicros", micros);
        }
    }
    if ok {
        // A cursor's `getMore` names the command that opened it, and
        // repeats its plan.
        if let Some(command) = exec.and_then(|e| e.originating_command.clone()) {
            out.insert("originatingCommand", command_shown(&command));
        }
        // A `getMore`'s plan is its cursor's, planned for the command that
        // opened it.
        let shaped = crate::opdebug::planned_request(request);
        let planned = exec
            .and_then(|e| e.originating_command.as_ref())
            .unwrap_or(shaped.as_ref());
        let info = match crate::opdebug::explained(request) {
            Some(inner) => crate::opdebug::explained_plan(inner, reply, ctx),
            None => crate::explain::summary::plan_info(planned, ctx),
        };
        let summary = exec.and_then(|e| e.plan_summary.clone()).or(info.summary);
        if let Some(summary) = summary {
            out.insert("planSummary", summary);
        }
        if let Some((shape, key)) = info.hashes {
            out.insert("planCacheShapeHash", shape.clone());
            out.insert("queryHash", shape);
            out.insert("planCacheKey", key);
        }
        // A `findAndModify` prints no engine (measured 8.2.11).
        if let (Some(framework), false) =
            (info.framework, name.eq_ignore_ascii_case("findAndModify"))
        {
            out.insert("queryFramework", framework);
        }
        // An explain never says that it sorted (measured 8.2.11).
        spills(exec.is_some_and(|e| e.has_sort_stage), &mut out);
        if crate::opdebug::explained(request).is_some() {
            out.remove("hasSortStage");
        }
        // How the read chose its plan (RM-599): mongod prints each flag
        // only when it is true.
        if let Some(planned) = ctx.planned {
            if planned.from_multi_planner {
                out.insert("fromMultiPlanner", true);
            }
            if planned.from_plan_cache {
                out.insert("fromPlanCache", true);
            }
        }
        // A write of a collection that is not there, run or explained, is
        // planned in no time, and says so.
        let in_no_time = name.eq_ignore_ascii_case("findAndModify")
            || (name == "explain" && !explains_an_aggregate(request));
        let planning = ctx.planning_micros.or(in_no_time.then_some(0));
        if let (true, Some(micros)) = (plans(name), planning) {
            out.insert("planningTimeMicros", micros);
        }
        // What the read examined, in mongod's order.
        if let Some(e) = exec {
            if e.cursor_id != 0 {
                out.insert("cursorid", e.cursor_id);
            }
            out.insert("keysExamined", e.keys_examined);
            out.insert("docsExamined", e.docs_examined);
            // A `find` of a view or a time-series collection runs as an
            // `aggregate`, which counts no batches.
            let as_aggregate =
                matches!(out.get_str("collectionType"), Ok("view") | Ok("timeseries"));
            if matches!(name, "find" | "getMore") && !as_aggregate {
                out.insert("nBatches", 1_i64);
            }
            if e.exhausted {
                out.insert("cursorExhausted", true);
            }
        }
        let batch = || -> Option<i64> {
            if let Some(pending) = &ctx.pending_batch {
                return Some(pending.batch.len() as i64);
            }
            let cursor = reply.get_document("cursor").ok()?;
            cursor
                .get_array("firstBatch")
                .or_else(|_| cursor.get_array("nextBatch"))
                .ok()
                .map(|b| b.len() as i64)
        };
        if matches!(name, "findAndModify" | "findandmodify") {
            // What it matched and changed, as its profile entry has it.
            let last = reply.get_document("lastErrorObject").ok();
            let n = last
                .and_then(|l| crate::util::as_i64(l.get("n")?))
                .unwrap_or(0);
            if crate::util::truthy(request.get("remove").unwrap_or(&bson::Bson::Null)) {
                out.insert("ndeleted", n);
            } else {
                let upserted = last.is_some_and(|l| l.contains_key("upserted"));
                out.insert("nMatched", if upserted { 0 } else { n });
                out.insert("nModified", ctx.modified.unwrap_or(0));
                out.insert("nUpserted", i64::from(upserted));
            }
        }
        let returned = match name {
            "find" | "aggregate" | "getMore" => batch(),
            "count" => Some(1),
            "distinct" => reply.get_array("values").ok().map(|v| v.len() as i64),
            "findAndModify" | "findandmodify" => Some(i64::from(!matches!(
                reply.get("value"),
                None | Some(bson::Bson::Null)
            ))),
            _ => None,
        };
        if let Some(n) = returned {
            out.insert("nreturned", n);
        }
    } else if name.eq_ignore_ascii_case("aggregate") && ctx.pipeline_optimized {
        // An `aggregate` that planned and then failed as it ran still names
        // its plan and engine (measured 8.2.11, RM-986).
        let shaped = crate::opdebug::planned_request(request);
        let info = crate::explain::summary::plan_info(shaped.as_ref(), ctx);
        if let Some(summary) = info.summary {
            out.insert("planSummary", summary);
        }
        if let Some(framework) = info.framework {
            out.insert("queryFramework", framework);
        }
    }
    // The index keys the operation's writes inserted and deleted; an
    // `update` or `delete` reports them on each statement's line, and a
    // command that failed reports none.
    if ok && !matches!(name, "update" | "delete") {
        if let Some(c) = &ctx.op_counts {
            if let Some(n) = c.keys_inserted {
                out.insert("keysInserted", n);
            }
            if let Some(n) = c.keys_deleted {
                out.insert("keysDeleted", n);
            }
        }
    }
    if let Some(micros) = crate::opdebug::oplog_slot_micros(ctx.op_counts.as_ref()) {
        out.insert("totalOplogSlotDurationMicros", micros);
    }
    crate::opdebug::write_conflicts(&mut out);
    // Unknown, where the pings that make it are not modelled (RM-355).
    if let Some(yields) = secantus_core::deadline::reported_yields() {
        out.insert("numYields", yields);
    }
    out.insert("reslen", response_length(reply, ctx));
    // A statement of a multi-document transaction runs on the transaction's
    // stashed locker, so mongod's line prints `locks: {}` (its profile entry
    // keeps the transaction's locks; measured 8.2.11 2026-11-07, RM-357).
    // A write whose statement failed aborts the transaction, whose locker
    // is then the command's own: its line prints the transaction's locks
    // (measured 8.2.11 2026-11-27, RM-715: an `update` of a view).
    let stashed = request.get("autocommit") == Some(&Bson::Boolean(false))
        && !matches!(name, "commitTransaction" | "abortTransaction")
        && !reply.contains_key("writeErrors");
    let locks = if stashed {
        Document::new()
    } else {
        ctx.op_locks.clone().unwrap_or_default()
    };
    out.insert("locks", locks);
    if let Some(fc) = crate::opdebug::flow_control(ctx.flow_control_tickets).filter(|_| !stashed) {
        out.insert("flowControl", fc);
    }
    // A member of a replica set prints the concerns; a standalone has none
    // (measured 8.2.11).
    let replicated = ctx.replica_set_name.is_some();
    if replicated {
        out.insert("readConcern", crate::opdebug::read_concern(request));
    }
    // A `getMore` runs under the write concern its cursor was opened
    // under: the opening `aggregate`'s, and none for a `find`'s, even one
    // run as an `aggregate` (RM-489).
    let concerned = match ctx.exec_stats.as_ref().and_then(|e| {
        e.originating_command
            .as_ref()
            .map(|origin| (origin, e.write_concern))
    }) {
        Some((origin, opened_under)) if name == "getMore" => opened_under.then_some(origin),
        _ => crate::opdebug::takes_write_concern(name).then_some(request),
    };
    if let Some(origin) = concerned.filter(|o| replicated && crate::opdebug::has_write_concern(o)) {
        out.insert("writeConcern", crate::opdebug::write_concern(origin, ctx));
    }
    if let Some(ms) = ctx.write_concern_wait {
        out.insert("waitForWriteConcernDurationMillis", ms);
    }
    if let Some(n) = ctx.cpu_nanos {
        out.insert("cpuNanos", n);
    }
    if let Some(storage) =
        crate::opdebug::storage_section(ctx.op_counts.as_ref(), Some(&ctx.execution_admission))
    {
        out.insert("storage", storage);
    }
    if let Some(remote) = crate::opdebug::remote(ctx) {
        out.insert("remote", remote);
    }
    out.insert("protocol", if ctx.op_query { "op_query" } else { "op_msg" });
    if let Some(delinquency) = crate::admission::line_delinquency(&ctx.execution_admission) {
        out.insert("delinquencyInfo", delinquency);
    }
    // What admission control admitted it through (RM-355).
    out.insert(
        "queues",
        crate::admission::line_queues(Some(&ctx.ingress_admission), Some(&ctx.execution_admission)),
    );
    out
}

/// What the operation's sorts and groups did with memory (RM-211, RM-315):
/// `hasSortStage` when its plan sorts in memory, `usedDisk` when a stage
/// spilled, and the spills' counts. mongod's names; this server's spills.
pub(crate) fn spills(has_sort_stage: bool, out: &mut Document) {
    let spilled = secantus_core::memlimit::report();
    if has_sort_stage || spilled.has_sort_stage {
        out.insert("hasSortStage", true);
    }
    if spilled.used_disk {
        out.insert("usedDisk", true);
    }
    if spilled.sort_spills > 0 {
        out.insert("sortSpills", spilled.sort_spills);
        out.insert("sortSpilledBytes", spilled.sort_spilled_bytes);
        out.insert("sortSpilledRecords", spilled.sort_spilled_records);
        out.insert(
            "sortSpilledDataStorageSize",
            spilled.sort_spilled_data_storage_size,
        );
        out.insert("sortTotalDataSizeBytes", spilled.sort_total_data_size);
    }
    if spilled.group_spills > 0 {
        out.insert("groupSpills", spilled.group_spills);
        out.insert("groupSpilledBytes", spilled.group_spilled_bytes);
        out.insert("groupSpilledRecords", spilled.group_spilled_records);
        out.insert(
            "groupSpilledDataStorageSize",
            spilled.group_spilled_data_storage_size,
        );
    }
}

/// The size of the reply on the wire, its document batch included: the
/// same count as a profile entry's `responseLength`
/// (`profiler::record::response_length`).
fn response_length(reply: &Document, ctx: &CommandContext) -> i64 {
    let body = crate::bsondoc::to_vec(reply).map_or(0, |b| b.len());
    let batch = ctx.pending_batch.as_ref().map_or(0, |pending| {
        let items: usize = pending
            .batch
            .iter()
            .enumerate()
            .map(|(i, blob)| 2 + i.to_string().len() + blob.len())
            .sum();
        2 + pending.batch_field.len() + 4 + items + 1
    });
    let frame = if ctx.op_query { 36 } else { 21 };
    (frame + body + batch) as i64
}

/// The command as the line shows it: the request, without an `insert`'s
/// documents (mongod 8.2.11 leaves them out too).
fn command_shown(request: &Document) -> Document {
    crate::request_dump::snipped(request)
        .iter()
        .filter(|(k, _)| k.as_str() != "documents")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// An `explain` of an `aggregate`.
fn explains_an_aggregate(request: &Document) -> bool {
    request
        .get_document("explain")
        .is_ok_and(|inner| inner.keys().next().is_some_and(|k| k == "aggregate"))
}

/// The attributes of one `Slow query` line. `ns` is `db.collection` for a
/// command that names a collection, `db.$cmd.aggregate` for an aggregate
/// that names none, and `db.$cmd` otherwise, as mongod has it (a
/// `renameCollection`'s: [`line_target`]); an `update`
/// or `delete` is `db.$cmd` too, its statements' lines
/// naming the collection, and a `dropDatabase` or `dbStats` is `db`. `read`
/// is [`read_attributes`]' part, whose `ns`,
/// when it has one, is where a read of a view failed. The whole
/// in mongod's order (`opdebug::LINE_ORDER`).
pub fn attributes(
    request: &Document,
    reply: &Document,
    read: Document,
    db: &str,
    worked: Duration,
    total: Duration,
) -> Document {
    let name = request.keys().next().map(String::as_str).unwrap_or("");
    let (db, coll) = line_target(name, request, reply, db);
    let ns = match coll {
        // These run on the database itself: mongod's invocation names its
        // namespace as the database alone (measured 8.2.11, RM-383).
        _ if matches!(name, "dropDatabase" | "dbStats" | "dbstats") => db.to_string(),
        Some(_) if matches!(name, "update" | "delete") => format!("{db}.$cmd"),
        // These work through a collection their value does not name: a
        // `filemd5` its root's chunks, a `rolesInfo` of any role the
        // roles collection (`rolesInfo: 1` names `<db>.$cmd`; measured
        // 8.2.11, RM-596).
        None if name == "filemd5" => {
            let root = request.get_str("root").unwrap_or("fs");
            format!("{db}.{root}.chunks")
        }
        None if name == "rolesInfo" && !request.get(name).is_some_and(is_number) => {
            "admin.system.roles".to_string()
        }
        Some(coll) => format!("{db}.{coll}"),
        // A collectionless aggregate runs on its own namespace (measured
        // 8.2.11, 2026-11-09).
        None if name == "aggregate" || explains_an_aggregate(request) => {
            format!("{db}.$cmd.aggregate")
        }
        None => format!("{db}.$cmd"),
    };
    let mut attr = Document::new();
    attr.insert("type", "command");
    attr.insert("ns", ns);
    attr.insert("command", command_shown(request));
    outcome(name, reply, &mut attr);
    attr.extend(read);
    attr.insert("workingMillis", worked.as_millis() as i64);
    attr.insert("durationMillis", total.as_millis() as i64);
    crate::opdebug::reorder(attr, crate::opdebug::LINE_ORDER)
}

fn is_number(value: &Bson) -> bool {
    matches!(
        value,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
    )
}

/// The line's `numInterruptChecks`, read once the operation's checks are
/// all made -- the storage-statistics lock's included, as mongod reads it
/// after taking that lock (`CurOp::completeAndLogOperation`) -- for the
/// commands whose checks are all where mongod's are (RM-360): a read of a
/// collection by `find`, `count` or `distinct`, a `getMore` of a `find`'s
/// cursor, `listIndexes`, `listCollections`, `collStats`, `ping`,
/// `buildInfo`, and `insert`, `update` and `delete` on a member of a
/// replica set, outside a transaction, and `findAndModify` of an ordinary
/// collection, a view's refusal or a collection not there, retryable or not.
/// Others print none until theirs are: a pipeline's stages, a
/// `findAndModify` of a time-series collection, and DDL check where mongod's
/// do not yet.
/// The operation's pipeline counted its checks as mongod's does.
fn pipeline_counted() -> bool {
    secantus_core::deadline::is_pipeline_counted()
}

/// Whether a read of `coll` counted its checks as mongod's does: always for
/// an ordinary collection's, and for a view's or a time-series collection's
/// when the aggregation that answers it did.
fn read_counted(ctx: &CommandContext, coll: &str) -> bool {
    pipeline_counted()
        || !matches!(
            crate::opdebug::collection_type(ctx, &ctx.db_name, coll),
            "view" | "timeseries"
        )
}

/// A `getMore` of a cursor whose command counted its checks as mongod does:
/// a `find`'s, or a pipeline's that counted.
fn of_counted_cursor(ctx: &CommandContext) -> bool {
    match ctx
        .exec_stats
        .as_ref()
        .and_then(|e| e.originating_command.as_ref())
    {
        Some(o) if o.contains_key("find") => {
            read_counted(ctx, o.get_str("find").unwrap_or_default())
        }
        Some(o) if o.contains_key("aggregate") => pipeline_counted(),
        _ => false,
    }
}

pub fn with_interrupt_checks(
    request: &Document,
    ctx: &CommandContext,
    mut attr: Document,
) -> Document {
    let name = request.keys().next().map(String::as_str).unwrap_or("");
    // A statement of a transaction counts its checks where it takes the
    // transaction's locks and unstashes it (RM-355): the statements whose
    // counts are measured against mongod 8.2.11. Others print none until
    // theirs are (`createIndexes`, `create`, `getMore`, the collection
    // readers).
    let in_transaction = request.contains_key("autocommit");
    let counted = if in_transaction {
        ctx.replica_set_name.is_some()
            && ((matches!(
                name,
                "insert"
                    | "update"
                    | "delete"
                    | "find"
                    | "distinct"
                    | "findAndModify"
                    | "aggregate"
                    | "create"
                    | "createIndexes"
            ) && (name != "aggregate" || pipeline_counted()))
                || (name == "getMore" && of_counted_cursor(ctx))
                || (name == "commitTransaction" && crate::lock_manager::committing()))
    } else {
        match name {
            "find" | "count" | "distinct" => {
                target_collection(name, request).is_some_and(|c| read_counted(ctx, c))
            }
            // A pipeline, when it counted its checks.
            "aggregate" => pipeline_counted(),
            "getMore" => of_counted_cursor(ctx),
            "listIndexes" | "listCollections" | "collStats" | "ping" | "buildInfo" => true,
            // A `createIndexes` that succeeded, or failed with a duplicate
            // key at its build's commit or a document its scan could not
            // make keys of (the command's own wait threw, one check more:
            // 27 over twelve documents, 20 under `w: 1`, RM-1104), over an
            // ordinary collection: the checks of one that failed otherwise,
            // of a time-series collection and of a transaction are not where
            // mongod's are.
            "createIndexes" => {
                (matches!(attr.get_str("errName"), Err(_) | Ok("DuplicateKey"))
                    || crate::index_build_locker::failure_counted())
                    && target_collection(name, request).is_some_and(|c| {
                        crate::opdebug::collection_type(ctx, &ctx.db_name, c) == "normal"
                    })
            }
            // Writes, on a member of a replica set: their last op and
            // write-concern waits are counted (`lastop`).
            "insert" | "update" | "delete" => ctx.replica_set_name.is_some(),
            // A `findAndModify` of an ordinary collection or one not
            // there: a view's refusal, a capped collection's and a
            // time-series one's take rounds this server does not (RM-357).
            // A time-series collection's refusal takes rounds this server
            // does not (RM-357).
            "findAndModify" => {
                ctx.replica_set_name.is_some()
                    && target_collection(name, request).is_some_and(|c| {
                        matches!(
                            crate::opdebug::collection_type(ctx, &ctx.db_name, c),
                            "normal" | "view"
                        )
                    })
            }
            _ => false,
        }
    };
    // The checks of a yield the pings of which are not modelled are not
    // counted either (RM-355): no figure rather than a wrong one.
    // Nor are an explain's: its plan is made without mongod's checks.
    if counted
        && crate::opdebug::explained(request).is_none()
        && !secantus_core::deadline::is_unmatched()
        && secantus_core::deadline::reported_yields().is_some()
    {
        attr.insert(
            "numInterruptChecks",
            secantus_core::deadline::interrupt_checks(),
        );
        attr = crate::opdebug::reorder(attr, crate::opdebug::LINE_ORDER);
    }
    attr
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(attr: Document) -> String {
        bson::Bson::Document(attr)
            .into_relaxed_extjson()
            .to_string()
    }
    use bson::doc;

    #[test]
    fn default_threshold_is_mongods() {
        let s = SlowOpSettings::new();
        assert_eq!(s.slow_ms(), 100);
        assert_eq!(s.sample_rate(), 1.0);
        assert!(!s.should_log(Duration::from_millis(99), 0.0));
        assert!(s.should_log(Duration::from_millis(100), 0.0));
    }

    #[test]
    fn a_zero_threshold_logs_everything_and_a_zero_rate_nothing() {
        let s = SlowOpSettings::new();
        s.set(0, 1.0);
        assert!(s.should_log(Duration::ZERO, 0.999));
        s.set(0, 0.0);
        assert!(!s.should_log(Duration::from_secs(9), 0.0));
        s.set(0, 0.25);
        assert!(s.should_log(Duration::ZERO, 0.2));
        assert!(!s.should_log(Duration::ZERO, 0.3));
        s.set(-1, 1.0);
        assert!(s.should_log(Duration::ZERO, 0.5));
    }

    #[test]
    fn an_insert_line_names_the_collection_and_the_count() {
        let line = json(attributes(
            &doc! {"insert": "t", "documents": [{"payload": "x"}], "$db": "a"},
            &doc! {"n": 100_i32, "ok": 1.0},
            Document::new(),
            "a",
            Duration::from_millis(4140),
            Duration::from_millis(4140),
        ));
        assert_eq!(
            line,
            r#"{"type":"command","ns":"a.t","command":{"insert":"t","$db":"a"},"ninserted":100,"workingMillis":4140,"durationMillis":4140}"#
        );
    }

    #[test]
    fn a_get_more_is_attributed_to_its_collection() {
        let line = json(attributes(
            &doc! {"getMore": 7_i64, "collection": "t", "$db": "a"},
            &doc! {"ok": 1.0},
            Document::new(),
            "a",
            Duration::from_millis(120),
            Duration::from_millis(1120),
        ));
        assert!(
            line.contains(r#""ns":"a.t","command":{"getMore":7,"collection":"t","$db":"a"}"#),
            "{line}"
        );
        assert!(
            line.contains(r#""workingMillis":120,"durationMillis":1120"#),
            "{line}"
        );
    }

    /// mongod 8.2.11's order: the plan after the command, the counts
    /// after the outcome, the times last.
    #[test]
    fn a_read_names_its_plan_and_what_it_returned() {
        let line = json(attributes(
            &doc! {"find": "t", "filter": {"x": {"$gt": 1}}, "$db": "a"},
            &doc! {"ok": 1.0},
            doc! {"planSummary": "IXSCAN { x: 1 }", "nreturned": 3_i64, "reslen": 195_i64},
            "a",
            Duration::from_millis(101),
            Duration::from_millis(101),
        ));
        assert_eq!(
            line,
            r#"{"type":"command","ns":"a.t","command":{"find":"t","filter":{"x":{"$gt":1}},"$db":"a"},"planSummary":"IXSCAN { x: 1 }","nreturned":3,"reslen":195,"workingMillis":101,"durationMillis":101}"#
        );
    }

    #[test]
    fn a_failure_carries_its_code_and_a_collectionless_command_uses_cmd() {
        let line = json(attributes(
            &doc! {"ping": 1_i32, "$db": "a"},
            &doc! {"ok": 0.0, "code": 2_i32, "codeName": "BadValue", "errmsg": "x"},
            Document::new(),
            "a",
            Duration::from_millis(150),
            Duration::from_millis(1150),
        ));
        assert_eq!(
            line,
            r#"{"type":"command","ns":"a.$cmd","command":{"ping":1,"$db":"a"},"ok":0,"errMsg":"x","errName":"BadValue","errCode":2,"workingMillis":150,"durationMillis":1150}"#
        );
    }

    /// A collectionless `aggregate` names `<db>.$cmd.aggregate`, as mongod
    /// 8.2.11's line does.
    #[test]
    fn a_collectionless_aggregate_names_its_own_namespace() {
        let attr = attributes(
            &doc! {"aggregate": 1_i32, "pipeline": [{"$documents": [{"a": 1_i32}]}], "$db": "a"},
            &doc! {"ok": 1.0},
            Document::new(),
            "a",
            Duration::ZERO,
            Duration::ZERO,
        );
        assert_eq!(attr.get_str("ns"), Ok("a.$cmd.aggregate"));
    }

    /// A `dropDatabase` and a `dbStats` name the database alone, as mongod
    /// 8.2.11's lines do (RM-383).
    #[test]
    fn a_database_command_names_the_database() {
        for request in [
            doc! {"dropDatabase": 1_i32, "$db": "a"},
            doc! {"dbStats": 1_i32, "$db": "a"},
            doc! {"dbstats": 1_i32, "$db": "a"},
        ] {
            let attr = attributes(
                &request,
                &doc! {"ok": 1.0},
                Document::new(),
                "a",
                Duration::ZERO,
                Duration::ZERO,
            );
            assert_eq!(attr.get_str("ns"), Ok("a"), "{request}");
        }
    }

    /// An `explain` of a read names the collection it explains, and one of
    /// a write `<db>.$cmd`, as mongod 8.2.11's line does (RM-380).
    #[test]
    fn an_explain_names_the_collection_of_the_read_it_explains() {
        let ns = |explained: Document| {
            let attr = attributes(
                &doc! {"explain": explained, "$db": "a"},
                &doc! {"ok": 1.0},
                Document::new(),
                "a",
                Duration::ZERO,
                Duration::ZERO,
            );
            attr.get_str("ns").unwrap().to_string()
        };
        assert_eq!(ns(doc! {"find": "v", "filter": {}}), "a.v");
        assert_eq!(
            ns(doc! {"aggregate": "c", "pipeline": [], "cursor": {}}),
            "a.c"
        );
        assert_eq!(ns(doc! {"count": "c"}), "a.c");
        assert_eq!(ns(doc! {"distinct": "c", "key": "x"}), "a.c");
        assert_eq!(ns(doc! {"update": "c", "updates": []}), "a.$cmd");
    }

    /// A `validate` names `<db>.$cmd`, and so does a `dropIndexes` refused
    /// before it acquired its collection; one refused after it names the
    /// collection, as mongod 8.2.11's lines do (RM-485).
    #[test]
    fn a_validate_and_an_unacquired_drop_indexes_name_cmd() {
        let ns = |request: Document, reply: Document| {
            let attr = attributes(
                &request,
                &reply,
                Document::new(),
                "a",
                Duration::ZERO,
                Duration::ZERO,
            );
            attr.get_str("ns").unwrap().to_string()
        };
        let refused = |code: i32| doc! {"ok": 0.0, "code": code, "errmsg": "x"};
        let drop = || doc! {"dropIndexes": "v", "index": "*", "$db": "a"};
        assert_eq!(ns(doc! {"validate": "c"}, doc! {"ok": 1.0}), "a.$cmd");
        assert_eq!(ns(doc! {"validate": "v"}, refused(166)), "a.$cmd");
        assert_eq!(ns(drop(), refused(166)), "a.$cmd");
        assert_eq!(ns(drop(), refused(26)), "a.$cmd");
        assert_eq!(ns(drop(), refused(27)), "a.v");
        assert_eq!(ns(drop(), doc! {"ok": 1.0}), "a.v");
    }

    /// A `createIndexes` that built nothing names `<db>.$cmd`; one that
    /// built an index names its collection, as mongod 8.2.11's lines do
    /// (RM-582).
    #[test]
    fn a_create_indexes_that_builds_nothing_names_cmd() {
        let ns = |reply: Document| {
            let request = doc! {"createIndexes": "c", "indexes": [], "$db": "a"};
            let attr = attributes(
                &request,
                &reply,
                Document::new(),
                "a",
                Duration::ZERO,
                Duration::ZERO,
            );
            attr.get_str("ns").unwrap().to_string()
        };
        let noop = doc! {"numIndexesBefore": 2, "numIndexesAfter": 2,
        "note": "all indexes already exist", "ok": 1.0};
        assert_eq!(ns(noop), "a.$cmd");
        let built = doc! {"numIndexesBefore": 1, "numIndexesAfter": 2, "ok": 1.0};
        assert_eq!(ns(built), "a.c");
    }

    /// A command whose string value is not its collection names
    /// `<db>.$cmd`; `compact`, `reIndex`, `convertToCapped` and
    /// `cloneCollectionAsCapped` name a collection only once they ran, the
    /// clone its target, as mongod 8.2.11's lines do (RM-495).
    #[test]
    fn a_string_value_names_a_collection_only_for_a_command_that_takes_one() {
        let ns = |request: Document, reply: Document| {
            let attr = attributes(
                &request,
                &reply,
                Document::new(),
                "a",
                Duration::ZERO,
                Duration::ZERO,
            );
            attr.get_str("ns").unwrap().to_string()
        };
        let ok = || doc! {"ok": 1.0};
        let refused = |code: i32| doc! {"ok": 0.0, "code": code, "errmsg": "x"};
        assert_eq!(ns(doc! {"dataSize": "a.c"}, refused(73)), "a.$cmd");
        assert_eq!(ns(doc! {"dataSize": "a.c"}, ok()), "a.$cmd");
        assert_eq!(
            ns(doc! {"getLog": "startupWarnings"}, refused(13)),
            "a.$cmd"
        );
        assert_eq!(ns(doc! {"ping": "c"}, ok()), "a.$cmd");
        assert_eq!(ns(doc! {"dbCheck": "c"}, ok()), "a.$cmd");
        assert_eq!(ns(doc! {"compact": "c"}, refused(20)), "a.$cmd");
        assert_eq!(ns(doc! {"compact": "c"}, ok()), "a.c");
        assert_eq!(ns(doc! {"reIndex": "c"}, refused(20)), "a.$cmd");
        assert_eq!(ns(doc! {"reIndex": "c"}, ok()), "a.c");
        assert_eq!(ns(doc! {"convertToCapped": "c"}, refused(72)), "a.$cmd");
        let clone = || doc! {"cloneCollectionAsCapped": "c", "toCollection": "k", "size": 1_i32};
        assert_eq!(ns(clone(), ok()), "a.k");
        assert_eq!(ns(clone(), refused(48)), "a.$cmd");
        for name in [
            "find",
            "insert",
            "create",
            "collMod",
            "listIndexes",
            "killCursors",
        ] {
            assert_eq!(ns(doc! {name: "c"}, ok()), "a.c", "{name}");
        }
    }

    /// A read of a view that failed is named where it failed, beneath the
    /// view, when its read part says so (RM-380).
    #[test]
    fn a_read_part_naming_a_namespace_moves_the_line() {
        let attr = attributes(
            &doc! {"find": "v", "$db": "a"},
            &doc! {"ok": 0.0, "code": 16608_i32, "errmsg": "can't divide by zero"},
            doc! {"ns": "a.c", "collectionType": "normal"},
            "a",
            Duration::ZERO,
            Duration::ZERO,
        );
        assert_eq!(attr.get_str("ns"), Ok("a.c"));
    }

    /// A `renameCollection` names the collection it renamed, and the
    /// command's own `admin.$cmd` when it failed, as mongod 8.2.1's line
    /// does (RM-378).
    #[test]
    fn a_rename_names_what_it_renamed_and_a_failed_one_its_own_namespace() {
        let ns = |reply: Document| {
            let attr = attributes(
                &doc! {"renameCollection": "d.c.x", "to": "d.c2", "$db": "admin"},
                &reply,
                Document::new(),
                "admin",
                Duration::ZERO,
                Duration::ZERO,
            );
            attr.get_str("ns").unwrap().to_string()
        };
        assert_eq!(ns(doc! {"ok": 1.0}), "d.c.x");
        assert_eq!(
            ns(doc! {"ok": 0.0, "code": 48_i32, "errmsg": "target namespace exists"}),
            "admin.$cmd"
        );
    }

    /// mongod 8.2.11's order for a write statement's counts, whatever order
    /// they were put in.
    #[test]
    fn a_line_is_in_mongods_order() {
        let attr = doc! {
            "durationMillis": 1_i64,
            "keysDeleted": 0_i64,
            "keysInserted": 1_i64,
            "nUpserted": 0_i64,
            "storage": {"data": {"bytesRead": 274_i64}},
            "docsExamined": 1_i64,
            "keysExamined": 1_i64,
            "planSummary": "IXSCAN { x: 1 }",
            "nModified": 1_i64,
            "nMatched": 1_i64,
            "collectionType": "normal",
            "ns": "a.c",
            "isFromUserConnection": true,
            "type": "update",
            "numYields": 0_i64,
            "workingMillis": 1_i64,
            "locks": {},
        };
        let keys: Vec<String> = crate::opdebug::reorder(attr, crate::opdebug::LINE_ORDER)
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            keys,
            [
                "type",
                "isFromUserConnection",
                "ns",
                "collectionType",
                "planSummary",
                "keysExamined",
                "docsExamined",
                "nMatched",
                "nModified",
                "nUpserted",
                "keysInserted",
                "keysDeleted",
                "numYields",
                "locks",
                "storage",
                "workingMillis",
                "durationMillis",
            ]
        );
    }
}
