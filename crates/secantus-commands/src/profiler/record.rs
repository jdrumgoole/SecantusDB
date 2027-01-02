//! Writing an operation's profile entry, as mongod 8.2.11 writes it.
//!
//! An entry holds only what this server knows about the operation: what it
//! was (`op`, `ns`, `command`), what it did (cursor, counts, error), how long
//! it took, how big its reply was, and who asked. mongod's `locks`,
//! `flowControl`, `storage`, `readConcern` / `writeConcern` provenance, query
//! hashes, `execStats`, and `keysInserted` / `keysDeleted` describe machinery
//! this server does not have, and are left out rather than made up.
//! `keysExamined`, `docsExamined` and `planSummary` are given for a streamed
//! read, which counts them as it reads.
//!
//! Which commands are profiled was measured, one by one: a command mongod
//! never gives a namespace (`ping`, `listCollections`, `validate`, the user
//! and role commands, ...) is not profiled whatever the level, and neither is
//! one refused while its arguments were being read.
//!
//! `update` and `delete` are profiled per STATEMENT: each statement that ran
//! has an entry of its own (`op: "update"` / `"remove"`, the statement as its
//! `command`), and the command itself has none.

use crate::util::ReplyOk;
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::time::Instant;

use bson::{doc, Bson, Document};

use super::{DbProfile, PROFILE_COLLECTION, PROFILE_COLLECTION_BYTES};
use crate::CommandContext;

thread_local! {
    /// The statements of the `update` / `delete` being profiled on this
    /// thread; `None` while none is.
    static STATEMENTS: RefCell<Option<Vec<Statement>>> = const { RefCell::new(None) };
    /// How many documents the `findAndModify` being profiled changed.
    static MODIFIED: Cell<Option<i64>> = const { Cell::new(None) };
    /// The namespace the handler says the operation is profiled under.
    static NAMESPACE: RefCell<Option<String>> = const { RefCell::new(None) };
    /// The operation running on this thread is profiled.
    static PROFILED: Cell<bool> = const { Cell::new(false) };
}

/// Whether the operation running on this thread is profiled: what only its
/// profile entry reports (`execStats`) is worked out only then.
pub(crate) fn profiled() -> bool {
    PROFILED.with(Cell::get)
}

/// The operation running on this thread is profiled under `ns` (a command
/// that works through a collection of its own, as `convertToCapped` does).
pub(crate) fn note_namespace(ns: String) {
    NAMESPACE.with(|n| *n.borrow_mut() = Some(ns));
}

/// An operation being profiled, from `dispatch`'s start to its end.
#[derive(Clone, Debug)]
pub(crate) struct Pending {
    db: String,
    ns: String,
    /// The database's settings; `None` when only a `$merge` target is
    /// profiled.
    settings: Option<DbProfile>,
    start: Instant,
    /// The handler ran: an operation refused before it did is not profiled.
    reached: bool,
    /// For `create`: the collection was already there, and mongod profiles
    /// nothing.
    existed: bool,
}

/// Start profiling `doc` when its database is profiled -- or has a filter,
/// which decides its slow-query log line too -- or when it is an aggregate
/// whose `$merge` writes to a profiled database.
pub(crate) fn begin(name: &str, doc: &Document, ctx: &CommandContext) -> Option<Pending> {
    // What this operation spills is its own (RM-211).
    secantus_core::memlimit::reset_report();
    secantus_core::memlimit::take_statement_sort();
    PROFILED.with(|p| p.set(false));
    // How many documents a `findAndModify` changed: its line says too.
    if matches!(name, "findAndModify" | "findandmodify") {
        MODIFIED.with(|m| m.set(Some(0)));
    }
    let profiler = ctx.profiler.as_ref()?;
    if profiler.held.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        return None;
    }
    let (db, ns) = target(name, doc, &ctx.db_name)?;
    let settings = profiler.held(&db);
    // `$merge` writes with update statements, each profiled in the database
    // it writes to (measured).
    let merges = name == "aggregate"
        && merge_target(doc, &ctx.db_name).is_some_and(|(into, _)| profiler.held(&into).is_some());
    if settings.is_none() && !merges {
        return None;
    }
    if matches!(name, "update" | "delete") || merges {
        STATEMENTS.with(|s| *s.borrow_mut() = Some(Vec::new()));
    }
    PROFILED.with(|p| p.set(true));
    let existed = name == "create"
        && ctx.storage.as_ref().is_some_and(|s| {
            let coll = ns.split_once('.').map_or("", |(_, c)| c);
            s.collection_exists(&db, coll).unwrap_or(false)
        });
    Some(Pending {
        db,
        ns,
        settings,
        start: Instant::now(),
        reached: false,
        existed,
    })
}

/// A pipeline's last stage, when it is `name`.
fn last_stage<'a>(doc: &'a Document, name: &str) -> Option<&'a Bson> {
    doc.get_array("pipeline")
        .ok()?
        .last()?
        .as_document()?
        .get(name)
}

/// The database and collection a `$merge` writes to.
fn merge_target(doc: &Document, db: &str) -> Option<(String, String)> {
    let into = match last_stage(doc, "$merge")? {
        Bson::Document(spec) => spec.get("into")?,
        other => other,
    };
    match into {
        Bson::String(coll) => Some((db.to_string(), coll.clone())),
        Bson::Document(d) => Some((
            d.get_str("db").unwrap_or(db).to_string(),
            d.get_str("coll").ok()?.to_string(),
        )),
        _ => None,
    }
}

/// The handler is about to run.
pub(crate) fn mark_reached(ctx: &mut CommandContext) {
    if let Some(p) = ctx.profiling.as_mut() {
        p.reached = true;
    }
}

/// `findAndModify` changed `n` documents.
pub(crate) fn note_modified(n: usize) {
    MODIFIED.with(|m| {
        if m.get().is_some() {
            m.set(Some(n as i64));
        }
    });
}

/// The namespace an operation is profiled under, and so the database whose
/// settings apply: `None` for a command mongod does not profile.
fn target(name: &str, doc: &Document, db: &str) -> Option<(String, String)> {
    let named = |field: &str| match doc.get(field) {
        Some(Bson::String(coll)) if !coll.is_empty() => Some(format!("{db}.{coll}")),
        _ => None,
    };
    let ns = match name {
        "find"
        | "insert"
        | "update"
        | "delete"
        | "count"
        | "distinct"
        | "findAndModify"
        | "findandmodify"
        | "killCursors"
        | "listIndexes"
        | "collStats"
        | "collstats"
        | "create"
        | "createIndexes"
        | "dropIndexes"
        | "deleteIndexes"
        | "drop"
        | "collMod"
        | "collmod"
        | "mapReduce"
        | "mapreduce"
        | "planCacheClear"
        | "planCacheListFilters"
        | "planCacheClearFilters"
        | "convertToCapped" => named(name)?,
        "aggregate" => named(name).unwrap_or_else(|| format!("{db}.$cmd.aggregate")),
        "getMore" => named("collection")?,
        "cloneCollectionAsCapped" => named("toCollection")?,
        "dbStats" | "dbstats" => db.to_string(),
        "explain" => {
            let inner = doc.get_document("explain").ok()?;
            let (verb, coll) = inner.iter().next()?;
            // An explain of a write never takes the collection's namespace
            // for the operation -- its line names `<db>.$cmd` -- and mongod
            // 8.2.11 profiles it nowhere, at any verbosity, answered or
            // refused (RM-486). An explain of a read, an `$out` or a
            // `mapReduce` is profiled under the collection.
            if is_explained_write(verb) {
                return None;
            }
            match coll {
                Bson::String(c) if !c.is_empty() => format!("{db}.{c}"),
                _ if verb == "aggregate" => format!("{db}.$cmd.aggregate"),
                _ => return None,
            }
        }
        // Run against `admin`, profiled under the collection it renames.
        "renameCollection" => match doc.get(name) {
            Some(Bson::String(source)) if source.contains('.') => source.clone(),
            _ => return None,
        },
        _ => return None,
    };
    let target_db = ns.split('.').next().unwrap_or(db).to_string();
    Some((target_db, ns))
}

/// Whether an `explain` of `verb` explains a write: `update`, `delete` or
/// `findAndModify`.
fn is_explained_write(verb: &str) -> bool {
    matches!(
        verb,
        "update" | "delete" | "findAndModify" | "findandmodify"
    )
}

/// mongod's `op` for a command.
fn op_of(name: &str, doc: &Document) -> &'static str {
    match name {
        "find" => "query",
        "getMore" => "getmore",
        "insert" => "insert",
        // An `$out` writes, and mongod files the aggregate as an insert.
        "aggregate" if ends_in_out(doc) => "insert",
        _ => "command",
    }
}

fn ends_in_out(doc: &Document) -> bool {
    last_stage(doc, "$out").is_some()
}

/// Whether a `findAndModify` with `remove` was refused as its query, sort,
/// hint, collation or `let` was parsed, which mongod does before it has the
/// collection to profile it under: an update's is read later, and so are the
/// projection and the plan (measured 8.2.11, 2027-01-02). One stopped as it
/// ran was not refused.
fn refused_remove(name: &str, doc: &Document, reply: &Document, ctx: &CommandContext) -> bool {
    const STOPPED: [i32; 7] = [50, 112, 202, 237, 11600, 11601, 11602];
    name.eq_ignore_ascii_case("findAndModify")
        && doc.get("remove").is_some_and(crate::util::truthy)
        && !crate::util::reply_ok(reply)
        && !STOPPED.contains(&reply.get_i32("code").unwrap_or(0))
        && crate::opdebug::failed_planning(name, reply, ctx).is_none()
}

/// A refusal mongod gives before it has a namespace, so before profiling:
/// an argument of the wrong type, an unknown or missing field, an unknown
/// pipeline stage, or a `getMore` of a cursor that does not exist. `find`
/// words a wrong-typed field its own way (`Expected field filterto be of
/// type object`, mongod's spelling).
fn refused_unprofiled(name: &str, reply: &Document) -> bool {
    if reply.ok_number().unwrap_or(1.0) == 1.0 {
        // `drop` of a collection that does not exist answers ok, profiled
        // nowhere (measured). A view's drop answers `{ns, ok}`, with no
        // index count, and is profiled as a collection's (RM-384).
        return name == "drop" && !reply.contains_key("nIndexesWas") && !reply.contains_key("ns");
    }
    // A `renameCollection` that failed -- a source that does not exist, a
    // target that does, a rename to itself, a bad target name -- has the
    // command's own `admin.$cmd` for its namespace, as its log line does
    // (RM-378), and `admin` profiles no command: mongod 8.2.1 profiles it
    // nowhere (RM-479).
    if name == "renameCollection" {
        return true;
    }
    // A `dropIndexes` refused before it acquired its collection (a view, a
    // collection that does not exist) has no namespace to be profiled
    // under: mongod 8.2.11 profiles it nowhere (RM-485).
    if crate::opdebug::refused_before_acquiring(name, reply) {
        return true;
    }
    let code = reply.get_i32("code").unwrap_or(0);
    let msg = reply.get_str("errmsg").unwrap_or("");
    // `distinct` takes its collection before it parses its request, so a
    // field it refuses is profiled (measured 8.2.11, RM-607).
    if name == "distinct" {
        return false;
    }
    // Refusals mongod gives before it locks the database (so before it
    // profiles): a `createIndexes` spec it cannot read, a capped `create` without its
    // size, a write to a `system.` namespace it does not take, an `explain`
    // of a command it cannot explain (measured 8.2.11, RM-607).
    if matches!(
        (name, code),
        ("createIndexes", 9) | ("create", 72) | ("insert", 73) | ("explain", 20)
    ) {
        return true;
    }
    msg.starts_with("BSON field '")
        || msg.starts_with("Expected field ")
        || (matches!(code, 40323 | 40324) && !name.eq_ignore_ascii_case("findAndModify"))
        || (name == "getMore" && code == 43)
}

/// Finish profiling the operation `dispatch` ran: write its entry (or its
/// statements' entries) when the settings say so, and record whether a
/// filter wants its slow-query log line. `inner_n` is the reply's `n` before
/// an unacknowledged write zeroed it.
pub(crate) fn finish(
    name: &str,
    doc: &Document,
    inner_n: Option<i64>,
    reply: &Document,
    ctx: &mut CommandContext,
) {
    let statements = STATEMENTS.with(|s| s.borrow_mut().take());
    let modified = MODIFIED.with(|m| m.take());
    ctx.modified = modified;
    let noted_ns = NAMESPACE.with(|n| n.borrow_mut().take());
    let Some(mut pending) = ctx.profiling.take() else {
        return;
    };
    if !pending.reached
        || pending.existed
        || ctx.unacquired
        || refused_unprofiled(name, reply)
        || refused_remove(name, doc, reply, ctx)
    {
        return;
    }
    if let Some(ns) = noted_ns {
        pending.ns = ns;
    }
    // A read of a view that failed is filed under the collection beneath
    // the view, once it resolved it (RM-380).
    if !crate::util::reply_ok(reply) {
        if let Some(ns) = crate::opdebug::beneath_view(ctx, &pending.ns) {
            pending.ns = ns;
        }
    }
    // A time-series collection's DDL is filed under its buckets (RM-484).
    // And a `rawData` command's.
    if let Some((db, coll)) = pending.ns.split_once('.') {
        let raw = crate::raw_data::line_collection(ctx, name)
            .or_else(|| crate::raw_data::explained_count(ctx, doc));
        if let Some(buckets) = raw.or_else(|| crate::opdebug::buckets_of(ctx, name, db, coll)) {
            pending.ns = format!("{db}.{buckets}");
        }
    }
    let millis = pending.start.elapsed().as_millis() as i64;
    let who = Who::of(ctx);
    let mut logged = false;
    for statement in statements.unwrap_or_default() {
        let settings = if statement.db == pending.db {
            pending.settings.clone()
        } else {
            ctx.profiler.as_ref().and_then(|p| p.held(&statement.db))
        };
        if let Some(settings) = settings {
            let entry = statement.entry(&who);
            let matched = decide(&statement.db, &settings, &entry, statement.millis, ctx);
            logged |= matched && statement.db == pending.db;
        }
    }
    // `update` and `delete` have their statements' entries and none of
    // their own.
    if let (Some(settings), false) = (&pending.settings, matches!(name, "update" | "delete")) {
        let mut entry = doc! {
            "op": op_of(name, doc),
            "ns": pending.ns.clone(),
            "command": abbreviated(doc),
        };
        let ok = crate::util::reply_ok(reply);
        let exec = ctx.exec_stats.as_ref().filter(|_| ok);
        // A cursor's `getMore` names the command that opened it, and repeats
        // its plan (RM-023; measured 8.2.11, 2026-10-24).
        if let Some(command) = exec.and_then(|e| e.originating_command.as_ref()) {
            entry.insert("originatingCommand", abbreviated(command));
            // And has its `comment`, unless it has one of its own (measured
            // 8.2.11, 2027-01-01).
            if let (Some(comment), false) = (command.get("comment"), doc.contains_key("comment")) {
                let inherited = with_comment(doc.clone(), Some(comment));
                entry.insert("command", abbreviated(&inherited));
            }
        }
        if let Some(views) = &ctx.resolved_views {
            entry.insert("resolvedViews", views.clone());
        }
        outcome(name, doc, inner_n, modified, reply, ctx, &mut entry);
        entry.insert("responseLength", response_length(reply, ctx));
        entry.insert("protocol", if ctx.op_query { "op_query" } else { "op_msg" });
        entry.insert("millis", int32(millis));
        let summary = exec.and_then(|e| e.plan_summary.clone()).or_else(|| {
            if let Some(inner) = crate::opdebug::explained(doc) {
                return ok
                    .then(|| crate::opdebug::explained_plan(inner, reply, ctx).summary)
                    .flatten();
            }
            if !ok {
                if let Some((summary, _)) = crate::opdebug::failed_write_plan(name, doc, ctx) {
                    return Some(summary);
                }
            }
            (ok || failed_planned(name, ok, ctx))
                .then(|| {
                    let planned = crate::opdebug::planned_request(doc);
                    crate::explain::summary::plan_summary(&planned, ctx)
                })
                .flatten()
        });
        if let Some(summary) = summary {
            entry.insert("planSummary", summary);
        }
        execution(name, doc, reply, ok, ctx, &mut entry);
        // A `findAndModify`'s stages: its write's, over the read of its
        // document (RM-359).
        if let Some(run) = exec.and_then(|e| e.write_run.as_ref()) {
            if let Some(stages) = run.exec_stats(&find_and_modify_wrote(doc, reply, modified)) {
                entry.insert("execStats", stages);
            }
        }
        who.append(&mut entry);
        crate::opdebug::write_conflicts(&mut entry);
        let entry = crate::opdebug::reorder(entry, crate::opdebug::PROFILE_ORDER);
        logged |= decide(&pending.db, settings, &entry, millis, ctx);
    }
    if pending.settings.is_some_and(|s| s.filter.is_some()) {
        ctx.slow_log = Some(logged);
    }
}

/// What a `findAndModify`'s write did, from its reply: the document it
/// matched or removed, the one it upserted, and whether it handed one back.
fn find_and_modify_wrote(
    doc: &Document,
    reply: &Document,
    modified: Option<i64>,
) -> crate::explain::stream::Wrote {
    let last = reply.get_document("lastErrorObject").ok();
    let n = last
        .and_then(|l| l.get("n"))
        .and_then(crate::util::as_i64)
        .unwrap_or(0);
    let upserted = i64::from(last.is_some_and(|l| l.contains_key("upserted")));
    let returned = reply.get("value").is_some_and(|v| !matches!(v, Bson::Null));
    if doc.get_bool("remove").unwrap_or(false) {
        return crate::explain::stream::Wrote {
            deleted: n,
            returned,
            ..Default::default()
        };
    }
    let matched = n - upserted;
    crate::explain::stream::Wrote {
        matched,
        modified: modified.unwrap_or(matched),
        upserted,
        returned,
        ..Default::default()
    }
}

/// Whether `entry` is profiled in `db`, writing it when it is. Returns
/// whether a filter matched it (the slow-query log's decision when one is
/// set).
fn decide(
    db: &str,
    settings: &DbProfile,
    entry: &Document,
    millis: i64,
    ctx: &CommandContext,
) -> bool {
    // A filter that cannot be evaluated against the entry passes nothing,
    // and says why in the log.
    let matched = settings.filter.as_ref().map(|f| {
        f.matches(entry).unwrap_or_else(|e| {
            // mongod writes no line for a filter that throws, at its default
            // verbosity (measured 8.2.11, 2026-10-24).
            log::debug!("The profile filter could not be evaluated: {e}");
            false
        })
    });
    let profiled = match settings.level {
        2 => true,
        1 => matched.unwrap_or_else(|| {
            let worked = std::time::Duration::from_millis(millis.max(0) as u64);
            match &ctx.slow_ops {
                Some(slow) => slow.should_log(worked, rand::random::<f64>()),
                None => millis >= i64::from(crate::slowop::DEFAULT_SLOW_MS),
            }
        }),
        _ => false,
    };
    if profiled {
        write(ctx, db, entry);
    }
    matched.unwrap_or(false)
}

/// The profile entries written, and the operations whose entry could not be,
/// since the server started; and the entries being written now.
static WRITES: AtomicI64 = AtomicI64::new(0);
static ABANDONED: AtomicI64 = AtomicI64::new(0);
static WRITERS: AtomicI64 = AtomicI64::new(0);

/// `serverStatus.profiler`, in mongod's order.
pub(crate) fn server_status() -> Document {
    doc! {
        "totalWrites": WRITES.load(Relaxed),
        "activeWriters": WRITERS.load(Relaxed),
        "totalAbandonedWrites": ABANDONED.load(Relaxed),
        // No number of writers makes a database's entries be dropped here.
        "dbsPastThreshold": 0_i64,
    }
}

/// Write `entry` to its database's `system.profile`, creating it (capped,
/// 1 MB) when it is missing. A failure is logged, never the client's error:
/// the operation already succeeded or failed on its own.
fn write(ctx: &CommandContext, db: &str, entry: &Document) {
    let Some(storage) = ctx.storage.as_ref() else {
        return;
    };
    // `system.profile` is not replicated: mongod logs no entry for it and
    // writes it untimestamped (RM-746).
    let _unreplicated = storage.unreplicated();
    WRITERS.fetch_add(1, Relaxed);
    let result = (|| -> Result<(), String> {
        if !storage
            .collection_exists(db, PROFILE_COLLECTION)
            .map_err(|e| format!("{e:?}"))?
        {
            let options = doc! { "capped": true, "size": PROFILE_COLLECTION_BYTES };
            storage
                .create_collection_with_options(db, PROFILE_COLLECTION, &options)
                .map_err(|e| format!("{e:?}"))?;
        }
        let mut bytes = Vec::new();
        crate::bsondoc::write(entry, &mut bytes).map_err(|e| format!("{e:?}"))?;
        let (_, errors) = storage
            .insert(db, PROFILE_COLLECTION, vec![bytes], true)
            .map_err(|e| format!("{e:?}"))?;
        match errors.first() {
            Some(e) => Err(e.to_string()),
            None => Ok(()),
        }
    })();
    WRITERS.fetch_sub(1, Relaxed);
    match result {
        Ok(()) => {
            WRITES.fetch_add(1, Relaxed);
        }
        Err(e) => {
            ABANDONED.fetch_add(1, Relaxed);
            warn(ctx, entry, &e);
        }
    }
}

/// mongod's warning when an operation's profile entry cannot be written:
/// component `-`, id 20703, with the operation's namespace and the failure
/// (measured 8.2.11, 2026-10-24, through its `forceLockTimeoutForProfiler`
/// fail point).
fn warn(ctx: &CommandContext, entry: &Document, failure: &str) {
    let msg = "Caught Assertion while trying to profile operation";
    let attr = doc! {
        "operation": "msg",
        "namespace": entry.get_str("ns").unwrap_or_default(),
        "assertion": failure,
    };
    match &ctx.logs {
        Some(logs) => logs.log(
            crate::logbuf::LogEntry::new(
                "W",
                "-",
                20703,
                format!("conn{}", ctx.connection_id),
                msg,
            )
            .attr(attr),
        ),
        None => eprintln!("{msg}: {failure}"),
    }
}

/// What the operation did, from its reply, in mongod's field order.
fn outcome(
    name: &str,
    doc: &Document,
    inner_n: Option<i64>,
    modified: Option<i64>,
    reply: &Document,
    ctx: &CommandContext,
    entry: &mut Document,
) {
    let ok = crate::util::reply_ok(reply);
    if ok {
        let cursor = reply.get_document("cursor").ok();
        let cursor_id = cursor.and_then(|c| match c.get("id") {
            Some(Bson::Int64(n)) => Some(*n),
            Some(Bson::Int32(n)) => Some(i64::from(*n)),
            _ => None,
        });
        let returned = || -> i64 {
            if let Some(batch) = &ctx.pending_batch {
                return batch.batch.len() as i64;
            }
            cursor
                .and_then(|c| {
                    c.get_array("firstBatch")
                        .or_else(|_| c.get_array("nextBatch"))
                        .ok()
                })
                .map_or(0, |b| b.len() as i64)
        };
        let int = |d: &Document, k: &str| match d.get(k) {
            Some(Bson::Int32(n)) => i64::from(*n),
            Some(Bson::Int64(n)) => *n,
            Some(Bson::Double(n)) => *n as i64,
            _ => 0,
        };
        match name {
            "find" | "getMore" | "aggregate" if cursor.is_some() => {
                // `$out` replaced its target with what it wrote.
                if name == "aggregate" {
                    if let Some(written) = out_count(doc, ctx) {
                        entry.insert("ninserted", int32(written));
                    }
                }
                let id = cursor_id.unwrap_or(0);
                let requested = match doc.get("getMore") {
                    Some(Bson::Int64(n)) => *n,
                    _ => id,
                };
                if name == "getMore" || id != 0 {
                    entry.insert("cursorid", requested);
                }
                // What a streamed read examined for this batch.
                if let Some(e) = &ctx.exec_stats {
                    entry.insert(
                        "keysExamined",
                        crate::opdebug::append_number(e.keys_examined),
                    );
                    entry.insert(
                        "docsExamined",
                        crate::opdebug::append_number(e.docs_examined),
                    );
                }
                // A stage that spilled (RM-211): mongod 8.2.11 puts
                // `usedDisk` here and its `$group`'s spill counts after
                // `nreturned`. The counts are this server's own spills.
                let spilled = secantus_core::memlimit::report();
                if spilled.has_sort_stage {
                    entry.insert("hasSortStage", true);
                }
                if spilled.used_disk {
                    entry.insert("usedDisk", true);
                }
                // A `find` of a view or a time-series collection runs as an
                // `aggregate`, which counts no batches; a `getMore` of its
                // cursor counts one (measured 8.2.11, RM-380).
                let as_aggregate = name == "find"
                    && matches!(
                        crate::opdebug::collection_type(
                            ctx,
                            &ctx.db_name,
                            doc.get_str("find").unwrap_or("")
                        ),
                        "view" | "timeseries"
                    );
                if name != "aggregate" && !as_aggregate {
                    entry.insert("nBatches", 1_i32);
                }
                if id == 0 {
                    entry.insert("cursorExhausted", true);
                }
                // Unknown, where the pings that make it are not modelled
                // (RM-355).
                if let Some(yields) = secantus_core::deadline::reported_yields() {
                    entry.insert("numYield", int32(yields));
                }
                entry.insert("nreturned", int32(returned()));
                if spilled.sort_spills > 0 {
                    entry.insert("sortSpills", spilled.sort_spills);
                    entry.insert("sortSpilledBytes", spilled.sort_spilled_bytes);
                    entry.insert("sortSpilledRecords", spilled.sort_spilled_records);
                    entry.insert(
                        "sortSpilledDataStorageSize",
                        spilled.sort_spilled_data_storage_size,
                    );
                    entry.insert("sortTotalDataSizeBytes", spilled.sort_total_data_size);
                }
                if spilled.group_spills > 0 {
                    entry.insert("groupSpills", spilled.group_spills);
                    entry.insert("groupSpilledBytes", spilled.group_spilled_bytes);
                    entry.insert("groupSpilledRecords", spilled.group_spilled_records);
                    entry.insert(
                        "groupSpilledDataStorageSize",
                        spilled.group_spilled_data_storage_size,
                    );
                }
                return;
            }
            "insert" => {
                entry.insert(
                    "ninserted",
                    int32(inner_n.unwrap_or_else(|| int(reply, "n"))),
                );
            }
            "findAndModify" | "findandmodify" => {
                let last = reply.get_document("lastErrorObject").ok();
                let n = last.map_or(0, |l| int(l, "n"));
                if crate::util::truthy(doc.get("remove").unwrap_or(&Bson::Null)) {
                    entry.insert("ndeleted", int32(n));
                } else {
                    let upserted = last.is_some_and(|l| l.contains_key("upserted"));
                    entry.insert("nMatched", int32(if upserted { 0 } else { n }));
                    entry.insert("nModified", int32(modified.unwrap_or(0)));
                    entry.insert("nUpserted", i32::from(upserted));
                }
                entry.insert("numYield", int32(secantus_core::deadline::yields()));
                let found = !matches!(reply.get("value"), None | Some(Bson::Null));
                entry.insert("nreturned", i32::from(found));
                return;
            }
            "count" => {
                entry.insert("numYield", int32(secantus_core::deadline::yields()));
                entry.insert("nreturned", 1_i32);
                return;
            }
            "distinct" => {
                entry.insert("numYield", int32(secantus_core::deadline::yields()));
                let values = reply.get_array("values").map_or(0, |v| v.len() as i64);
                entry.insert("nreturned", int32(values));
                return;
            }
            _ => {}
        }
        entry.insert("numYield", int32(secantus_core::deadline::yields()));
        return;
    }
    entry.insert("numYield", int32(secantus_core::deadline::yields()));
    failure(reply, entry);
}

/// What the entry says of how the operation ran (RM-023), as its
/// `Slow query` line does (`slowop::read_attributes`): what its read
/// examined, the index keys its writes inserted and deleted, the time it
/// spent planning, the locks it took -- with the global IS mongod takes to
/// read its storage statistics when it writes the line too -- its read and
/// write concern, and WiredTiger's statistics for its sessions. Placed in
/// mongod's order by `opdebug::PROFILE_ORDER`.
fn execution(
    name: &str,
    doc: &Document,
    reply: &Document,
    ok: bool,
    ctx: &CommandContext,
    entry: &mut Document,
) {
    if let Some(shape) = crate::query_shape::hash(&ctx.db_name, doc) {
        entry.insert("queryShapeHash", shape);
    }
    if let (true, Some(e)) = (ok, &ctx.exec_stats) {
        entry.insert(
            "keysExamined",
            crate::opdebug::append_number(e.keys_examined),
        );
        entry.insert(
            "docsExamined",
            crate::opdebug::append_number(e.docs_examined),
        );
        // A `distinct` of a view ran an aggregation whose cursor it read to
        // the end (RM-493; measured 8.2.11).
        if e.exhausted {
            entry.insert("cursorExhausted", true);
        }
        if let Some(stages) = &e.exec_stages {
            entry.insert("execStats", stages.clone());
        }
    }
    if ok {
        crate::slowop::spills(
            ctx.exec_stats.as_ref().is_some_and(|e| e.has_sort_stage),
            entry,
        );
        // An explain never says that it sorted (measured 8.2.11).
        if crate::opdebug::explained(doc).is_some() {
            entry.remove("hasSortStage");
        }
    }
    if ok {
        let shaped = crate::opdebug::planned_request(doc);
        let planned = ctx
            .exec_stats
            .as_ref()
            .and_then(|e| e.originating_command.as_ref())
            .unwrap_or(shaped.as_ref());
        let info = match crate::opdebug::explained(doc) {
            Some(inner) => crate::opdebug::explained_plan(inner, reply, ctx),
            None => crate::explain::summary::plan_info(planned, ctx),
        };
        if let Some((shape, key)) = info.hashes {
            entry.insert("planCacheShapeHash", shape.clone());
            entry.insert("queryHash", shape);
            entry.insert("planCacheKey", key);
        }
        if let (Some(framework), false) =
            (info.framework, name.eq_ignore_ascii_case("findAndModify"))
        {
            entry.insert("queryFramework", framework);
        }
    } else if let Some((_, hashes)) = crate::opdebug::failed_write_plan(name, doc, ctx) {
        if let Some((shape, key)) = hashes {
            entry.insert("planCacheShapeHash", shape.clone());
            entry.insert("queryHash", shape);
            entry.insert("planCacheKey", key);
        }
    } else if failed_planned(name, ok, ctx) {
        let shaped = crate::opdebug::planned_request(doc);
        if let Some(framework) = crate::explain::summary::plan_info(shaped.as_ref(), ctx).framework
        {
            entry.insert("queryFramework", framework);
        }
    }
    if let Some(c) = ctx.op_counts.as_ref().filter(|_| ok) {
        if let Some(n) = c.keys_inserted {
            entry.insert("keysInserted", n);
        }
        if let Some(n) = c.keys_deleted {
            entry.insert("keysDeleted", n);
        }
    }
    if let Some(micros) = crate::opdebug::oplog_slot_micros(ctx.op_counts.as_ref()) {
        entry.insert("totalOplogSlotDurationMicros", micros);
    }
    if let Some(micros) = crate::opdebug::failed_planning(name, reply, ctx) {
        entry.insert("planningTimeMicros", micros);
    }
    if ok
        && matches!(
            name,
            "find"
                | "aggregate"
                | "count"
                | "distinct"
                | "findAndModify"
                | "findandmodify"
                | "explain"
        )
    {
        let in_no_time = name.eq_ignore_ascii_case("findAndModify").then_some(0);
        if let Some(micros) = ctx.planning_micros.or(in_no_time) {
            entry.insert("planningTimeMicros", micros);
        }
    }
    // A transaction's command reads its storage statistics under the
    // transaction's locks, and counts only what it took (RM-357).
    let locks = match crate::lock_manager::transaction_command_locks() {
        Some(locks) => locks,
        None => {
            let mut locks = ctx.op_locks.clone().unwrap_or_default();
            // The global IS is the one mongod takes to read the operation's
            // storage statistics for its `Slow query` line, and only when
            // that line is written (measured 8.2.11: RM-977 for the writes,
            // 2027-01-01 for the reads).
            if crate::lock_manager::took_global() && command_line_logged(ctx, entry) {
                bump_global_is(&mut locks);
            }
            locks
        }
    };
    // Flow control holds back writes only: an operation that took no
    // ticket has `{}`.
    if let Some(fc) = crate::opdebug::flow_control(ctx.flow_control_tickets) {
        entry.insert("flowControl", fc);
    } else if !crate::opdebug::wrote(&locks) && !crate::takes_default_write_concern(name, doc) {
        entry.insert("flowControl", Document::new());
    }
    entry.insert("locks", locks);
    let replicated = ctx.replica_set_name.is_some();
    if replicated {
        entry.insert("readConcern", crate::opdebug::read_concern(doc));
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
        _ => crate::opdebug::takes_write_concern(name).then_some(doc),
    };
    if let Some(origin) = concerned.filter(|o| replicated && crate::opdebug::has_write_concern(o)) {
        entry.insert("writeConcern", crate::opdebug::write_concern(origin, ctx));
    }
    if let Some(ms) = ctx.write_concern_wait {
        entry.insert("waitForWriteConcernDuration", ms);
    }
    if let Some(n) = ctx.cpu_nanos {
        entry.insert("cpuNanos", n);
    }
    // mongod reads them for the operation's `Slow query` line: an entry has
    // them only when that is written too (measured 8.2.11, 2027-01-02).
    if let (Some(storage), true) = (
        crate::opdebug::storage_section(ctx.op_counts.as_ref(), Some(&ctx.execution_admission)),
        command_line_logged(ctx, entry),
    ) {
        entry.insert("storage", storage);
    }
}

/// An `aggregate` that failed after its pipeline parsed and was optimized:
/// mongod had planned it, and its entry still names the plan and engine
/// (measured 8.2.11, 2026-12-01; RM-986).
fn failed_planned(name: &str, ok: bool, ctx: &CommandContext) -> bool {
    !ok && name.eq_ignore_ascii_case("aggregate") && ctx.pipeline_optimized
}

/// One more global IS in an operation's `locks`: the lock mongod takes to
/// read the operation's storage statistics, which its profile entry counts
/// and its `Slow query` line does not (measured 8.2.11: a `find`'s line
/// has `Global: {r: 1}`, its entry `{r: 2}`), when the operation took the
/// global lock at all (`killCursors`'s are `{}` in both).
/// Whether the running command's `Slow query` line is written, decided
/// here once (it samples) and kept for the server, which writes the line
/// (RM-977). `entry` holds the profile entry's `millis`.
fn command_line_logged(ctx: &CommandContext, entry: &Document) -> bool {
    if let Some(decided) = ctx.slow_sampled.get() {
        return decided;
    }
    let millis = entry.get_i32("millis").unwrap_or(0).max(0) as u64;
    let worked = std::time::Duration::from_millis(millis).saturating_sub(ctx.awaited.get());
    let logged = ctx.parsed
        && match &ctx.slow_ops {
            Some(slow) => {
                worked.as_millis() >= slow.slow_ms().max(0) as u128
                    && slow.should_log(worked, rand::random::<f64>())
            }
            None => worked.as_millis() >= crate::slowop::DEFAULT_SLOW_MS as u128,
        };
    ctx.slow_sampled.set(Some(logged));
    logged
}

fn bump_global_is(locks: &mut Document) {
    let global = match locks.get_document_mut("Global") {
        Ok(g) => g,
        Err(_) => {
            // mongod's order puts the global lock after the replication
            // state transition lock and before the rest.
            let mut out = Document::new();
            let mut placed = false;
            for (k, v) in std::mem::take(locks) {
                if !placed
                    && !matches!(
                        k.as_str(),
                        "MultiDocumentTransactionsBarrier" | "ReplicationStateTransition"
                    )
                {
                    out.insert("Global", doc! { "acquireCount": { "r": 1_i64 } });
                    placed = true;
                }
                out.insert(k, v);
            }
            if !placed {
                out.insert("Global", doc! { "acquireCount": { "r": 1_i64 } });
            }
            *locks = out;
            return;
        }
    };
    let counts = match global.get_document_mut("acquireCount") {
        Ok(c) => c,
        Err(_) => return,
    };
    let r = counts.get_i64("r").unwrap_or(0) + 1;
    // `r` is the weakest mode and comes first.
    let mut out = doc! { "r": r };
    for (k, v) in std::mem::take(counts) {
        if k != "r" {
            out.insert(k, v);
        }
    }
    *counts = out;
}

/// How many documents an `$out` left in its target, which it replaced.
fn out_count(doc: &Document, ctx: &CommandContext) -> Option<i64> {
    let spec = last_stage(doc, "$out")?;
    let (db, coll) = crate::aggregate::out_target(Some(spec), &ctx.db_name).ok()?;
    let storage = ctx.storage.as_ref()?;
    storage
        .count_matching(&db, &coll, &Document::new())
        .ok()
        .map(|n| n as i64)
}

/// The most of a command an entry holds as a document (mongod's 50 KB).
const MAX_COMMAND_BYTES: usize = 50 * 1024;

/// A command as an entry holds it: itself, or past 50 KB mongod's
/// abbreviated rendering of it, `{$truncated: "...", comment}` (strings of
/// 160 characters or more cut to 150, the whole cut to 50 KB).
fn abbreviated(command: &Document) -> Document {
    let size = crate::bsondoc::to_vec(command).map_or(0, |b| b.len());
    if size <= MAX_COMMAND_BYTES {
        return command.clone();
    }
    let mut text = render(&Bson::Document(command.clone()));
    if text.len() > MAX_COMMAND_BYTES {
        let mut cut = MAX_COMMAND_BYTES - 3;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str("...");
    }
    let mut out = doc! { "$truncated": text };
    if let Some(comment) = command.get("comment") {
        out.insert("comment", comment.clone());
    }
    out
}

/// mongod's abbreviated rendering of a value (its `toString`).
fn render(value: &Bson) -> String {
    match value {
        Bson::String(s) if s.len() + 1 > 160 => {
            let mut cut = 150;
            while !s.is_char_boundary(cut) {
                cut -= 1;
            }
            format!("\"{}...\"", &s[..cut])
        }
        Bson::Document(d) if !d.is_empty() => format!(
            "{{ {} }}",
            d.iter()
                .map(|(k, v)| format!("{k}: {}", render(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Bson::Array(a) if !a.is_empty() => format!(
            "[ {} ]",
            a.iter().map(render).collect::<Vec<_>>().join(", ")
        ),
        other => secantus_core::query::bson_value_repr(other),
    }
}

/// mongod keeps its counts and times as 32-bit integers.
fn int32(n: i64) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// mongod's error fields: `ok: 0`, `errMsg`, `errName`, `errCode`.
fn failure(reply: &Document, entry: &mut Document) {
    entry.insert("ok", 0.0);
    entry.insert("errMsg", reply.get_str("errmsg").unwrap_or(""));
    let code = reply.get_i32("code").unwrap_or(0);
    let name = match reply.get_str("codeName") {
        Ok(name) => name.to_string(),
        Err(_) => crate::mongod_codes::code_name(code)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Location{code}")),
    };
    entry.insert("errName", name);
    entry.insert("errCode", code);
}

/// The size of the reply on the wire: the frame's header and sections around
/// the reply document, the cursor batch included.
fn response_length(reply: &Document, ctx: &CommandContext) -> i32 {
    let body = crate::bsondoc::to_vec(reply).map_or(0, |b| b.len());
    let batch = ctx.pending_batch.as_ref().map_or(0, |pending| {
        // The batch is an array element of the reply's `cursor`.
        let items: usize = pending
            .batch
            .iter()
            .enumerate()
            .map(|(i, blob)| 2 + i.to_string().len() + blob.len())
            .sum();
        2 + pending.batch_field.len() + 4 + items + 1
    });
    // OP_MSG: 16-byte header, 4 flag bytes, a section-kind byte. OP_REPLY:
    // 16-byte header, then flags, cursor id, starting point and count.
    let frame = if ctx.op_query { 36 } else { 21 };
    (frame + body + batch) as i32
}

/// Who ran the operation, as the entry's last fields.
struct Who {
    client: String,
    app_name: Option<String>,
    users: Vec<(String, String)>,
}

impl Who {
    fn of(ctx: &CommandContext) -> Self {
        let auth = ctx.conn_auth.as_ref().and_then(|a| a.lock().ok());
        let peer = auth
            .as_ref()
            .and_then(|a| a.peer_address.clone())
            .unwrap_or_default();
        // mongod gives the client's address without its port.
        let client = match peer.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string(),
            _ => peer,
        };
        let app_name = auth.as_ref().and_then(|a| {
            a.client_metadata
                .as_ref()?
                .get_document("application")
                .ok()?
                .get_str("name")
                .ok()
                .map(str::to_string)
        });
        let users = auth.map(|a| a.authenticated.clone()).unwrap_or_default();
        Who {
            client,
            app_name,
            users,
        }
    }

    fn append(&self, entry: &mut Document) {
        entry.insert("ts", bson::DateTime::now());
        entry.insert("client", self.client.clone());
        if let Some(app) = &self.app_name {
            entry.insert("appName", app.clone());
        }
        let all: Vec<Bson> = self
            .users
            .iter()
            .map(|(db, user)| Bson::Document(doc! {"user": user.clone(), "db": db.clone()}))
            .collect();
        entry.insert("allUsers", all);
        let user = self
            .users
            .first()
            .map_or(String::new(), |(db, user)| format!("{user}@{db}"));
        entry.insert("user", user);
    }
}

/// One statement of a profiled `update` or `delete` that ran.
struct Statement {
    db: String,
    ns: String,
    op: &'static str,
    command: Document,
    outcome: StatementOutcome,
    millis: i64,
    /// What the statement counted as it ran, and what it ran under
    /// (RM-023): placed by `opdebug`'s orders.
    ran: Ran,
}

/// How a statement ran, as its line and entry report it.
#[derive(Default)]
struct Ran {
    plan_summary: Option<String>,
    /// It sorted in memory.
    sorted: bool,
    planning_micros: Option<i64>,
    examined: Option<(i64, i64)>,
    keys_inserted: Option<i64>,
    keys_deleted: Option<i64>,
    /// How long the statement held oplog slots open (RM-361).
    oplog_slot_micros: i64,
    /// The command's locks so far: a statement's are its command's, which
    /// mongod's statement lines print as they stand.
    locks: Document,
    /// A transaction's statement's entry's `locks`, which counts what the
    /// statement took (RM-357), where its line prints the transaction's
    /// running totals above (RM-715).
    entry_locks: Option<Document>,
    /// Outside a transaction, the statement's entry's `locks`: what it took
    /// since it started (RM-1083). `None` where the entry prints `locks`.
    own_locks: Option<Document>,
    /// The command's flow control tickets so far, as its locks.
    flow_control: i64,
    took_global: bool,
    /// The plan cache key's hashes, where mongod keys the statement's query.
    hashes: Option<(String, String)>,
    read_concern: Option<Document>,
    /// The thread's CPU time over the statement, where it can be read.
    cpu_nanos: Option<i64>,
    storage: Option<Document>,
    remote: Option<String>,
    /// Its plan's stages, as they ran (`execStats`, RM-359).
    exec_stats: Option<Document>,
    /// How its read chose its plan: mongod prints `fromMultiPlanner` /
    /// `fromPlanCache` on a write's statement line, not its command's
    /// (measured 8.2.11, RM-901).
    planned: Option<crate::opdebug::Planned>,
}

enum StatementOutcome {
    Updated {
        matched: i64,
        modified: i64,
        upserted: i64,
    },
    Deleted(i64),
    Failed(Document),
}

impl Statement {
    /// The statement's `Slow query` line, before its duration: mongod's
    /// attributes for a write statement, in its order (measured 8.2.11,
    /// 2026-10-27).
    fn log_attributes(&self) -> Document {
        let mut attr = doc! {
            "type": self.op,
            "isFromUserConnection": true,
            "ns": self.ns.clone(),
            // A write acquires its namespace as a collection: mongod names
            // it by its name alone, `normal` for a view or a time-series
            // collection too (measured 8.2.11, RM-380).
            "collectionType": (self.ns.split_once('.'))
                .and_then(|(db, coll)| crate::opdebug::namespace_kind(db, coll))
                .unwrap_or("normal"),
            "command": self.command.clone(),
        };
        self.counts(&mut attr);
        match &self.outcome {
            StatementOutcome::Updated {
                matched,
                modified,
                upserted,
            } => {
                attr.insert("nMatched", *matched);
                attr.insert("nModified", *modified);
                attr.insert("nUpserted", *upserted);
            }
            StatementOutcome::Deleted(n) => {
                attr.insert("ndeleted", *n);
            }
            StatementOutcome::Failed(error) => {
                let reply = doc! {
                    "errmsg": error.get_str("errmsg").unwrap_or(""),
                    "code": error.get_i32("code").unwrap_or(0),
                };
                crate::slowop::failure(&reply, &mut attr);
            }
        }
        // mongod prints each flag only when it is true.
        if let Some(planned) = self.ran.planned {
            if planned.from_multi_planner {
                attr.insert("fromMultiPlanner", true);
            }
            if planned.from_plan_cache {
                attr.insert("fromPlanCache", true);
            }
        }
        attr.insert("numYields", secantus_core::deadline::yields());
        attr.insert("locks", self.ran.locks.clone());
        if let Some(fc) = crate::opdebug::flow_control(self.ran.flow_control) {
            attr.insert("flowControl", fc);
        }
        if let Some(rc) = &self.ran.read_concern {
            attr.insert("readConcern", rc.clone());
        }
        if let Some(n) = self.ran.cpu_nanos {
            attr.insert("cpuNanos", n);
        }
        if let Some(storage) = &self.ran.storage {
            attr.insert("storage", storage.clone());
        }
        if let Some(remote) = &self.ran.remote {
            attr.insert("remote", remote.clone());
        }
        crate::opdebug::reorder(attr, crate::opdebug::LINE_ORDER)
    }

    /// What the statement's plan was and examined, and the index keys it
    /// inserted and deleted.
    fn counts(&self, out: &mut Document) {
        let failed = matches!(self.outcome, StatementOutcome::Failed(_));
        if let Some(summary) = &self.ran.plan_summary {
            out.insert("planSummary", summary.clone());
        }
        if let Some(micros) = self.ran.planning_micros {
            out.insert("planningTimeMicros", micros);
        }
        if let Some((shape, key)) = &self.ran.hashes {
            out.insert("planCacheShapeHash", shape.clone());
            out.insert("queryHash", shape.clone());
            out.insert("planCacheKey", key.clone());
        }
        if let (Some((keys, docs)), false) = (self.ran.examined, failed) {
            out.insert("keysExamined", crate::opdebug::append_number(keys));
            out.insert("docsExamined", crate::opdebug::append_number(docs));
        }
        if self.ran.sorted && !failed {
            out.insert("hasSortStage", true);
        }
        if self.ran.oplog_slot_micros > 0 {
            out.insert(
                "totalOplogSlotDurationMicros",
                crate::opdebug::append_number(self.ran.oplog_slot_micros),
            );
        }
        if !failed {
            if let Some(n) = self.ran.keys_inserted {
                out.insert("keysInserted", n);
            }
            if let Some(n) = self.ran.keys_deleted {
                out.insert("keysDeleted", n);
            }
        }
        crate::opdebug::write_conflicts(out);
    }

    fn entry(&self, who: &Who) -> Document {
        let mut entry =
            doc! { "op": self.op, "ns": self.ns.clone(), "command": abbreviated(&self.command) };
        self.counts(&mut entry);
        match &self.outcome {
            StatementOutcome::Updated {
                matched,
                modified,
                upserted,
            } => {
                entry.insert("nMatched", int32(*matched));
                entry.insert("nModified", int32(*modified));
                entry.insert("nUpserted", int32(*upserted));
                entry.insert("numYield", int32(secantus_core::deadline::yields()));
            }
            StatementOutcome::Deleted(n) => {
                entry.insert("ndeleted", int32(*n));
                entry.insert("numYield", int32(secantus_core::deadline::yields()));
            }
            StatementOutcome::Failed(error) => {
                entry.insert("numYield", int32(secantus_core::deadline::yields()));
                let reply = doc! {
                    "errmsg": error.get_str("errmsg").unwrap_or(""),
                    "code": error.get_i32("code").unwrap_or(0),
                };
                failure(&reply, &mut entry);
            }
        }
        let locks = match &self.ran.entry_locks {
            Some(locks) => locks.clone(),
            None => {
                let mut locks = self
                    .ran
                    .own_locks
                    .clone()
                    .unwrap_or_else(|| self.ran.locks.clone());
                if self.ran.took_global {
                    bump_global_is(&mut locks);
                }
                locks
            }
        };
        entry.insert("locks", locks);
        if let Some(fc) = crate::opdebug::flow_control(self.ran.flow_control) {
            entry.insert("flowControl", fc);
        }
        if let Some(rc) = &self.ran.read_concern {
            entry.insert("readConcern", rc.clone());
        }
        if let Some(n) = self.ran.cpu_nanos {
            entry.insert("cpuNanos", n);
        }
        if let Some(storage) = &self.ran.storage {
            entry.insert("storage", storage.clone());
        }
        entry.insert("millis", int32(self.millis));
        if let Some(stages) = &self.ran.exec_stats {
            entry.insert("execStats", stages.clone());
        }
        who.append(&mut entry);
        crate::opdebug::reorder(entry, crate::opdebug::PROFILE_ORDER)
    }
}

impl StatementOutcome {
    /// What the statement's write stage did; none for one that failed.
    fn wrote(&self) -> Option<crate::explain::stream::Wrote> {
        match self {
            StatementOutcome::Updated {
                matched,
                modified,
                upserted,
            } => Some(crate::explain::stream::Wrote {
                matched: *matched,
                modified: *modified,
                upserted: *upserted,
                ..Default::default()
            }),
            StatementOutcome::Deleted(n) => Some(crate::explain::stream::Wrote {
                deleted: *n,
                ..Default::default()
            }),
            StatementOutcome::Failed(_) => None,
        }
    }
}

/// The running tally of a write command's statements, kept by the `update`
/// and `delete` handlers; it does nothing unless the command is profiled.
/// A statement is opened when it starts to execute (one refused before that
/// is not profiled, as on mongod) and closed by the next one or the end.
pub(crate) struct Statements<'a> {
    armed: bool,
    /// The command is profiled, so each statement gets an entry.
    profiled: bool,
    open: Option<Open>,
    storage: Option<&'a dyn crate::storage::Storage>,
    read_concern: Document,
    /// The command's planning time when the statement now running began:
    /// it plans before it opens.
    planning_mark: Option<std::time::Duration>,
    /// The command's `comment`, which mongod shows last in each statement
    /// it logs and profiles (measured 8.2.11, RM-581).
    comment: Option<Bson>,
    /// The operation's locks when the next statement starts: the command's
    /// start, then the end of each statement's profile write (RM-1083).
    lock_base: crate::lock_manager::OperationLockBase,
    request: &'a Document,
    /// The statement now being read, until it opens.
    reading: Option<Reading<'a>>,
}

/// A statement that has not started to execute: one refused meanwhile has a
/// `Slow query` line and no profile entry.
struct Reading<'a> {
    db: &'a str,
    coll: &'a str,
    op: &'static str,
    spec: &'a Document,
    errors: usize,
}

struct Open {
    db: String,
    coll: String,
    op: &'static str,
    command: Document,
    start: Instant,
    n: i64,
    modified: i64,
    upserted: usize,
    errors: usize,
    /// The command's planning time, and the store's counts, as they stood
    /// when the statement started: its own are what it adds.
    planning: Option<std::time::Duration>,
    counts: Option<crate::storage::OperationCounts>,
    /// The thread's CPU clock when the statement started.
    cpu: Option<i64>,
    /// The operation's locks when the statement started, before its write
    /// round: its profile entry counts what it took since (RM-1083).
    locks: crate::lock_manager::OperationLockBase,
}

/// What the statement running on this thread's plan was and examined
/// (RM-023), noted by the write as it selects its documents.
#[derive(Clone, Default)]
pub(crate) struct StatementExec {
    pub summary: Option<String>,
    pub keys_examined: i64,
    pub docs_examined: i64,
    /// The read of its documents, which its `execStats` completes.
    pub run: Option<crate::explain::stream::WriteRun>,
}

thread_local! {
    static STATEMENT_EXEC: RefCell<Option<StatementExec>> = const { RefCell::new(None) };
}

/// The running statement's plan and what it examined.
pub(crate) fn note_statement_exec(exec: StatementExec) {
    // `metrics.queryExecutor` counts each statement's (RM-846).
    crate::query_executor::add_examined(exec.keys_examined, exec.docs_examined);
    STATEMENT_EXEC.with(|s| *s.borrow_mut() = Some(exec));
}

/// The statement [`note_statement_exec`] noted read on, or again, after the
/// document it was to write changed under it, and examined these too.
pub(crate) fn note_examined_more(keys: i64, docs: i64) {
    crate::query_executor::add_examined(keys, docs);
    STATEMENT_EXEC.with(|s| {
        if let Some(exec) = s.borrow_mut().as_mut() {
            exec.keys_examined += keys;
            exec.docs_examined += docs;
        }
    });
}

impl<'a> Statements<'a> {
    pub(crate) fn start(
        storage: Option<&'a dyn crate::storage::Storage>,
        request: &'a Document,
    ) -> Self {
        let profiled = STATEMENTS.with(|s| s.borrow().is_some());
        Statements {
            // A statement is timed when it is profiled or may be logged as
            // slow (`slowop::statement`).
            armed: profiled || crate::slowop::armed(),
            profiled,
            open: None,
            storage,
            read_concern: crate::opdebug::read_concern(request),
            comment: request.get("comment").cloned(),
            planning_mark: crate::explain::planning_spent(),
            lock_base: crate::lock_manager::first_statement_lock_base(),
            request,
            reading: None,
        }
    }

    /// The statement `spec` of `db.coll` is next, `errors` of the command's
    /// statements having failed before it.
    pub(crate) fn reading(
        &mut self,
        db: &'a str,
        coll: &'a str,
        op: &'static str,
        spec: &'a Document,
        errors: usize,
    ) {
        self.reading = self.armed.then_some(Reading {
            db,
            coll,
            op,
            spec,
            errors,
        });
    }

    fn open(&mut self, open: Open) {
        self.reading = None;
        self.open = Some(open);
    }

    /// The update statement `spec` of `db.coll` starts to execute, with the
    /// command's tallies as they stand.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update(
        &mut self,
        db: &str,
        coll: &str,
        spec: &Document,
        n: i32,
        modified: i32,
        upserted: usize,
        errors: usize,
    ) {
        if self.armed {
            let counts = self.storage.as_ref().and_then(|s| s.operation_counts());
            self.open(Open {
                db: db.to_string(),
                coll: coll.to_string(),
                op: "update",
                command: with_comment(update_statement(spec), self.comment.as_ref()),
                start: Instant::now(),
                n: i64::from(n),
                modified: i64::from(modified),
                upserted,
                errors,
                planning: self.planning_mark,
                counts,
                cpu: crate::opdebug::thread_cpu_nanos(),
                locks: self.lock_base.clone(),
            });
        }
    }

    /// The delete statement `spec` of `db.coll` starts to execute.
    pub(crate) fn delete(&mut self, db: &str, coll: &str, spec: &Document, n: i32, errors: usize) {
        if self.armed {
            let counts = self.storage.as_ref().and_then(|s| s.operation_counts());
            self.open(Open {
                db: db.to_string(),
                coll: coll.to_string(),
                op: "remove",
                command: with_comment(delete_statement(spec), self.comment.as_ref()),
                start: Instant::now(),
                n: i64::from(n),
                modified: 0,
                upserted: 0,
                errors,
                planning: self.planning_mark,
                counts,
                cpu: crate::opdebug::thread_cpu_nanos(),
                locks: self.lock_base.clone(),
            });
        }
    }

    /// How the open statement ran: what it counted since it started, the
    /// command's locks and storage statistics so far.
    fn ran(&self, open: &Open, outcome: &StatementOutcome) -> Ran {
        let since = |now: Option<i64>, then: Option<i64>| now.map(|a| a - then.unwrap_or(0));
        let now = self.storage.as_ref().and_then(|s| s.operation_counts());
        // A transaction's statement takes what its transaction counted in
        // the engine since the last statement did, and its command keeps
        // none of it (RM-385).
        let taken = self
            .storage
            .as_ref()
            .and_then(|s| s.take_transaction_counts());
        let statement = match (now, taken) {
            (Some(n), Some(t)) => Some(n.plus_engine(&t)),
            (n, t) => n.or(t),
        };
        let then = open.counts;
        // One the planner refused has no plan, and so no key.
        let planned = !matches!(outcome, StatementOutcome::Failed(e) if planner_refused(e));
        let exec = STATEMENT_EXEC.with(|s| s.borrow_mut().take()).or_else(|| {
            if !planned {
                return None;
            }
            // A write to a collection that is not there reads nothing.
            let there = self.storage?.collection_exists(&open.db, &open.coll);
            (!there.unwrap_or(true)).then(|| StatementExec {
                summary: Some("EOF".to_string()),
                ..Default::default()
            })
        });
        let planning = match (crate::explain::planning_spent(), open.planning) {
            (Some(a), b) if Some(a) != b => Some((a - b.unwrap_or_default()).as_micros() as i64),
            // A write of a collection that is not there is planned in no time.
            _ => (!planned
                || exec
                    .as_ref()
                    .is_some_and(|e| e.summary.as_deref() == Some("EOF")))
            .then_some(0),
        };
        let entry_locks = crate::lock_manager::transaction_statement_locks();
        let in_txn = entry_locks.is_some();
        let locks = crate::lock_manager::operation_locks(false);
        let own_locks = (!in_txn).then(|| crate::lock_manager::operation_locks_since(&open.locks));
        // The statement's query keys the plan cache as a `find` of it does.
        let hashes = self.storage.filter(|_| planned).and_then(|s| {
            let mut query = doc! { "find": open.coll.clone(), "filter": open.command.get("q").cloned().unwrap_or(Bson::Document(Document::new())) };
            for key in ["hint", "collation"] {
                if let Some(v) = open.command.get(key) {
                    query.insert(key, v.clone());
                }
            }
            crate::explain::summary::plan_info_in(s, &open.db, &query).hashes
        });
        Ran {
            hashes,
            plan_summary: exec.as_ref().and_then(|e| e.summary.clone()),
            sorted: false,
            planning_micros: planning,
            examined: exec.as_ref().map(|e| (e.keys_examined, e.docs_examined)),
            keys_inserted: since(
                now.and_then(|c| c.keys_inserted),
                then.and_then(|c| c.keys_inserted),
            ),
            keys_deleted: since(
                now.and_then(|c| c.keys_deleted),
                then.and_then(|c| c.keys_deleted),
            ),
            oplog_slot_micros: now.map_or(0, |c| c.oplog_slot_micros)
                - then.map_or(0, |c| c.oplog_slot_micros),
            locks,
            entry_locks,
            own_locks,
            flow_control: crate::lock_manager::flow_control_tickets(),
            took_global: crate::lock_manager::took_global() && !in_txn,
            read_concern: crate::slowop::replicated().then(|| self.read_concern.clone()),
            // A statement's CPU time, as its command's: where mongod reads
            // a thread's CPU clock, Linux (measured 8.2.12).
            cpu_nanos: open
                .cpu
                .zip(crate::opdebug::thread_cpu_nanos())
                .map(|(a, b)| b - a),
            storage: crate::opdebug::storage_section(
                statement.as_ref(),
                crate::lock_manager::execution_admission().as_deref(),
            ),
            remote: crate::slowop::remote(),
            exec_stats: exec
                .as_ref()
                .and_then(|e| e.run.as_ref())
                .zip(outcome.wrote())
                .and_then(|(run, wrote)| run.exec_stats(&wrote)),
            planned: None,
        }
    }

    /// Close the open statement, if any, against the tallies now.
    pub(crate) fn close(&mut self, n: i32, modified: i32, upserted: usize, errors: &[Bson]) {
        // A retryable statement keeps its session's row before it ends.
        if let Some(storage) = self.storage {
            crate::session::keep_statement_row(storage);
        }
        // How the statement's read chose its plan is the statement's, never
        // its command's or the next statement's (RM-901).
        let planned = crate::opdebug::take_planned();
        let sorted = secantus_core::memlimit::take_statement_sort();
        let reading = self.reading.take();
        let refused = reading
            .filter(|r| errors.len() > r.errors)
            .zip(errors.last().and_then(Bson::as_document));
        // One the planner refused had started to execute.
        let planning = refused.as_ref().filter(|(_, e)| planner_refused(e));
        let open = self.open.take().or_else(|| {
            planning.map(|(r, _)| Open {
                db: r.db.to_string(),
                coll: r.coll.to_string(),
                op: r.op,
                command: with_comment(
                    if r.op == "update" {
                        update_statement(r.spec)
                    } else {
                        delete_statement(r.spec)
                    },
                    self.comment.as_ref(),
                ),
                start: Instant::now(),
                n: 0,
                modified: 0,
                upserted: 0,
                errors: r.errors,
                planning: self.planning_mark,
                counts: self.storage.as_ref().and_then(|s| s.operation_counts()),
                cpu: crate::opdebug::thread_cpu_nanos(),
                locks: self.lock_base.clone(),
            })
        });
        let Some(open) = open else {
            // What a statement that never opened noted is not the next's.
            STATEMENT_EXEC.with(|s| *s.borrow_mut() = None);
            if let Some((r, error)) = refused {
                crate::lock_manager::statement_done();
                refused_statement(r.db, r.coll, r.op, r.spec, error, self.request, false);
                self.lock_base = crate::lock_manager::operation_lock_base();
            }
            self.planning_mark = crate::explain::planning_spent();
            return;
        };
        // mongod's statement lets its locks go before it writes its line.
        crate::lock_manager::statement_done();
        let outcome = if errors.len() > open.errors {
            StatementOutcome::Failed(
                errors
                    .last()
                    .and_then(Bson::as_document)
                    .cloned()
                    .unwrap_or_default(),
            )
        } else if open.op == "remove" {
            StatementOutcome::Deleted(i64::from(n) - open.n)
        } else {
            let upserted = (upserted - open.upserted) as i64;
            StatementOutcome::Updated {
                matched: i64::from(n) - open.n - upserted,
                modified: i64::from(modified) - open.modified,
                upserted,
            }
        };
        let worked = open.start.elapsed();
        // What a statement that is neither logged nor profiled ran is not
        // worked out: its plan's hashes alone are a second planning.
        let logged = crate::slowop::will_log(worked);
        if !logged && !self.profiled {
            STATEMENT_EXEC.with(|s| *s.borrow_mut() = None);
            self.planning_mark = crate::explain::planning_spent();
            return;
        }
        let mut ran = self.ran(&open, &outcome);
        ran.planned = planned;
        ran.sorted = sorted;
        // A write statement's entry counts the global IS of its `Slow
        // query` line only when the line is written (measured 8.2.11,
        // RM-977).
        if !logged && crate::opdebug::wrote(&ran.locks) {
            ran.took_global = false;
        }
        // mongod prints the keys an update inserted and deleted when it
        // matched a document, the keys an upsert inserted, and the keys a
        // delete deleted (measured 8.2.11).
        let (inserts, deletes) = match &outcome {
            StatementOutcome::Updated {
                matched, upserted, ..
            } => (*matched > 0 || *upserted > 0, *matched > 0),
            StatementOutcome::Deleted(n) => (false, *n > 0),
            StatementOutcome::Failed(_) => (false, false),
        };
        if inserts {
            ran.keys_inserted.get_or_insert(0);
        } else {
            ran.keys_inserted = None;
        }
        if deletes {
            ran.keys_deleted.get_or_insert(0);
        } else {
            ran.keys_deleted = None;
        }
        self.planning_mark = crate::explain::planning_spent();
        let mut statement = Statement {
            ns: format!("{}.{}", open.db, open.coll),
            db: open.db,
            op: open.op,
            command: open.command,
            outcome,
            millis: worked.as_millis() as i64,
            ran,
        };
        if logged {
            crate::slowop::statement_line("WRITE", statement.log_attributes(), worked);
        }
        if !logged {
            statement.ran.storage = None;
        }
        if self.profiled {
            // mongod writes the statement's entry now, under locks its
            // command's line and later statements count. A transaction's
            // next statement's entry counts from after it (RM-357).
            crate::lock_manager::note_statement_profile_write();
            crate::lock_manager::rebase_transaction_statement();
            STATEMENTS.with(|s| {
                if let Some(list) = s.borrow_mut().as_mut() {
                    list.push(statement);
                }
            });
        }
        // The next statement counts from here, its profile write excluded.
        self.lock_base = crate::lock_manager::operation_lock_base();
    }
}

/// An update statement as mongod records it: its fields in mongod's order,
/// with `multi` and `upsert` always present.
fn update_statement(spec: &Document) -> Document {
    let mut out = Document::new();
    for key in ["q", "u", "c", "arrayFilters"] {
        if let Some(v) = spec.get(key) {
            out.insert(key, v.clone());
        }
    }
    hint(spec, &mut out);
    let flag = |k: &str| crate::util::truthy(spec.get(k).unwrap_or(&Bson::Boolean(false)));
    out.insert("multi", flag("multi"));
    out.insert("upsert", flag("upsert"));
    for key in ["upsertSupplied", "collation", "sort"] {
        if let Some(v) = spec.get(key) {
            out.insert(key, v.clone());
        }
    }
    out
}

/// A delete statement as mongod records it.
fn delete_statement(spec: &Document) -> Document {
    let mut out = Document::new();
    for key in ["q", "limit"] {
        if let Some(v) = spec.get(key) {
            out.insert(key, v.clone());
        }
    }
    hint(spec, &mut out);
    if let Some(v) = spec.get("collation") {
        out.insert("collation", v.clone());
    }
    out
}

/// A statement as mongod shows it: with its command's `comment`, if any,
/// as the last field (measured 8.2.11, RM-581).
fn with_comment(mut statement: Document, comment: Option<&Bson>) -> Document {
    if let Some(c) = comment {
        statement.insert("comment", c.clone());
    }
    statement
}

/// A statement's `hint`, when it names one.
fn hint(spec: &Document, out: &mut Document) {
    match spec.get("hint") {
        Some(Bson::Document(d)) if d.is_empty() => {}
        Some(Bson::String(s)) if s.is_empty() => {}
        Some(v) => {
            out.insert("hint", v.clone());
        }
        None => {}
    }
}

/// Whether `error` is the query planner's: no index answers the hint, or the
/// `$near`. Only then did a refused statement plan anything.
fn planner_refused(error: &Document) -> bool {
    error
        .get_str("errmsg")
        .is_ok_and(|m| m.contains("planner returned error"))
}

/// An `update` or `delete` statement `spec` of `db.coll` refused with
/// `error` before it ran: for what it asks, or because the namespace is a
/// view (RM-487). mongod acquires the
/// namespace for the write, refuses the statement and writes
/// its `Slow query` line (`<db>.v`, `normal`, `ok: 0`, the refusal) before
/// the command's, one line per statement it tried: the first alone of an
/// ordered batch, each of an unordered one. Its acquisition is a write
/// round (`round`), which a transaction's statement does not take here:
/// its locks are the transaction's. The statement has no plan, so the line
/// has no plan, hashes or counts, and no profile entry. (One the planner
/// refused has its planning time, and an entry: [`Statements::close`].
/// Measured 8.2.11, 72 refusals, 2027-01-02.)
pub(crate) fn refused_statement(
    db: &str,
    coll: &str,
    op: &'static str,
    spec: &Document,
    error: &Document,
    request: &Document,
    round: bool,
) {
    if !crate::slowop::armed() {
        return;
    }
    let start = Instant::now();
    let cpu = crate::opdebug::thread_cpu_nanos();
    drop(round.then(|| crate::lock_manager::write_rounds(db, coll, 1)));
    let worked = start.elapsed();
    if !crate::slowop::will_log(worked) {
        return;
    }
    let command = with_comment(
        if op == "update" {
            update_statement(spec)
        } else {
            delete_statement(spec)
        },
        request.get("comment"),
    );
    let statement = Statement {
        ns: format!("{db}.{coll}"),
        db: db.to_string(),
        op,
        command,
        outcome: StatementOutcome::Failed(error.clone()),
        millis: worked.as_millis() as i64,
        ran: Ran {
            entry_locks: crate::lock_manager::transaction_statement_locks(),
            own_locks: None,
            locks: crate::lock_manager::operation_locks(false),
            flow_control: crate::lock_manager::flow_control_tickets(),
            took_global: crate::lock_manager::took_global()
                && !crate::lock_manager::in_transaction_command(),
            read_concern: crate::slowop::replicated()
                .then(|| crate::opdebug::read_concern(request)),
            cpu_nanos: cpu
                .zip(crate::opdebug::thread_cpu_nanos())
                .map(|(a, b)| b - a),
            storage: crate::opdebug::storage_section(
                None,
                crate::lock_manager::execution_admission().as_deref(),
            ),
            remote: crate::slowop::remote(),
            ..Ran::default()
        },
    };
    crate::slowop::statement_line("WRITE", statement.log_attributes(), worked);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_namespace_is_the_operations() {
        assert_eq!(
            target("find", &doc! {"find": "t"}, "a"),
            Some(("a".into(), "a.t".into()))
        );
        assert_eq!(
            target("aggregate", &doc! {"aggregate": 1}, "a"),
            Some(("a".into(), "a.$cmd.aggregate".into()))
        );
        assert_eq!(
            target(
                "renameCollection",
                &doc! {"renameCollection": "b.x", "to": "b.y"},
                "admin"
            ),
            Some(("b".into(), "b.x".into()))
        );
        assert_eq!(
            target("dbStats", &doc! {"dbStats": 1}, "a"),
            Some(("a".into(), "a".into()))
        );
        assert_eq!(
            target("listCollections", &doc! {"listCollections": 1}, "a"),
            None
        );
        assert_eq!(target("ping", &doc! {"ping": 1}, "a"), None);
    }

    /// An `explain` of a read is profiled under its collection; one of a
    /// write nowhere, as mongod 8.2.11 has it (RM-486).
    #[test]
    fn an_explain_of_a_write_is_not_profiled() {
        let explain = |inner: Document| target("explain", &doc! {"explain": inner}, "a");
        for read in [
            doc! {"find": "c"},
            doc! {"aggregate": "c", "pipeline": [{"$out": "o"}]},
            doc! {"count": "c"},
            doc! {"distinct": "c", "key": "x"},
            doc! {"mapReduce": "c"},
        ] {
            assert_eq!(explain(read), Some(("a".into(), "a.c".into())));
        }
        for write in [
            doc! {"update": "c", "updates": []},
            doc! {"delete": "c", "deletes": []},
            doc! {"findAndModify": "c", "remove": true},
            doc! {"findandmodify": "c", "remove": true},
        ] {
            assert_eq!(explain(write), None);
        }
    }

    /// A `renameCollection` that renamed is profiled under its source; one
    /// that failed is profiled nowhere, as mongod 8.2.1 has it (RM-479).
    #[test]
    fn a_failed_rename_is_not_profiled() {
        assert!(!refused_unprofiled("renameCollection", &doc! {"ok": 1.0}));
        // RM-607: a distinct's field refusal is profiled; an unreadable
        // createIndexes spec is not.
        let field = doc! {"ok": 0.0, "code": 40415, "errmsg": "BSON field 'distinctCommandRequest.bogus' is an unknown field."};
        assert!(!refused_unprofiled("distinct", &field));
        assert!(refused_unprofiled(
            "createIndexes",
            &doc! {"ok": 0.0, "code": 9, "errmsg": "Error in specification"}
        ));
        for (code, msg) in [
            (26_i32, "Source collection b.nope does not exist"),
            (48, "target namespace exists"),
            (20, "Can't rename a collection to itself"),
        ] {
            let reply = doc! {"ok": 0.0, "code": code, "errmsg": msg};
            assert!(refused_unprofiled("renameCollection", &reply), "{msg}");
        }
    }

    /// Rendered as mongod 8.2.11 rendered it (2026-10-15).
    #[test]
    fn a_command_past_fifty_kilobytes_is_abbreviated() {
        let small = doc! {"find": "t", "filter": {"pad": "x".repeat(200)}};
        assert_eq!(abbreviated(&small), small);
        let big = doc! {
            "find": "t",
            "filter": {"a": "y".repeat(60_000), "n": 5, "arr": [1, 2, {"q": "w"}]},
            "batchSize": 3,
            "comment": "c",
        };
        let want = format!(
            "{{ find: \"t\", filter: {{ a: \"{}...\", n: 5, arr: [ 1, 2, {{ q: \"w\" }} ] }}, \
             batchSize: 3, comment: \"c\" }}",
            "y".repeat(150)
        );
        assert_eq!(abbreviated(&big), doc! {"$truncated": want, "comment": "c"});
        let long_key = doc! {"find": "t", "projection": {"x".repeat(60_000): 1}};
        let text = abbreviated(&long_key)
            .get_str("$truncated")
            .unwrap()
            .to_string();
        assert_eq!((text.len(), text.ends_with("xx...")), (51_200, true));
    }

    #[test]
    fn statements_read_as_mongod_records_them() {
        assert_eq!(
            update_statement(
                &doc! {"upsert": true, "u": {"$set": {"a": 1}}, "q": {"_id": 1},
                "hint": {"_id": 1}, "collation": {"locale": "simple"}}
            ),
            doc! {"q": {"_id": 1}, "u": {"$set": {"a": 1}}, "hint": {"_id": 1},
            "multi": false, "upsert": true, "collation": {"locale": "simple"}}
        );
        assert_eq!(
            delete_statement(&doc! {"limit": 0, "q": {"a": 2}}),
            doc! {"q": {"a": 2}, "limit": 0}
        );
    }
}
