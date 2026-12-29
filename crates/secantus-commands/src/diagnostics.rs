//! Session, transaction, and diagnostic commands — storage-light replies that
//! let drivers connect, attach sessions, tear down, and run admin probes
//! without hitting `CommandNotFound`.
//!
//! Ports of the small `commands.py` handlers. Since the Rust server doesn't yet
//! track a session/connection registry, the session commands are bookkeeping
//! no-ops (mongod returns `{ok:1}`) and `startSession` just mints an id. The
//! diagnostic commands return faithful-but-minimal shapes.
//!
//! **Deferred:** real session/cursor affinity; per-connection peer address for
//! `whatsmyuri`; live `connectionStatus` auth info (empty until R5 auth);
//! transaction semantics (commit/abort are accepted as no-ops, matching the
//! single-node surrogate).

use bson::spec::BinarySubtype;
use bson::{doc, Binary, Bson, Document};

use crate::{CommandContext, HandlerResult};

/// `startSession` — mint a logical session id.
pub fn start_session(_doc: &Document, _ctx: &mut CommandContext) -> HandlerResult {
    let bytes: [u8; 16] = rand::random();
    Ok(doc! {
        "id": { "id": Bson::Binary(Binary { subtype: BinarySubtype::Uuid, bytes: bytes.to_vec() }) },
        "timeoutMinutes": 30_i32,
        "ok": 1.0,
    })
}

/// `refreshSessions` — no-op bookkeeping (no session registry yet). The
/// session-ENDING commands live in `lib.rs`: they abort open transactions.
pub fn ok_session_noop(_doc: &Document, _ctx: &mut CommandContext) -> HandlerResult {
    Ok(doc! { "ok": 1.0 })
}

/// `commitTransaction` / `abortTransaction` — accepted as no-ops.
pub fn ok_transaction(_doc: &Document, _ctx: &mut CommandContext) -> HandlerResult {
    Ok(doc! { "ok": 1.0 })
}

/// `fsync` — flush data to disk: a checkpoint, as mongod takes one, so what a
/// background `validate` reads afterwards is the store as it is now.
/// `lock: true` then holds writes off until as many `fsyncUnlock`s
/// (`LockManager::fsync_lock`): what backup tools pair it with. Measured
/// 8.2.11, 2026-10-20; this refused the lock.
pub fn fsync(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let lock = match doc.get("lock") {
        Some(Bson::Boolean(b)) => *b,
        Some(Bson::Int32(n)) => *n != 0,
        Some(Bson::Int64(n)) => *n != 0,
        Some(Bson::Double(d)) => *d != 0.0,
        _ => false,
    };
    ctx.storage()?
        .checkpoint_now()
        .map_err(crate::util::command_error)?;
    if !lock {
        return Ok(doc! { "numFiles": 1i32, "ok": 1.0 });
    }
    let Some(locks) = ctx.locks.clone() else {
        return Err(crate::CommandError::new(
            8,
            "UnknownError",
            "fsync lock needs the server's lock manager",
        ));
    };
    let count = locks.fsync_lock();
    Ok(doc! {
        "info": "now locked against writes, use db.fsyncUnlock() to unlock",
        "lockCount": count as i32,
        "seeAlso": "http://dochub.mongodb.org/core/fsynccommand",
        "ok": 1.0,
    })
}

/// `getCmdLineOpts` — parsed command line; drivers read
/// `parsed.security.authorization` to detect `--auth`.
pub fn get_cmd_line_opts(_doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let argv: Vec<Bson> = match COMMAND_LINE.get() {
        Some((argv, _)) => argv.iter().cloned().map(Bson::String).collect(),
        None => {
            let mut argv = vec![Bson::String("secantus".to_string())];
            if ctx.require_auth {
                argv.push(Bson::String("--auth".to_string()));
            }
            argv
        }
    };
    Ok(doc! { "argv": argv, "parsed": parsed_options(ctx.require_auth), "ok": 1.0 })
}

/// The process's command line, recorded once by the `secantusd-mdb` binary
/// before it serves: `argv` as the process was started, and the options it
/// gave under their mongod configuration-file paths (RM-425). An embedded
/// server has no command line and leaves it unset.
static COMMAND_LINE: std::sync::OnceLock<(Vec<String>, Document)> = std::sync::OnceLock::new();

/// Record the process's command line for `getCmdLineOpts`, the `Options set
/// by command line` log line and `local.startup_log`'s `cmdLine`. The first
/// call wins.
pub fn set_command_line(argv: Vec<String>, parsed: Document) {
    let _ = COMMAND_LINE.set((argv, parsed));
}

/// The options the server was started with, as `getCmdLineOpts` reports
/// them under `parsed`; also the `cmdLine` of each `local.startup_log`
/// record, which mongod takes from the same place. Without a recorded
/// command line (an embedded server) it is `{net: {}, storage: {}}`, and
/// authorization from a configuration file shows as mongod shows it.
pub fn parsed_options(require_auth: bool) -> Document {
    let mut parsed = match COMMAND_LINE.get() {
        Some((_, parsed)) => parsed.clone(),
        None => doc! { "net": {}, "storage": {} },
    };
    if require_auth && !parsed.contains_key("security") {
        parsed.insert("security", doc! { "authorization": "enabled" });
    }
    parsed
}

/// The three lines mongod writes on `initandlisten` straight after `MongoDB
/// starting` (measured 8.2.11, 2026-11-10): `Build Info` (23403), `Operating
/// System` (51765) and `Options set by command line` (21951). Each comes from
/// the same place as the command that reports it -- `buildInfo`, `hostInfo`'s
/// `os` and `getCmdLineOpts`'s `parsed` -- as mongod's `logProcessDetails`
/// does. `Build Info` carries `version`, `gitVersion`, `modules`,
/// `allocator` and the non-empty `distmod` / `distarch` / `target_arch` of
/// the build environment; `openSSLVersion` only on an OpenSSL build, which
/// this is not.
pub fn startup_details(require_auth: bool) -> [crate::logbuf::LogEntry; 3] {
    use crate::logbuf::LogEntry;
    let info = crate::handshake::build_info_document();
    let mut build = Document::new();
    for key in ["version", "gitVersion", "modules", "allocator"] {
        if let Some(v) = info.get(key) {
            build.insert(key, v.clone());
        }
    }
    let mut environment = Document::new();
    if let Ok(env) = info.get_document("buildEnvironment") {
        for key in ["distmod", "distarch", "target_arch"] {
            if let Ok(v) = env.get_str(key) {
                if !v.is_empty() {
                    environment.insert(key, v);
                }
            }
        }
    }
    build.insert("environment", environment);
    let host = crate::hostinfo::Host::read();
    [
        LogEntry::new("I", "CONTROL", 23403, "initandlisten", "Build Info")
            .attr(doc! {"buildInfo": build}),
        LogEntry::new("I", "CONTROL", 51765, "initandlisten", "Operating System")
            .attr(doc! {"os": {"name": host.os_name, "version": host.os_version}}),
        LogEntry::new(
            "I",
            "CONTROL",
            21951,
            "initandlisten",
            "Options set by command line",
        )
        .attr(doc! {"options": parsed_options(require_auth)}),
    ]
}

/// The lines mongod writes on `initandlisten` as it opens its store, after
/// the options (measured 8.2.11, 2026-11-13): `Detected unclean shutdown -
/// Lock file is not empty` (22271, a warning) when the lock file still held
/// a process id, `Opening WiredTiger` (22315) with the configuration
/// `wiredtiger_open` was given, and `WiredTiger opened` (4795906) with how
/// long that took, then `WiredTiger recoveryTimestamp` (23987) with the
/// timestamp WiredTiger recovered to, and `WiredTiger session cache max
/// value has been set` (9086700).
pub fn storage_opening_lines(
    opening: &crate::storage::StoreOpening,
) -> Vec<crate::logbuf::LogEntry> {
    use crate::logbuf::LogEntry;
    let mut lines = Vec::new();
    if let Some((path, true, _)) = &opening.lock_file {
        lines.push(
            LogEntry::new(
                "W",
                "STORAGE",
                22271,
                "initandlisten",
                "Detected unclean shutdown - Lock file is not empty",
            )
            .attr(doc! {"lockFile": path.as_str()}),
        );
    }
    lines.push(
        LogEntry::new("I", "STORAGE", 22315, "initandlisten", "Opening WiredTiger")
            .attr(doc! {"config": opening.wt_config.as_str()}),
    );
    lines.extend(opening.wt_messages.iter().map(|m| wiredtiger_message(m)));
    lines.push(
        LogEntry::new(
            "I",
            "STORAGE",
            4795906,
            "initandlisten",
            "WiredTiger opened",
        )
        .attr(doc! {"durationMillis": millis(opening.wt_open)}),
    );
    let ts = opening.recovery_timestamp;
    lines.push(
        LogEntry::new(
            "I",
            "RECOVERY",
            23987,
            "initandlisten",
            "WiredTiger recoveryTimestamp",
        )
        .attr(doc! {"recoveryTimestamp": bson::Timestamp {
            time: (ts >> 32) as u32,
            increment: ts as u32,
        }}),
    );
    lines.push(
        LogEntry::new(
            "I",
            "STORAGE",
            9086700,
            "initandlisten",
            "WiredTiger session cache max value has been set",
        )
        .attr(doc! {"sessionCacheMax": session_cache_max(&opening.wt_config)}),
    );
    lines
}

/// The lines mongod 8.2.11 writes on `initandlisten` as it opens its spill
/// engine, right after `WiredTiger session cache max value has been set`
/// (measured 2026-11-18): `Opening spill WiredTiger` (10158000) with the
/// configuration, the engine's own `WiredTiger message`s (22430), and
/// `Spill WiredTiger opened` (10158001) with how long that took.
pub fn spill_opening_lines(opening: &crate::storage::SpillOpening) -> Vec<crate::logbuf::LogEntry> {
    use crate::logbuf::LogEntry;
    let mut lines = vec![LogEntry::new(
        "I",
        "STORAGE",
        10158000,
        "initandlisten",
        "Opening spill WiredTiger",
    )
    .attr(doc! {"config": opening.config.as_str()})];
    lines.extend(opening.messages.iter().map(|m| wiredtiger_message(m)));
    lines.push(
        LogEntry::new(
            "I",
            "STORAGE",
            10158001,
            "initandlisten",
            "Spill WiredTiger opened",
        )
        .attr(doc! {"durationMillis": millis(opening.open)}),
    );
    lines
}

/// The lines mongod 8.2.11 writes on `initandlisten` as it loads its
/// durable catalog, right after `Spill WiredTiger opened` (measured
/// 2026-11-18): `Initializing durable catalog` (9529901) with the catalog's
/// record count, `Retrieving all idents from storage engine` (9529902) and
/// `Initializing all collections in durable catalog` (9529903) with its
/// entry count. mongod keeps one catalog record per collection, so both
/// counts are the number of collections the catalog holds.
pub fn durable_catalog_lines(collections: i64) -> Vec<crate::logbuf::LogEntry> {
    use crate::logbuf::LogEntry;
    vec![
        LogEntry::new(
            "I",
            "STORAGE",
            9529901,
            "initandlisten",
            "Initializing durable catalog",
        )
        .attr(doc! {"numRecords": collections}),
        LogEntry::new(
            "I",
            "STORAGE",
            9529902,
            "initandlisten",
            "Retrieving all idents from storage engine",
        ),
        LogEntry::new(
            "I",
            "STORAGE",
            9529903,
            "initandlisten",
            "Initializing all collections in durable catalog",
        )
        .attr(doc! {"numEntries": collections}),
    ]
}

/// `Oplog visibility thread is starting` (12035900), which mongod 8.2.11
/// writes on `initandlisten` right after `Initializing all collections in
/// durable catalog` when it restarts as a set's member (measured
/// 2026-12-07); on a new set it comes later, on `ReplCoord-0`.
pub fn oplog_visibility_thread_line(ctx: &str) -> crate::logbuf::LogEntry {
    crate::logbuf::LogEntry::new(
        "I",
        "STORAGE",
        12035900,
        ctx,
        "Oplog visibility thread is starting",
    )
}

/// `Access control is not enabled for the database. ...` (22120), the
/// startup warning mongod 8.2.11 writes on `initandlisten` between the
/// durable catalog's lines and FCV's when authorization is off (measured
/// 2026-11-30, a standalone, a new set and a restarted one; not with
/// `--auth`).
pub fn access_control_off_line() -> crate::logbuf::LogEntry {
    crate::logbuf::LogEntry::new(
        "W",
        "CONTROL",
        22120,
        "initandlisten",
        "Access control is not enabled for the database. Read and write access to data and \
         configuration is unrestricted",
    )
    .startup_warning()
}

/// `This server is bound to localhost. ...` (22140), the startup warning
/// mongod 8.2.11 writes after 22120 (with or without it) when it is given
/// no bind option, on the command line or in its configuration file
/// (measured 2026-11-30).
pub fn bound_to_localhost_line() -> crate::logbuf::LogEntry {
    crate::logbuf::LogEntry::new(
        "W",
        "CONTROL",
        22140,
        "initandlisten",
        "This server is bound to localhost. Remote systems will be unable to connect to this \
         server. Start the server with --bind_ip <address> to specify which IP addresses it \
         should serve responses from, or with --bind_ip_all to bind to all interfaces. If this \
         behavior is desired, start the server with --bind_ip 127.0.0.1 to disable this warning",
    )
    .startup_warning()
}

/// FCV's `current featureCompatibilityVersion value` (5853300), which mongod
/// 8.2.11 writes on `initandlisten` between `Initializing all collections in
/// durable catalog` and `Clearing temp directory`, under `REPL`, with the
/// version its `admin.system.version` held: `"unset"` on a new `--replSet`
/// store, whose version is written only after the line, and `"8.2"` on a
/// restart (measured 2026-11-29) and on a new standalone, which writes its
/// version before the line (measured 2026-11-30).
pub fn fcv_startup_line(version: &str) -> crate::logbuf::LogEntry {
    crate::logbuf::LogEntry::new(
        "I",
        "REPL",
        5853300,
        "initandlisten",
        "current featureCompatibilityVersion value",
    )
    .attr(doc! {"featureCompatibilityVersion": version, "context": "startup"})
}

/// `Updated wire specification` (4915702), which mongod 8.2.11 writes on
/// `initandlisten` just before [`fcv_startup_line`] when the store already
/// holds an FCV: at its own version, mongod stops speaking older wire
/// versions to other members. A new `--replSet` store has no FCV, so nothing
/// is updated and no line is written there (measured 2026-11-30, a new set,
/// an initiated one restarted cleanly and killed, and a standalone).
///
/// mongod writes it whenever it applies its FCV, so `ctx` is the thread that
/// did, and once the FCV was already applied (`updated`) the old
/// specification is the new one.
pub fn wire_specification_line(ctx: &str, updated: bool) -> crate::logbuf::LogEntry {
    let latest = crate::WIRE_VERSION;
    let spec = |internal_min: i32, outgoing_min: i32| {
        doc! {
            "incomingExternalClient": {"minWireVersion": 0, "maxWireVersion": latest},
            "incomingInternalClient": {"minWireVersion": internal_min, "maxWireVersion": latest},
            "outgoing": {"minWireVersion": outgoing_min, "maxWireVersion": latest},
            "isInternalClient": true,
        }
    };
    crate::logbuf::LogEntry::new("I", "NETWORK", 4915702, ctx, "Updated wire specification").attr(
        doc! {
            "oldSpec": if updated { spec(latest, latest) } else { spec(0, 6) },
            "newSpec": spec(latest, latest),
        },
    )
}

/// The lines mongod 8.2.11 writes as it gives a new store its first FCV
/// (measured 2026-11-30): `Setting featureCompatibilityVersion` (20459),
/// `current featureCompatibilityVersion value` (5853300) with `context`
/// `"setFCV"`, and [`wire_specification_line`]. `ctx` is `ReplCoord-0` for
/// a set, which writes its FCV as it is initiated, after `mongod startup
/// complete`, and `initandlisten` for a standalone, which writes it before
/// [`fcv_startup_line`].
pub fn initial_fcv_lines(ctx: &str, version: &str) -> [crate::logbuf::LogEntry; 3] {
    use crate::logbuf::LogEntry;
    [
        LogEntry::new(
            "I",
            "REPL",
            20459,
            ctx,
            "Setting featureCompatibilityVersion",
        )
        .attr(doc! {"newVersion": version}),
        LogEntry::new(
            "I",
            "REPL",
            5853300,
            ctx,
            "current featureCompatibilityVersion value",
        )
        .attr(doc! {"featureCompatibilityVersion": version, "context": "setFCV"}),
        wire_specification_line(ctx, false),
    ]
}

/// `Setting new configuration state` (6015317), which mongod 8.2.11 writes
/// on `ReplCoord-0` as `replSetInitiate` moves the set's configuration from
/// `old` to `new`: `ConfigUninitialized` to `ConfigInitiating` before the
/// first FCV lines, and `ConfigInitiating` to `ConfigSteady` once the
/// initiation is done (measured 2026-12-09, RM-305).
pub fn config_state_line(old: &str, new: &str) -> crate::logbuf::LogEntry {
    crate::logbuf::LogEntry::new(
        "I",
        "REPL",
        6015317,
        "ReplCoord-0",
        "Setting new configuration state",
    )
    .attr(doc! {"newState": new, "oldState": old})
}

/// The two lines mongod 8.2.11 writes on `ReplCoord-0` after a new set's
/// first FCV lines as `replSetInitiate` creates the oplog (measured
/// 2026-12-09, RM-305): `replSetInitiate config object parses ok` (21357)
/// with the member count, and `Creating replication oplog` (21251) with the
/// oplog's size in whole megabytes (192 on macOS by default).
pub fn initiate_oplog_lines(members: i32, oplog_bytes: i64) -> [crate::logbuf::LogEntry; 2] {
    use crate::logbuf::LogEntry;
    [
        LogEntry::new(
            "I",
            "REPL",
            21357,
            "ReplCoord-0",
            "replSetInitiate config object parses ok",
        )
        .attr(doc! {"numMembers": members}),
        LogEntry::new(
            "I",
            "REPL",
            21251,
            "ReplCoord-0",
            "Creating replication oplog",
        )
        .attr(doc! {"oplogSizeMB": oplog_bytes / (1024 * 1024)}),
    ]
}

/// What mongod 8.2.11 writes after `ConfigSteady` as a new one-member set
/// takes the config, moves through `STARTUP2`, `RECOVERING` and `SECONDARY`,
/// and elects itself (measured 2026-12-16, RM-305): the implicit default
/// write concern (7063400), the config in use at term 0 (21392) and
/// `Found self in config` (21393), the state transitions (21358), the
/// replication threads (21306, 4280512, 21299, 8569800, 21300, 21301,
/// 8543100, 21224), the election (4615652, 21438, 21444, 21827, 6015300,
/// 8423402, 21450) and the step up to `PRIMARY` (21358, 21106, 21359,
/// 6015304, 21363, 21107, 8938402, 21239; mongod's step up is on `ReplCoord-0`
/// in one measurement and `ReplCoord-1` in another, and this writes
/// `ReplCoord-0`). `config` is the
/// stored config, whose `term` is rewritten to the 0 it has at this point;
/// `last_ts` is the initiate entry's timestamp, the oplog's one entry.
///
/// `initial_sync_id` are the lines of the creation of
/// `local.replset.initialSyncId`, which come between `RECOVERING` and the
/// fetcher thread ([`created_table_lines`]). What the step up then writes is
/// [`step_up_lines`]'s.
pub fn initiate_election_lines(
    config: &Document,
    host_port: &str,
    last_ts: bson::Timestamp,
    initial_sync_id: Vec<crate::logbuf::LogEntry>,
) -> Vec<crate::logbuf::LogEntry> {
    use crate::logbuf::LogEntry;
    let mut at_term_0 = config.clone();
    at_term_0.insert("term", 0_i32);
    let ts = |t: bson::Timestamp| bson::Bson::Timestamp(t);
    let transition = |ctx: &str, new: &str, old: &str| {
        LogEntry::new("I", "REPL", 21358, ctx, "Replica set state transition")
            .attr(doc! {"newState": new, "oldState": old})
    };
    let plain = |component: &'static str, id: i32, ctx: &str, msg: &str| {
        LogEntry::new("I", component, id, ctx, msg)
    };
    let rc = "ReplCoord-0";
    vec![
        LogEntry::new(
            "I",
            "SHARDING",
            7063400,
            rc,
            "Updating implicit default writeConcern majority",
        )
        .attr(doc! {"newImplicitDefaultWCMajority": true}),
        LogEntry::new("I", "REPL", 21392, rc, "New replica set config in use")
            .attr(doc! {"config": at_term_0}),
        LogEntry::new("I", "REPL", 21393, rc, "Found self in config")
            .attr(doc! {"hostAndPort": host_port}),
        transition(rc, "STARTUP2", "STARTUP"),
        plain("REPL", 21306, rc, "Starting replication storage threads"),
        LogEntry::new(
            "I",
            "REPL",
            4280512,
            rc,
            "No initial sync required. Attempting to begin steady replication",
        )
        .attr(doc! {
            "lastOpTime": {"ts": ts(last_ts), "t": -1_i64},
            "isInitialSyncFlagSet": false,
        }),
        transition(rc, "RECOVERING", "STARTUP2"),
    ]
    .into_iter()
    .chain(initial_sync_id.into_iter().map(|mut e| {
        // Made ahead of the lines around them: stamped where they fall.
        e.ts = bson::DateTime::now();
        e
    }))
    .chain([
        plain("REPL", 21299, rc, "Starting replication fetcher thread"),
        plain("REPL", 8569800, rc, "Starting replication writer thread"),
        plain("REPL", 21300, rc, "Starting replication applier thread"),
        plain("REPL", 21301, rc, "Starting replication reporter thread"),
        transition(rc, "SECONDARY", "RECOVERING"),
        plain("REPL", 8543100, "OplogWriter-0", "Starting oplog write"),
        plain(
            "REPL",
            21224,
            "OplogApplier-0",
            "Starting oplog application",
        ),
        LogEntry::new(
            "I",
            "ELECTION",
            4615652,
            rc,
            "Starting an election, since we've seen no PRIMARY in election timeout period",
        )
        .attr(doc! {"electionTimeoutPeriodMillis": 10_000_i32}),
        LogEntry::new(
            "I",
            "ELECTION",
            21438,
            rc,
            "Conducting a dry run election to see if we could be elected",
        )
        .attr(doc! {"currentTerm": 0_i64}),
        LogEntry::new(
            "I",
            "ELECTION",
            21444,
            rc,
            "Dry election run succeeded, running for election",
        )
        .attr(doc! {"newTerm": 1_i64}),
        LogEntry::new("I", "REPL", 21827, rc, "Updating term")
            .attr(doc! {"oldTerm": 0_i64, "newTerm": 1_i64}),
        LogEntry::new(
            "I",
            "ELECTION",
            6015300,
            rc,
            "Storing last vote document in local storage for my election",
        )
        .attr(doc! {"lastVote": {"term": 1_i64, "candidateIndex": 0_i32}}),
        plain(
            "REPL",
            8423402,
            "BackgroundSync",
            "Failed to select a sync source on the first attempt. Starting second attempt",
        ),
        LogEntry::new(
            "I",
            "ELECTION",
            21450,
            rc,
            "Election succeeded, assuming primary role",
        )
        .attr(doc! {"term": 1_i64}),
        transition(rc, "PRIMARY", "SECONDARY"),
        LogEntry::new("I", "REPL", 21106, rc, "Resetting sync source to empty")
            .attr(doc! {"previousSyncSource": ":27017"}),
        plain("REPL", 21359, rc, "Entering primary catch-up mode"),
        plain(
            "REPL",
            6015304,
            rc,
            "Skipping primary catchup since we are the only node in the replica set.",
        ),
        plain("REPL", 21363, rc, "Exited primary catch-up mode"),
        plain("REPL", 21107, rc, "Stopping replication producer"),
        LogEntry::new(
            "I",
            "REPL",
            8938402,
            "OplogWriter-0",
            "Oplog writer buffer has been drained",
        )
        .attr(doc! {"term": 1_i64}),
        LogEntry::new(
            "I",
            "REPL",
            21239,
            "ReplBatcher",
            "Oplog applier buffer has been drained",
        )
        .attr(doc! {"term": 1_i64}),
        // Written twice, from two places in `OplogBatcher` (measured on
        // every one of five initiations, 2026-12-16).
        LogEntry::new(
            "I",
            "REPL",
            21239,
            "ReplBatcher",
            "Oplog applier buffer has been drained",
        )
        .attr(doc! {"term": 1_i64}),
    ])
    .collect()
}

/// One oplog entry the step up wrote: a collection's creation or one index
/// it created (`createIndexes`).
pub struct StepUpEntry {
    /// The entry's `ts`.
    pub ts: bson::Timestamp,
    /// The entry's term (`t`).
    pub term: i64,
    /// The entry's `o`.
    pub object: Document,
}

/// A collection the step up to primary creates, with the oplog entries that
/// created it and the idents of its tables.
pub struct StepUpCollection {
    /// `config.transactions`.
    pub ns: String,
    /// The collection's UUID, in its canonical text.
    pub uuid: String,
    /// The ident of the collection's table, `collection-<uuid>`.
    pub ident: String,
    /// The entry that created it.
    pub create: StepUpEntry,
    /// Each index it was created with, `_id_` first: its name, its
    /// table's ident, and its `createIndexes` entry (none for `_id_`, which
    /// the `create` entry carries).
    pub indexes: Vec<(String, String, Option<StepUpEntry>)>,
}

/// What mongod 8.2.11's `OplogApplier-0` thread writes once the member has
/// been elected (measured 2026-12-16, RM-305): the reconfig that raises the
/// config's term to the election's (4508103, 6015313, 6015317 twice, 6475000,
/// 21353, 51814, 6015315, 21392, 21393, 9626616), then the step up itself
/// (6015310, 6015309, 20657, 8025900, 21331, 6015306) with, for each
/// collection it creates, `createCollection` (20320), the oplog entry
/// written for it (7360103, and 7360101 for an index) and `Index build: done
/// building` (20345) for each index, and the `RstlKillOpThread`'s start and
/// stop (21343, 21344).
///
/// The kill thread's `State transition ops metrics` (21340) is not written:
/// its `totalOpsRunning` counts the operations running on every client at
/// that moment, and the 4 mongod counted at each of five initiations (3 at a
/// restart) are its own threads' and the command's, which this server does
/// not keep as operations.
///
/// `collections` are the step up's, in the order mongod creates them
/// (`config.transactions`, `config.image_collection`, then, after the
/// index builds' step-up check starts, `config.system.indexBuilds` and
/// `config.system.preimages`). The line the `IndexBuildsCoordinator-StepUp`
/// thread writes (7508300) comes beside the last of them: which of the two
/// threads writes first is a race, and the order here is the one mongod
/// wrote in each of four runs.
pub fn step_up_lines(
    config: &Document,
    host_port: &str,
    term: i64,
    collections: &[StepUpCollection],
) -> Vec<crate::logbuf::LogEntry> {
    use crate::logbuf::LogEntry;
    let mut at_term = config.clone();
    at_term.insert("term", term);
    let applier = "OplogApplier-0";
    let state = |new: &str, old: &str| {
        LogEntry::new(
            "I",
            "REPL",
            6015317,
            applier,
            "Setting new configuration state",
        )
        .attr(doc! {"newState": new, "oldState": old})
    };
    let plain = |component: &'static str, id: i32, ctx: &str, msg: &str| {
        LogEntry::new("I", component, id, ctx, msg)
    };
    let uuid_attr = |uuid: &str| -> bson::Bson {
        match bson::Uuid::parse_str(uuid) {
            Ok(u) => bson::Bson::Document(doc! {"uuid": u}),
            Err(_) => bson::Bson::Null,
        }
    };
    let opt_time = |e: &StepUpEntry| doc! {"ts": bson::Bson::Timestamp(e.ts), "t": e.term};
    let mut out = vec![
        plain(
            "REPL",
            21343,
            "RstlKillOpThread",
            "Starting to kill user operations",
        ),
        plain(
            "REPL",
            21344,
            "RstlKillOpThread",
            "Stopped killing user operations",
        ),
        plain(
            "REPL",
            4508103,
            applier,
            "Increment the config term via reconfig",
        ),
        plain(
            "REPL",
            6015313,
            applier,
            "Replication config state is Steady, starting reconfig",
        ),
        state("ConfigReconfiguring", "ConfigSteady"),
        LogEntry::new(
            "I",
            "REPL",
            6475000,
            applier,
            "Was able to quickly find new index in config. Skipping full checks.",
        )
        .attr(doc! {"index": 0_i32, "force": false}),
        LogEntry::new(
            "I",
            "REPL",
            21353,
            applier,
            "replSetReconfig config object parses ok",
        )
        .attr(
            doc! {"numMembers": config.get_array("members").map(|m| m.len() as i32).unwrap_or(1)},
        ),
        plain("REPL", 51814, applier, "Persisting new config to disk"),
        plain("REPL", 6015315, applier, "Persisted new config to disk"),
        state("ConfigSteady", "ConfigReconfiguring"),
        LogEntry::new("I", "REPL", 21392, applier, "New replica set config in use")
            .attr(doc! {"config": at_term}),
        LogEntry::new("I", "REPL", 21393, applier, "Found self in config")
            .attr(doc! {"hostAndPort": host_port}),
        LogEntry::new("I", "REPL", 9626616, applier, "ReplSetReconfig succeeded")
            .attr(doc! {"totalTimeMillis": 0_i64, "updateMemberStateTimeMillis": 0_i64}),
        plain(
            "REPL",
            6015310,
            applier,
            "Starting to transition to primary.",
        ),
    ];
    for (i, c) in collections.iter().enumerate() {
        // The step up's own marker and the index builds' check come after
        // the second collection; the check's thread is the third's racer.
        if i == 2 {
            out.push(plain(
                "REPL",
                6015309,
                applier,
                "Logging transition to primary to oplog on stepup",
            ));
            out.push(plain(
                "STORAGE",
                20657,
                applier,
                "IndexBuildsCoordinator::onStepUp - this node is stepping up to primary",
            ));
        }
        let mut options = c.create.object.clone();
        options.remove("create");
        options.remove("idIndex");
        out.push(
            LogEntry::new("I", "STORAGE", 20320, applier, "createCollection").attr(doc! {
                "namespace": &c.ns,
                "uuidDisposition": "generated",
                "uuid": uuid_attr(&c.uuid),
                "options": options,
            }),
        );
        if i == 3 {
            out.push(plain(
                "STORAGE",
                7508300,
                "IndexBuildsCoordinator-StepUp",
                "Finished performing asynchronous step-up checks on index builds",
            ));
        }
        let cmd_ns = format!("{}.$cmd", c.ns.split('.').next().unwrap_or("config"));
        let wrote = |id: i32, what: &str, e: &StepUpEntry| {
            LogEntry::new(
                "I",
                "REPL",
                id,
                applier,
                format!("Wrote oplog entry for {what}"),
            )
            .attr(doc! {
                "namespace": &cmd_ns,
                "uuid": uuid_attr(&c.uuid),
                "opTime": opt_time(e),
                "object": e.object.clone(),
            })
        };
        out.push(wrote(7360103, "create", &c.create));
        for (name, ident, entry) in &c.indexes {
            let at = entry.as_ref().unwrap_or(&c.create);
            if let Some(e) = entry {
                out.push(wrote(7360101, "createIndexes", e));
            }
            out.push(
                LogEntry::new("I", "INDEX", 20345, applier, "Index build: done building").attr(
                    doc! {
                        "buildUUID": bson::Bson::Null,
                        "collectionUUID": uuid_attr(&c.uuid),
                        "namespace": &c.ns,
                        "index": name,
                        "ident": ident,
                        "collectionIdent": &c.ident,
                        "commitTimestamp": bson::Bson::Timestamp(at.ts),
                    },
                ),
            );
        }
    }
    out.push(plain(
        "-",
        8025900,
        applier,
        "ReplicaSetAwareServiceRegistry::onStepUpComplete stepping up all services",
    ));
    out.push(
        LogEntry::new(
            "I",
            "REPL",
            21331,
            applier,
            "Transition to primary complete; database writes are now permitted",
        )
        .attr(doc! {"term": term}),
    );
    out.push(plain(
        "REPL",
        6015306,
        applier,
        "Applier already left draining state, exiting.",
    ));
    out
}

/// `Clearing temp directory` (5071100), which mongod 8.2.11 writes on
/// `initandlisten` just before `Dropping spill idents`, with no attributes,
/// as it empties `<dbpath>/_tmp` (measured 2026-11-29, standalone and
/// `--replSet`, a new store and a restart).
pub fn clearing_temp_directory_line() -> crate::logbuf::LogEntry {
    crate::logbuf::LogEntry::new(
        "I",
        "STORAGE",
        5071100,
        "initandlisten",
        "Clearing temp directory",
    )
}

/// `Dropping spill idents` (10682200), which mongod 8.2.11 writes on
/// `initandlisten` right after `Initializing all collections in durable
/// catalog` (measured 2026-11-18 and 2026-11-28), with how many tables an
/// earlier run left in the spill engine (`numIdents`).
pub fn spill_idents_line(dropped: i64) -> crate::logbuf::LogEntry {
    crate::logbuf::LogEntry::new(
        "I",
        "STORAGE",
        10682200,
        "initandlisten",
        "Dropping spill idents",
    )
    .attr(doc! {"numIdents": dropped})
}

/// `Flow Control is enabled on this deployment` (20536), which mongod
/// 8.2.11 writes on `initandlisten` after `Dropping spill idents` (measured
/// 2026-11-28, a new store and a restart). Flow control cannot be turned off
/// on this server (it has no `enableFlowControl`), so the line is always
/// mongod's default one.
pub fn flow_control_line() -> crate::logbuf::LogEntry {
    crate::logbuf::LogEntry::new(
        "I",
        "CONTROL",
        20536,
        "initandlisten",
        "Flow Control is enabled on this deployment",
    )
}

/// `Starting the TopologyVersionObserver` (40440, on `initandlisten`) and
/// `Started TopologyVersionObserver` (40445, on the observer's own
/// `TopologyVersionObserver` thread), which mongod 8.2.11 writes after
/// FTDC's line on a restart (measured 2026-11-28). Neither carries
/// attributes.
pub fn topology_version_observer_lines() -> [crate::logbuf::LogEntry; 2] {
    [
        crate::logbuf::LogEntry::new(
            "I",
            "REPL",
            40440,
            "initandlisten",
            "Starting the TopologyVersionObserver",
        ),
        crate::logbuf::LogEntry::new(
            "I",
            "REPL",
            40445,
            "TopologyVersionObserver",
            "Started TopologyVersionObserver",
        ),
    ]
}

/// `Defering computation of targeted mirroring host list since config is
/// uninitialized` (10735900, COMMAND, no attributes), which mongod 8.2.11
/// writes on `initandlisten` right after `Starting the
/// TopologyVersionObserver` (measured 2026-11-28 on a restart). This server
/// keeps no replica-set config, so the mirroring host list is never computed.
pub fn mirroring_host_list_deferred_line() -> crate::logbuf::LogEntry {
    crate::logbuf::LogEntry::new(
        "I",
        "COMMAND",
        10735900,
        "initandlisten",
        "Defering computation of targeted mirroring host list since config is uninitialized",
    )
}

/// `Initializing full-time diagnostic data capture` (20625), which mongod
/// 8.2.11 writes on `initandlisten` between the flow-control line and the
/// TopologyVersionObserver's (measured 2026-11-29), naming the
/// `diagnostic.data` directory under the dbpath as it was given.
pub fn ftdc_initializing_line(dbpath: &str) -> crate::logbuf::LogEntry {
    crate::logbuf::LogEntry::new(
        "I",
        "FTDC",
        20625,
        "initandlisten",
        "Initializing full-time diagnostic data capture",
    )
    .attr(doc! {"dataDirectory": crate::ftdc_file::directory_of(dbpath)})
}

/// The most sessions mongod's session cache keeps:
/// `wiredTigerSessionCacheMaxPercentage` (50) percent of the `session_max`
/// WiredTiger was opened with (8.2.11 logs 16500 for its 33000), WiredTiger's
/// default 100 when the configuration names none.
fn session_cache_max(wt_config: &str) -> i32 {
    let session_max = wt_config
        .split(',')
        .find_map(|kv| kv.trim().strip_prefix("session_max="))
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(100);
    (session_max * 50 / 100) as i32
}

/// `WiredTiger message` (22430): one message WiredTiger wrote, as mongod's
/// event handler logs it (`wiredtiger_util.cpp`, 8.2.11). WiredTiger
/// formats it as JSON under `json_output=(message)`; mongod parses it into
/// `attr.message`, names the component by its `category` and takes the
/// severity from its `verbose_level` (measured 2026-11-16: `DEBUG_1` lines
/// are `I`). A message that is not JSON is logged as its text.
pub fn wiredtiger_message(text: &str) -> crate::logbuf::LogEntry {
    use crate::logbuf::LogEntry;
    let parsed = wt_json::parse_object(text);
    let (component, severity) = match &parsed {
        Some(m) => (
            wt_component(m.get_str("category").unwrap_or("")),
            match m.get_str("verbose_level").unwrap_or("") {
                "ERROR" => "E",
                "WARNING" => "W",
                _ => "I",
            },
        ),
        None => ("WT", "I"),
    };
    let message = match parsed {
        Some(m) => Bson::Document(m),
        None => Bson::String(text.to_string()),
    };
    LogEntry::new(
        severity,
        component,
        22430,
        "initandlisten",
        "WiredTiger message",
    )
    .attr(doc! {"message": message})
}

/// The log component mongod gives a WiredTiger message by its verbose
/// category (`getMongoComponent`, mongod 8.2). WiredTiger 7.0 names
/// eviction `WT_VERB_EVICT` where mongod's newer build says
/// `WT_VERB_EVICTION`; both are `WTEVICT`.
fn wt_component(category: &str) -> &'static str {
    match category {
        "WT_VERB_BACKUP" => "WTBACKUP",
        "WT_VERB_CHECKPOINT" | "WT_VERB_CHECKPOINT_PROGRESS" => "WTCHKPT",
        "WT_VERB_COMPACT" | "WT_VERB_COMPACT_PROGRESS" => "WTCMPCT",
        "WT_VERB_EVICT" | "WT_VERB_EVICTION" => "WTEVICT",
        "WT_VERB_HS" | "WT_VERB_HS_ACTIVITY" => "WTHS",
        "WT_VERB_RECOVERY" | "WT_VERB_RECOVERY_PROGRESS" => "WTRECOV",
        "WT_VERB_RTS" => "WTRTS",
        "WT_VERB_SALVAGE" => "WTSLVG",
        "WT_VERB_TIERED" => "WTTIER",
        "WT_VERB_TIMESTAMP" => "WTTS",
        "WT_VERB_TRANSACTION" => "WTTXN",
        "WT_VERB_VERIFY" => "WTVRFY",
        "WT_VERB_LOG" => "WTWRTLOG",
        _ => "WT",
    }
}

/// The JSON WiredTiger writes under `json_output`: an object of strings,
/// numbers and booleans, its keys in the order written. Integers that fit
/// in 32 bits are `Int32`, larger ones `Int64`, as mongod's `fromjson`.
mod wt_json {
    use bson::{Bson, Document};

    pub fn parse_object(text: &str) -> Option<Document> {
        let mut p = Parser {
            s: text.as_bytes(),
            i: 0,
        };
        let doc = p.object()?;
        p.ws();
        (p.i == p.s.len()).then_some(doc)
    }

    struct Parser<'a> {
        s: &'a [u8],
        i: usize,
    }

    impl Parser<'_> {
        fn ws(&mut self) {
            while self.s.get(self.i).is_some_and(u8::is_ascii_whitespace) {
                self.i += 1;
            }
        }
        fn eat(&mut self, c: u8) -> Option<()> {
            self.ws();
            (self.s.get(self.i) == Some(&c)).then(|| self.i += 1)
        }
        fn object(&mut self) -> Option<Document> {
            self.eat(b'{')?;
            let mut doc = Document::new();
            if self.eat(b'}').is_some() {
                return Some(doc);
            }
            loop {
                self.ws();
                let key = self.string()?;
                self.eat(b':')?;
                let value = self.value()?;
                doc.insert(key, value);
                if self.eat(b',').is_none() {
                    self.eat(b'}')?;
                    return Some(doc);
                }
            }
        }
        fn value(&mut self) -> Option<Bson> {
            self.ws();
            match *self.s.get(self.i)? {
                b'"' => self.string().map(Bson::String),
                b'{' => self.object().map(Bson::Document),
                b't' => self.word("true", Bson::Boolean(true)),
                b'f' => self.word("false", Bson::Boolean(false)),
                b'n' => self.word("null", Bson::Null),
                _ => self.number(),
            }
        }
        fn word(&mut self, w: &str, v: Bson) -> Option<Bson> {
            self.s[self.i..].starts_with(w.as_bytes()).then(|| {
                self.i += w.len();
                v
            })
        }
        fn number(&mut self) -> Option<Bson> {
            let start = self.i;
            while self
                .s
                .get(self.i)
                .is_some_and(|c| c.is_ascii_digit() || b"+-.eE".contains(c))
            {
                self.i += 1;
            }
            let t = std::str::from_utf8(&self.s[start..self.i]).ok()?;
            if let Ok(n) = t.parse::<i64>() {
                return Some(match i32::try_from(n) {
                    Ok(n) => Bson::Int32(n),
                    Err(_) => Bson::Int64(n),
                });
            }
            t.parse::<f64>().ok().map(Bson::Double)
        }
        fn string(&mut self) -> Option<String> {
            if self.s.get(self.i) != Some(&b'"') {
                return None;
            }
            self.i += 1;
            let mut out = Vec::new();
            loop {
                let c = *self.s.get(self.i)?;
                self.i += 1;
                match c {
                    b'"' => return String::from_utf8(out).ok(),
                    b'\\' => {
                        let e = *self.s.get(self.i)?;
                        self.i += 1;
                        match e {
                            b'n' => out.push(b'\n'),
                            b't' => out.push(b'\t'),
                            b'r' => out.push(b'\r'),
                            b'b' => out.push(0x08),
                            b'f' => out.push(0x0c),
                            b'u' => {
                                let hex =
                                    std::str::from_utf8(self.s.get(self.i..self.i + 4)?).ok()?;
                                self.i += 4;
                                let ch = char::from_u32(u32::from_str_radix(hex, 16).ok()?)
                                    .unwrap_or('\u{fffd}');
                                let mut buf = [0u8; 4];
                                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                            }
                            other => out.push(other),
                        }
                    }
                    _ => out.push(c),
                }
            }
        }
    }
}

/// Whole milliseconds, truncated, as mongod's `durationCount<Milliseconds>`.
fn millis(d: std::time::Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// How long each of mongod's startup steps took, for `mongod startup
/// complete`. A step this server does not take is zero, as mongod reports
/// a step that took under a millisecond.
#[derive(Debug, Clone, Default)]
pub struct StartupTimes {
    /// The lock file held no process id (or there was none).
    pub clean: bool,
    /// The store was new: mongod writes new metadata rather than validating
    /// the existing metadata.
    pub new_store: bool,
    /// Started as a replica-set member.
    pub replica_set: bool,
    /// Binding the listening socket.
    pub set_up_transport_layer: std::time::Duration,
    /// Taking the lock file.
    pub create_lock_file: std::time::Duration,
    /// Opening the store, after the lock file.
    pub create_storage_engine: std::time::Duration,
    /// Recording the feature compatibility version.
    pub initialize_fcv: std::time::Duration,
    /// Reading the cluster parameters from disk (a standalone).
    pub standalone_cluster_params: std::time::Duration,
    /// Bringing the stored users up to date.
    pub user_and_roles_graph: std::time::Duration,
    /// Setting up the replica set's own collections and configuration.
    pub start_up_repl_coord: std::time::Duration,
    /// Recording the start in `local.startup_log`.
    pub log_startup_options: std::time::Duration,
    /// Starting the accept loop.
    pub start_up_transport_layer: std::time::Duration,
    /// From the start of the open to the end of the start.
    pub total: std::time::Duration,
}

/// `mongod startup complete` (8423403), the last line mongod writes on
/// `initandlisten`, after `Waiting for connections`: whether it started from
/// a clean shutdown, and its steps' times in mongod 8.2.11's keys and order
/// (measured 2026-11-13). The keys depend on the start: an existing store
/// has `validateMetadataMillis` and a new one `writeNewMetadataMillis`; a
/// standalone has `standaloneClusterParamsMillis` and a replica-set member
/// `clusterTimeKeysManagerMillis`.
pub fn startup_complete(t: &StartupTimes) -> crate::logbuf::LogEntry {
    let mut stats = Document::new();
    stats.insert("setUpPeriodicRunnerMillis", 0i64);
    stats.insert("setUpOCSPMillis", 0i64);
    stats.insert(
        "setUpTransportLayerMillis",
        millis(t.set_up_transport_layer),
    );
    stats.insert("initSyncCrashRecoveryMillis", 0i64);
    stats.insert("createLockFileMillis", millis(t.create_lock_file));
    stats.insert("getStorageEngineMetadataMillis", 0i64);
    if !t.new_store {
        stats.insert("validateMetadataMillis", 0i64);
    }
    stats.insert("createStorageEngineMillis", millis(t.create_storage_engine));
    stats.insert("writePIDMillis", 0i64);
    if t.new_store {
        stats.insert("writeNewMetadataMillis", 0i64);
    }
    stats.insert("initializeFCVForIndexMillis", millis(t.initialize_fcv));
    stats.insert("dropAbandonedIdentsMillis", 0i64);
    if !t.replica_set {
        stats.insert(
            "standaloneClusterParamsMillis",
            millis(t.standalone_cluster_params),
        );
    }
    stats.insert("userAndRolesGraphMillis", millis(t.user_and_roles_graph));
    stats.insert("waitForMajorityServiceMillis", 0i64);
    if t.replica_set {
        stats.insert("clusterTimeKeysManagerMillis", 0i64);
    }
    stats.insert("startUpReplCoordMillis", millis(t.start_up_repl_coord));
    stats.insert("recoverChangeStreamMillis", 0i64);
    stats.insert("logStartupOptionsMillis", millis(t.log_startup_options));
    stats.insert(
        "startUpTransportLayerMillis",
        millis(t.start_up_transport_layer),
    );
    stats.insert("initAndListenTotalMillis", millis(t.total));
    crate::logbuf::LogEntry::new(
        "I",
        "CONTROL",
        8423403,
        "initandlisten",
        "mongod startup complete",
    )
    .attr(doc! {
        "Summary of time elapsed": {
            "Startup from clean shutdown?": t.clean,
            "Statistics": stats,
        }
    })
}

/// `hostInfo`: the machine's own figures, in mongod's keys, types and order
/// (measured 8.2.11 on macOS arm64, 2026-10-15). `hostname` is the host's
/// name and the server's port, as mongod gives it. A figure this platform
/// cannot read is left out rather than reported as zero.
pub fn host_info(_doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let host = crate::hostinfo::Host::read();
    let hostname = match &ctx.server_address {
        Some((_, port)) => format!("{}:{port}", host.hostname),
        None => host.hostname.clone(),
    };
    let mut system = doc! {
        "currentTime": bson::DateTime::now(),
        "hostname": hostname,
        "cpuAddrSize": (usize::BITS) as i32,
    };
    if let Some(mb) = host.mem_size_mb {
        system.insert("memSizeMB", mb);
        system.insert("memLimitMB", host.mem_limit_mb.unwrap_or(mb));
    }
    system.insert("numCores", host.logical_cores);
    system.insert("numCoresAvailableToProcess", host.available_cores);
    if let Some(n) = host.physical_cores {
        system.insert("numPhysicalCores", n);
    }
    if let Some(n) = host.sockets {
        system.insert("numCpuSockets", n);
    }
    system.insert("cpuArch", host.machine.clone());
    system.insert("numaEnabled", host.numa_nodes > 0);
    system.insert("numNumaNodes", host.numa_nodes.max(1));
    Ok(doc! {
        "system": system,
        "os": {"type": host.os_type, "name": host.os_name, "version": host.os_version},
        "extra": host.extra,
        "ok": 1.0,
    })
}

/// `top` — per-namespace operation counters, mongod-shaped.
///
/// The counts are `crate::topstats`', of each access to a collection, and
/// the namespaces listed are the ones counted, as mongod's `Top` lists them
/// (RM-962). The
/// shape is what mongo-tools' decoder requires: a `note` key it skips
/// explicitly, then one entry per namespace holding
/// `total`/`readLock`/`writeLock` plus the per-op sections, each `{time,
/// count}`.
pub fn top(_doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    if ctx.db_name != "admin" {
        return Ok(doc! {
            "ok": 0.0,
            "errmsg": "top may only be run against the admin database.",
            "code": 13_i32,
            "codeName": "Unauthorized",
        });
    }
    let stats = ctx.top_stats.clone();
    let mut totals = doc! { "note": "all times in microseconds" };
    let names = stats.as_ref().map(|s| s.namespaces()).unwrap_or_default();
    for name in names {
        let recorded = stats.as_ref().and_then(|s| s.snapshot_ns(&name));
        let Some(recorded) = recorded else { continue };
        let mut ns = Document::new();
        for section in crate::topstats::TOP_SECTIONS {
            let slot = recorded.get(section).copied().unwrap_or_default();
            ns.insert(section, doc! { "time": slot.micros, "count": slot.count });
        }
        totals.insert(name, ns);
    }
    Ok(doc! { "totals": totals, "ok": 1.0 })
}

#[cfg(test)]
mod top_counter_tests {
    use super::*;
    use crate::storage::{Storage, StorageError};
    use crate::topstats::TopStats;
    use std::sync::Arc;

    /// Minimal catalog stub: `top` only walks databases and collections, so
    /// the data-bearing methods are unreachable here.
    struct OneCollection;
    impl Storage for OneCollection {
        fn list_databases(&self) -> Result<Vec<String>, StorageError> {
            Ok(vec!["db".to_string()])
        }
        fn list_collections(&self, _db: &str) -> Result<Vec<String>, StorageError> {
            Ok(vec!["c".to_string()])
        }
        fn insert(
            &self,
            _db: &str,
            _coll: &str,
            _docs: Vec<Vec<u8>>,
            _ordered: bool,
        ) -> Result<(usize, Vec<Document>), StorageError> {
            unreachable!("top does not insert")
        }
        fn update_matching(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
            _update: &Document,
            _multi: bool,
            _upsert: bool,
        ) -> Result<crate::storage::UpdateOutcome, StorageError> {
            unreachable!("top does not update")
        }
        fn delete_matching(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
            _limit: usize,
        ) -> Result<usize, StorageError> {
            unreachable!("top does not delete")
        }
        fn count_matching(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
        ) -> Result<usize, StorageError> {
            unreachable!("top does not count")
        }
        fn find(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
            _sort: Option<&Document>,
            _hint: Option<crate::storage::RawHint<'_>>,
        ) -> Result<Vec<Vec<u8>>, StorageError> {
            unreachable!("top does not find")
        }
    }

    fn run_top(stats: Option<Arc<TopStats>>) -> Document {
        let mut ctx = CommandContext::new(1).with_storage(Arc::new(OneCollection));
        ctx.db_name = "admin".to_string();
        if let Some(s) = stats {
            ctx = ctx.with_top_stats(s);
        }
        let reply = top(&doc! {"top": 1}, &mut ctx).unwrap();
        reply.get_document("totals").unwrap().clone()
    }

    #[test]
    fn recorded_work_reaches_the_reply() {
        let stats = Arc::new(TopStats::new());
        stats.record(
            "db.c",
            crate::topstats::INSERT,
            crate::status::OpKind::Write,
            100,
        );
        stats.record(
            "db.c",
            crate::topstats::INSERT,
            crate::status::OpKind::Write,
            50,
        );
        stats.record(
            "db.c",
            ("queries", Some("readLock")),
            crate::status::OpKind::Read,
            20,
        );

        let ns = run_top(Some(stats)).get_document("db.c").unwrap().clone();
        assert_eq!(
            ns.get_document("insert").unwrap().get_i64("count").unwrap(),
            2
        );
        assert_eq!(
            ns.get_document("insert").unwrap().get_i64("time").unwrap(),
            150
        );
        assert_eq!(
            ns.get_document("queries")
                .unwrap()
                .get_i64("count")
                .unwrap(),
            1
        );
        assert_eq!(
            ns.get_document("total").unwrap().get_i64("count").unwrap(),
            3
        );
        assert_eq!(
            ns.get_document("total").unwrap().get_i64("time").unwrap(),
            170
        );
        // total == readLock + writeLock, as on mongod.
        assert_eq!(
            ns.get_document("readLock")
                .unwrap()
                .get_i64("count")
                .unwrap(),
            1
        );
        assert_eq!(
            ns.get_document("writeLock")
                .unwrap()
                .get_i64("count")
                .unwrap(),
            2
        );
    }

    #[test]
    fn shape_is_unchanged_and_complete() {
        let stats = Arc::new(TopStats::new());
        stats.record(
            "db.c",
            crate::topstats::INSERT,
            crate::status::OpKind::Write,
            1,
        );
        let totals = run_top(Some(stats));
        assert_eq!(totals.get_str("note").unwrap(), "all times in microseconds");
        let ns = totals.get_document("db.c").unwrap();
        for section in crate::topstats::TOP_SECTIONS {
            let sec = ns.get_document(section).unwrap();
            assert!(sec.get_i64("time").is_ok(), "{section} missing time");
            assert!(sec.get_i64("count").is_ok(), "{section} missing count");
        }
        assert_eq!(ns.len(), crate::topstats::TOP_SECTIONS.len());
    }

    #[test]
    fn lists_what_was_counted_not_the_catalog() {
        // mongod's `Top` lists the namespaces it has a record of (RM-962):
        // a collection never used is absent, and a namespace read that does
        // not exist is listed.
        let stats = Arc::new(TopStats::new());
        stats.record(
            "db.nosuch",
            ("queries", Some("readLock")),
            crate::status::OpKind::Read,
            1,
        );
        let totals = run_top(Some(stats));
        let names: Vec<&str> = totals.keys().map(String::as_str).collect();
        assert_eq!(names, ["note", "db.nosuch"]);
        // Without counters only the note is left.
        assert_eq!(run_top(None).len(), 1);
    }

    #[test]
    fn non_admin_db_is_still_refused() {
        let mut ctx = CommandContext::new(1).with_storage(Arc::new(OneCollection));
        ctx.db_name = "notadmin".to_string();
        let reply = top(&doc! {"top": 1}, &mut ctx).unwrap();
        assert_eq!(reply.get_f64("ok").unwrap(), 0.0);
        assert_eq!(reply.get_i32("code").unwrap(), 13);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch;
    use crate::SERVER_VERSION_ARRAY;

    fn ctx() -> CommandContext {
        CommandContext::new(1)
    }

    #[test]
    fn start_session_mints_uuid() {
        let reply = dispatch(&doc! {"startSession": 1}, &mut ctx());
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0);
        let id = reply.get_document("id").unwrap();
        match id.get("id") {
            Some(Bson::Binary(b)) => {
                assert_eq!(b.subtype, BinarySubtype::Uuid);
                assert_eq!(b.bytes.len(), 16);
            }
            other => panic!("expected UUID binary, got {other:?}"),
        }
    }

    /// A `ConnectionKiller` that records the ids it was asked to kill and reports
    /// a fixed found/not-found result.
    struct FakeKiller {
        found: bool,
        killed: std::sync::Mutex<Vec<i64>>,
    }
    impl crate::ConnectionKiller for FakeKiller {
        fn kill(&self, conn_id: i64) -> bool {
            self.killed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(conn_id);
            self.found
        }
    }

    #[test]
    fn kill_op_without_registry_reports_no_registry() {
        let reply = dispatch(&doc! {"killOp": 1, "op": 7_i32}, &mut ctx());
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0);
        assert_eq!(reply.get_str("info").unwrap(), "attempting to kill op");
    }

    /// `killOp` marks the operation its opid names killed, and closes no
    /// connection: it used to close the connection whose id matched the
    /// opid (RM-216).
    #[test]
    fn kill_op_marks_a_running_operation_and_closes_no_connection() {
        let killer = std::sync::Arc::new(FakeKiller {
            found: true,
            killed: Default::default(),
        });
        let ops = std::sync::Arc::new(crate::ops::OpRegistry::new());
        let mut c = ctx().with_conn_killer(killer.clone()).with_ops(ops.clone());
        let running = crate::ops::begin(&ops, &doc! {"getMore": 5_i64, "collection": "c"}, &ctx());
        let opid = ops.snapshot()[0].opid;
        let reply = dispatch(&doc! {"killOp": 1, "op": opid}, &mut c);
        assert_eq!(reply.get_str("info").unwrap(), "attempting to kill op");
        assert!(ops
            .snapshot()
            .iter()
            .any(|op| op.opid == opid && op.killed()));
        assert!(killer
            .killed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
        drop(running);
        assert!(ops.snapshot().is_empty());
        // An opid that names nothing running gets the same answer.
        let reply = dispatch(&doc! {"killOp": 1, "op": 99_i32}, &mut c);
        assert_eq!(reply.get_str("info").unwrap(), "attempting to kill op");
    }

    /// While a `bulkWrite` runs one of its ops, `currentOp` lists the op
    /// under the command's opid, on the op's clock; when it ends the command's
    /// own listing comes back (mongod 8.2.11 pushes a CurOp per op, RM-324).
    #[test]
    fn a_listing_pushed_for_an_op_is_popped_after_it() {
        let ops = std::sync::Arc::new(crate::ops::OpRegistry::new());
        let command = doc! {"bulkWrite": 1, "ops": [], "nsInfo": []};
        let running = crate::ops::begin(&ops, &command, &ctx());
        let row = |ops: &crate::ops::OpRegistry| ops.snapshot()[0].describe("h", None);
        let before = row(&ops);
        assert_eq!(before.get_str("op").unwrap(), "command");
        assert_eq!(before.get_str("ns").unwrap(), "admin.$cmd");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let listed = crate::ops::list_current_as("bulkWrite", "d.c".into(), doc! {"update": 0})
            .expect("an operation is registered");
        let during = row(&ops);
        assert_eq!(during.get_str("op").unwrap(), "bulkWrite");
        assert_eq!(during.get_str("ns").unwrap(), "d.c");
        assert_eq!(during.get_document("command").unwrap(), &doc! {"update": 0});
        assert!(before.get("opid").is_some());
        assert_eq!(during.get("opid"), before.get("opid"));
        assert!(during.get_i64("microsecs_running").unwrap() < 20_000);
        drop(listed);
        let after = row(&ops);
        assert_eq!(after.get_str("op").unwrap(), "command");
        assert_eq!(after.get_document("command").unwrap(), &command);
        assert!(after.get_i64("microsecs_running").unwrap() >= 20_000);
        drop(running);
        assert!(crate::ops::list_current_as("bulkWrite", "d.c".into(), doc! {}).is_none());
    }

    /// A running `getMore`'s row keeps the whole of its cursor once its last
    /// batch has closed the cursor, as mongod 8.2.11's does, and lists none
    /// before it has taken it (RM-216: the row's `cursor` was cut to its id
    /// for the end of the operation).
    #[test]
    fn a_get_mores_row_keeps_the_cursor_it_drained() {
        let ops = std::sync::Arc::new(crate::ops::OpRegistry::new());
        let cursors = std::sync::Arc::new(crate::cursors::CursorRegistry::new());
        let id = cursors
            .register("test.c", vec![bson::to_vec(&doc! {"_id": 1}).unwrap()])
            .unwrap();
        cursors.note_returned(id, 1, Some((doc! {"find": "c"}, None)));
        let mut c = ctx().with_ops(ops.clone()).with_cursors(cursors.clone());
        c.db_name = "test".into();
        let command = doc! {"getMore": id, "collection": "c"};
        let running = crate::ops::begin(&ops, &command, &c);
        let row = || ops.snapshot()[0].describe("h", None);
        assert!(!row().contains_key("cursor"));
        let reply = crate::cursors::get_more(&command, &mut c).unwrap();
        assert_eq!(
            reply.get_document("cursor").unwrap().get_i64("id").unwrap(),
            0
        );
        assert!(cursors.is_empty());
        let row = row();
        let cursor = row.get_document("cursor").unwrap();
        assert_eq!(
            cursor.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "cursorId",
                "createdDate",
                "lastAccessDate",
                "nDocsReturned",
                "nBatchesReturned",
                "noCursorTimeout",
                "tailable",
                "awaitData",
                "originatingCommand",
                "operationUsingCursorId",
            ]
        );
        assert_eq!(cursor.get_i64("cursorId").unwrap(), id);
        assert_eq!(cursor.get_i64("nBatchesReturned").unwrap(), 1);
        drop(running);
    }

    /// The kill-session commands interrupt the operations running on the
    /// sessions they kill, and no other (RM-313): mongod 8.2.11 ends an
    /// update running on a session `killSessions` names with 11601, and
    /// leaves one sent with no `lsid` alone under `killAllSessions: []`.
    #[test]
    fn kill_sessions_marks_the_operations_of_the_sessions_it_kills() {
        use bson::spec::BinarySubtype;
        let lsid =
            |n: u8| doc! {"id": bson::Binary { subtype: BinarySubtype::Uuid, bytes: vec![n; 16] }};
        let ops = std::sync::Arc::new(crate::ops::OpRegistry::new());
        let mut c = ctx().with_ops(ops.clone());
        let a = crate::ops::begin(&ops, &doc! {"find": "c", "lsid": lsid(1)}, &ctx());
        let b = crate::ops::begin(&ops, &doc! {"find": "c", "lsid": lsid(2)}, &ctx());
        let none = crate::ops::begin(&ops, &doc! {"find": "c"}, &ctx());
        let killed = |ops: &crate::ops::OpRegistry| -> Vec<bool> {
            ops.snapshot().iter().map(|op| op.killed()).collect()
        };
        assert_eq!(killed(&ops), [false, false, false]);
        let reply = dispatch(&doc! {"killSessions": [lsid(1)]}, &mut c);
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0);
        assert_eq!(killed(&ops), [true, false, false]);
        let reply = dispatch(&doc! {"killAllSessions": []}, &mut c);
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0);
        assert_eq!(killed(&ops), [true, true, false], "no session, no kill");
        drop((none, b, a));
    }

    /// mongod takes a number and nothing else: a string of digits is a
    /// type error, and nothing is closed for it.
    #[test]
    fn kill_op_refuses_a_numeric_string_op() {
        let killer = std::sync::Arc::new(FakeKiller {
            found: true,
            killed: Default::default(),
        });
        let mut c = ctx().with_conn_killer(killer.clone());
        let reply = dispatch(&doc! {"killOp": 1, "op": "7"}, &mut c);
        assert_eq!(reply.get_i32("code").unwrap(), 14);
        assert!(killer
            .killed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
    }

    #[test]
    fn kill_op_non_integer_op_is_type_mismatch() {
        let reply = dispatch(&doc! {"killOp": 1, "op": "not-an-int"}, &mut ctx());
        assert_eq!(reply.get_f64("ok").unwrap(), 0.0);
        assert_eq!(reply.get_i32("code").unwrap(), 14);
        assert_eq!(reply.get_str("codeName").unwrap(), "TypeMismatch");
    }

    #[test]
    fn get_log_without_buffer_is_empty() {
        let reply = dispatch(&doc! {"getLog": "global"}, &mut ctx());
        assert_eq!(reply.get_i32("totalLinesWritten").unwrap(), 0);
        assert_eq!(reply.get_array("log").unwrap().len(), 0);
    }

    #[test]
    fn get_log_returns_buffered_lines_formatted() {
        let logs = std::sync::Arc::new(crate::logbuf::LogBuffer::new());
        logs.log(crate::logbuf::LogEntry::new(
            "I",
            "NETWORK",
            22943,
            "listener",
            "Connection accepted",
        ));
        logs.log(crate::logbuf::LogEntry::new(
            "I",
            "CONTROL",
            4615611,
            "initandlisten",
            "MongoDB starting",
        ));
        let mut c = ctx().with_logs(logs);
        let reply = dispatch(&doc! {"getLog": "global"}, &mut c);
        assert_eq!(reply.get_i32("totalLinesWritten").unwrap(), 2);
        let log = reply.get_array("log").unwrap();
        assert_eq!(log.len(), 2);
        // mongod's structured log: one JSON document per line.
        let line0 = log[0].as_str().unwrap();
        assert!(
            line0.contains(
                r#""c":"NETWORK",  "id":22943,   "ctx":"listener","msg":"Connection accepted"}"#
            ),
            "unexpected log line: {line0}"
        );
        // RM-919: each ends with one newline, as mongod's do.
        for line in log {
            assert!(line.as_str().unwrap().ends_with("}\n"), "{line}");
        }
    }

    #[test]
    fn session_and_txn_noops_ok() {
        for cmd in [
            doc! {"endSessions": []},
            doc! {"refreshSessions": []},
            doc! {"killSessions": []},
            doc! {"killAllSessions": []},
        ] {
            assert_eq!(dispatch(&cmd, &mut ctx()).get_f64("ok").unwrap(), 1.0);
        }
        // Ending a transaction needs one: 125, as mongod answers.
        for cmd in [doc! {"commitTransaction": 1}, doc! {"abortTransaction": 1}] {
            assert_eq!(dispatch(&cmd, &mut ctx()).get_i32("code").unwrap(), 125);
        }
    }

    #[test]
    fn get_parameter_named_and_all() {
        // named subset
        let reply = dispatch(
            &doc! {"getParameter": 1, "featureCompatibilityVersion": 1},
            &mut ctx(),
        );
        assert!(reply.get_document("featureCompatibilityVersion").is_ok());
        assert!(
            reply.get("logLevel").is_none(),
            "only requested param returned"
        );
        // Read the VALUE, not just the key. Asserting presence alone is what
        // let this sit at "7.0" through the retarget to 8.x: mongod 8.2.11
        // answers major.minor of the running binary, so it must track
        // SERVER_VERSION_ARRAY and never be a second literal.
        assert_eq!(
            reply
                .get_document("featureCompatibilityVersion")
                .unwrap()
                .get_str("version")
                .unwrap(),
            format!("{}.{}", SERVER_VERSION_ARRAY[0], SERVER_VERSION_ARRAY[1]),
            "FCV must be major.minor of the advertised server version"
        );
        // all
        let all = dispatch(&doc! {"getParameter": "*"}, &mut ctx());
        assert!(all.get("authenticationMechanisms").is_some());
        assert!(all.get("logLevel").is_some());
    }

    fn statistics_keys(t: &StartupTimes) -> Vec<String> {
        let entry = startup_complete(t);
        let attr = entry.attr.unwrap();
        let summary = attr.get_document("Summary of time elapsed").unwrap();
        summary
            .get_document("Statistics")
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn startup_complete_has_mongods_keys_for_each_start() {
        // mongod 8.2.11, 2026-11-13: a new standalone store.
        let new_standalone = StartupTimes {
            clean: true,
            new_store: true,
            ..StartupTimes::default()
        };
        assert_eq!(
            statistics_keys(&new_standalone),
            [
                "setUpPeriodicRunnerMillis",
                "setUpOCSPMillis",
                "setUpTransportLayerMillis",
                "initSyncCrashRecoveryMillis",
                "createLockFileMillis",
                "getStorageEngineMetadataMillis",
                "createStorageEngineMillis",
                "writePIDMillis",
                "writeNewMetadataMillis",
                "initializeFCVForIndexMillis",
                "dropAbandonedIdentsMillis",
                "standaloneClusterParamsMillis",
                "userAndRolesGraphMillis",
                "waitForMajorityServiceMillis",
                "startUpReplCoordMillis",
                "recoverChangeStreamMillis",
                "logStartupOptionsMillis",
                "startUpTransportLayerMillis",
                "initAndListenTotalMillis",
            ]
        );
        // A new store under --replSet.
        let new_member = StartupTimes {
            new_store: true,
            replica_set: true,
            ..StartupTimes::default()
        };
        assert_eq!(
            statistics_keys(&new_member),
            [
                "setUpPeriodicRunnerMillis",
                "setUpOCSPMillis",
                "setUpTransportLayerMillis",
                "initSyncCrashRecoveryMillis",
                "createLockFileMillis",
                "getStorageEngineMetadataMillis",
                "createStorageEngineMillis",
                "writePIDMillis",
                "writeNewMetadataMillis",
                "initializeFCVForIndexMillis",
                "dropAbandonedIdentsMillis",
                "userAndRolesGraphMillis",
                "waitForMajorityServiceMillis",
                "clusterTimeKeysManagerMillis",
                "startUpReplCoordMillis",
                "recoverChangeStreamMillis",
                "logStartupOptionsMillis",
                "startUpTransportLayerMillis",
                "initAndListenTotalMillis",
            ]
        );
        // An existing standalone store.
        let existing = StartupTimes::default();
        assert_eq!(
            statistics_keys(&existing),
            [
                "setUpPeriodicRunnerMillis",
                "setUpOCSPMillis",
                "setUpTransportLayerMillis",
                "initSyncCrashRecoveryMillis",
                "createLockFileMillis",
                "getStorageEngineMetadataMillis",
                "validateMetadataMillis",
                "createStorageEngineMillis",
                "writePIDMillis",
                "initializeFCVForIndexMillis",
                "dropAbandonedIdentsMillis",
                "standaloneClusterParamsMillis",
                "userAndRolesGraphMillis",
                "waitForMajorityServiceMillis",
                "startUpReplCoordMillis",
                "recoverChangeStreamMillis",
                "logStartupOptionsMillis",
                "startUpTransportLayerMillis",
                "initAndListenTotalMillis",
            ]
        );
        let attr = startup_complete(&existing).attr.unwrap();
        let summary = attr.get_document("Summary of time elapsed").unwrap();
        assert_eq!(
            summary.keys().map(String::as_str).collect::<Vec<_>>(),
            ["Startup from clean shutdown?", "Statistics"]
        );
        assert_eq!(summary.get_bool("Startup from clean shutdown?"), Ok(false));
    }

    #[test]
    fn a_wiredtiger_message_is_logged_as_mongod_logs_it() {
        // mongod 8.2.11's line for this message (measured 2026-11-16).
        let text = r#"{"ts_sec":1794848415,"ts_usec":443110,"thread":"7352:0x1f60aa180","session_name":"txn-recover","category":"WT_VERB_RECOVERY_PROGRESS","log_id":1000000,"category_id":33,"verbose_level":"DEBUG_1","verbose_level_id":1,"msg":"Set global recovery timestamp: (0, 0)"}"#;
        let e = wiredtiger_message(text);
        assert_eq!((e.severity, e.component, e.id), ("I", "WTRECOV", 22430));
        assert_eq!(e.msg, "WiredTiger message");
        assert_eq!(
            e.render().split(",\"attr\":").nth(1).unwrap(),
            format!("{{\"message\":{text}}}}}")
        );
        let e = wiredtiger_message(
            r#"{"category":"WT_VERB_EVICTION","verbose_level":"WARNING","msg":"a \"q\"\n"}"#,
        );
        assert_eq!((e.severity, e.component), ("W", "WTEVICT"));
        assert_eq!(
            e.attr
                .unwrap()
                .get_document("message")
                .unwrap()
                .get_str("msg"),
            Ok("a \"q\"\n")
        );
        let e = wiredtiger_message("not json");
        assert_eq!(e.component, "WT");
        assert_eq!(e.attr.unwrap(), doc! {"message": "not json"});
    }

    #[test]
    fn storage_opening_lines_warn_of_an_unclean_shutdown() {
        let mut opening = crate::storage::StoreOpening {
            started: std::time::Instant::now(),
            lock_file: Some(("d/mongod.lock".into(), false, Default::default())),
            new_store: false,
            wt_config: "create,cache_size=1G".into(),
            wt_open: std::time::Duration::from_millis(12),
            wt_messages: Vec::new(),
            recovery_timestamp: 0,
            open: Default::default(),
        };
        let ids = |o: &crate::storage::StoreOpening| -> Vec<i32> {
            storage_opening_lines(o).iter().map(|e| e.id).collect()
        };
        assert_eq!(ids(&opening), [22315, 4795906, 23987, 9086700]);
        assert_eq!(session_cache_max("create,session_max=33000"), 16500);
        assert_eq!(session_cache_max("create"), 50);
        let lines = storage_opening_lines(&opening);
        assert_eq!(
            lines[0].attr.as_ref().unwrap(),
            &doc! {"config": "create,cache_size=1G"}
        );
        assert_eq!(
            lines[1].attr.as_ref().unwrap(),
            &doc! {"durationMillis": 12i64}
        );
        opening.lock_file = Some(("d/mongod.lock".into(), true, Default::default()));
        let lines = storage_opening_lines(&opening);
        assert_eq!(
            lines.iter().map(|e| e.id).collect::<Vec<_>>(),
            [22271, 22315, 4795906, 23987, 9086700]
        );
        assert_eq!(lines[0].severity, "W");
        assert_eq!(
            lines[0].attr.as_ref().unwrap(),
            &doc! {"lockFile": "d/mongod.lock"}
        );
    }

    /// RM-305: mongod 8.2.11's spill engine lines, the engine's own
    /// messages between them.
    #[test]
    fn spill_opening_is_mongods_lines() {
        let opening = crate::storage::SpillOpening {
            config: "create,cache_size=100M".into(),
            messages: vec!["not json".into()],
            open: std::time::Duration::from_millis(7),
            dropped_idents: 0,
        };
        let lines = spill_opening_lines(&opening);
        assert_eq!(
            lines.iter().map(|e| e.id).collect::<Vec<_>>(),
            [10158000, 22430, 10158001]
        );
        assert_eq!(
            lines[0].attr.as_ref().unwrap(),
            &doc! {"config": "create,cache_size=100M"}
        );
        assert_eq!(
            lines[2].attr.as_ref().unwrap(),
            &doc! {"durationMillis": 7i64}
        );
    }

    /// RM-305: mongod 8.2.11's durable catalog lines and their counts.
    #[test]
    fn durable_catalog_is_mongods_three_lines() {
        let lines = durable_catalog_lines(6);
        assert_eq!(
            lines.iter().map(|e| e.id).collect::<Vec<_>>(),
            [9529901, 9529902, 9529903]
        );
        assert_eq!(lines[0].attr.as_ref().unwrap(), &doc! {"numRecords": 6i64});
        assert!(lines[1].attr.is_none());
        assert_eq!(lines[2].attr.as_ref().unwrap(), &doc! {"numEntries": 6i64});
    }

    /// RM-305: mongod 8.2.11's `Dropping spill idents` and its count.
    #[test]
    fn spill_idents_is_mongods_line() {
        let line = spill_idents_line(3);
        assert_eq!(line.id, 10682200);
        assert_eq!(line.attr.as_ref().unwrap(), &doc! {"numIdents": 3i64});
    }

    /// RM-305: mongod 8.2.11's two observer lines, on their two threads.
    #[test]
    fn topology_version_observer_is_mongods_two_lines() {
        let [start, started] = topology_version_observer_lines();
        assert_eq!((start.id, start.ctx.as_str()), (40440, "initandlisten"));
        assert_eq!(
            (started.id, started.ctx.as_str()),
            (40445, "TopologyVersionObserver")
        );
        assert!(start.attr.is_none() && started.attr.is_none());
    }

    /// RM-305: mongod 8.2.11's deferred mirroring host-list line.
    #[test]
    fn mirroring_host_list_deferred_is_mongods_line() {
        let line = mirroring_host_list_deferred_line();
        assert_eq!(
            (line.id, line.component, line.ctx.as_str()),
            (10735900, "COMMAND", "initandlisten")
        );
        assert!(line.attr.is_none());
    }

    /// RM-305: mongod 8.2.11's flow-control line carries no attributes.
    #[test]
    fn flow_control_is_mongods_line() {
        let line = flow_control_line();
        assert_eq!((line.id, line.component), (20536, "CONTROL"));
        assert!(line.attr.is_none());
    }

    /// RM-305: mongod 8.2.11's FTDC line names `<dbpath>/diagnostic.data`.
    #[test]
    fn ftdc_initializing_is_mongods_line() {
        let line = ftdc_initializing_line("db");
        assert_eq!((line.id, line.component), (20625, "FTDC"));
        assert_eq!(
            line.attr.as_ref().unwrap(),
            &doc! {"dataDirectory": crate::ftdc_file::directory_of("db")}
        );
    }

    #[test]
    fn startup_details_are_mongods_three_lines() {
        let [build, os, options] = startup_details(true);
        assert_eq!(
            [build.id, os.id, options.id],
            [23403, 51765, 21951],
            "Build Info, Operating System, Options set by command line"
        );
        let build = build.attr.unwrap();
        let build = build.get_document("buildInfo").unwrap();
        let keys: Vec<&str> = build.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "version",
                "gitVersion",
                "modules",
                "allocator",
                "environment"
            ]
        );
        // An empty distmod is left out, as on mongod.
        assert!(build
            .get_document("environment")
            .unwrap()
            .get("distmod")
            .is_none());
        let os = os.attr.unwrap();
        let os_keys: Vec<&str> = os
            .get_document("os")
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(os_keys, ["name", "version"]);
        assert_eq!(
            options.attr.unwrap().get_document("options").unwrap(),
            &parsed_options(true)
        );
    }

    #[test]
    fn get_cmd_line_opts_reflects_auth() {
        // Call the handler directly: under `--auth`, dispatch would gate
        // `getCmdLineOpts` behind authentication (covered in the auth tests),
        // so here we verify only that the handler reflects `--auth` in its
        // `parsed.security` output.
        let mut c = ctx();
        let off = get_cmd_line_opts(&doc! {"getCmdLineOpts": 1}, &mut c).unwrap();
        assert!(off
            .get_document("parsed")
            .unwrap()
            .get("security")
            .is_none());
        c.require_auth = true;
        let on = get_cmd_line_opts(&doc! {"getCmdLineOpts": 1}, &mut c).unwrap();
        assert_eq!(
            on.get_document("parsed")
                .unwrap()
                .get_document("security")
                .unwrap()
                .get_str("authorization")
                .unwrap(),
            "enabled"
        );
    }

    #[test]
    fn connection_status_and_diagnostics_shapes() {
        assert!(dispatch(&doc! {"connectionStatus": 1}, &mut ctx())
            .get_document("authInfo")
            .is_ok());
        assert_eq!(
            dispatch(&doc! {"whatsmyuri": 1}, &mut ctx())
                .get_f64("ok")
                .unwrap(),
            1.0
        );
        assert!(dispatch(&doc! {"hostInfo": 1}, &mut ctx())
            .get_document("system")
            .is_ok());

        // `top` outside the admin database is refused exactly as commands.py
        // refuses it. The Rust server answered CommandNotFound before this
        // landed, so mongotop failed outright rather than showing an idle table.
        // (The test context defaults to `admin`, so name a user db explicitly.)
        let mut user_db = ctx();
        user_db.db_name = "shop".to_string();
        let refused = dispatch(&doc! {"top": 1}, &mut user_db);
        assert_eq!(refused.get_f64("ok").unwrap(), 0.0);
        assert_eq!(refused.get_i32("code").unwrap(), 13);
        assert_eq!(
            dispatch(&doc! {"getLog": "global"}, &mut ctx())
                .get_i32("totalLinesWritten")
                .unwrap(),
            0
        );
    }
}

/// A table the member created as it was initiated: its namespace, UUID and
/// the idents of its collection and `_id_` index tables.
pub struct CreatedTable {
    /// `local.system.replset`.
    pub ns: String,
    /// The collection's UUID, in its canonical text.
    pub uuid: String,
    /// The ident of the collection's table.
    pub ident: String,
    /// The ident of its `_id_` index's table: the oplog has none.
    pub id_index_ident: Option<String>,
}

fn uuid_attr(uuid: &str) -> Bson {
    match bson::Uuid::parse_str(uuid) {
        Ok(u) => Bson::Document(doc! {"uuid": u}),
        Err(_) => Bson::Null,
    }
}

/// `createCollection` (20320) and the `_id_` index's `Index build: done
/// building` (20345) of a collection whose creation mongod 8.2.11 logs on
/// `ctx` as the set is initiated (measured 2026-12-16: `admin.system.version`
/// with its UUID `provided`, `local.system.replset`,
/// `local.replset.initialSyncId`). `options` are the options it was
/// created with; none of them has a commit timestamp (`null`).
pub fn created_table_lines(
    ctx: &str,
    t: &CreatedTable,
    provided: bool,
    options: Document,
) -> Vec<crate::logbuf::LogEntry> {
    use crate::logbuf::LogEntry;
    let mut out = vec![
        LogEntry::new("I", "STORAGE", 20320, ctx, "createCollection").attr(doc! {
            "namespace": &t.ns,
            "uuidDisposition": if provided { "provided" } else { "generated" },
            "uuid": uuid_attr(&t.uuid),
            "options": options,
        }),
    ];
    if let Some(index) = &t.id_index_ident {
        out.push(
            LogEntry::new("I", "INDEX", 20345, ctx, "Index build: done building").attr(doc! {
                "buildUUID": Bson::Null,
                "collectionUUID": uuid_attr(&t.uuid),
                "namespace": &t.ns,
                "index": "_id_",
                "ident": index,
                "collectionIdent": &t.ident,
                "commitTimestamp": Bson::Null,
            }),
        );
    }
    out
}

/// What mongod 8.2.11 writes on `ReplCoord-0` between `Creating replication
/// oplog` and `ConfigSteady` as a new set is initiated (measured
/// 2026-12-16, RM-305): the oplog's creation, its visibility thread
/// (12035900) and the markers it is divided into (10621000, 7393203,
/// 22382, 10621110: an empty collection has none, so each figure is 0),
/// `local.system.replset`'s creation, and then the first stable checkpoint
/// (5872101, 5872100, 22310) at the initiate entry's timestamp, the initial
/// consistent data (9036000), the pre-images remover (7080100), the cluster
/// parameters (6608200) and the end of the write block (10296101).
///
/// Not written: the engine's own `WiredTiger message`s (22430) between them,
/// which carry its thread's id and the checkpoint's statistics (mongod's
/// WiredTiger writes five here and four on the checkpointer thread; the
/// vendored engine's text differs), and `Skip closing connection` (22991),
/// one for each open connection in the order mongod's session manager holds
/// them (3, 1, 2 for connections 1, 2 and 3).
pub fn initiate_storage_lines(
    oplog: &CreatedTable,
    oplog_bytes: i64,
    system_replset: &CreatedTable,
    last_ts: bson::Timestamp,
    last_wall: bson::DateTime,
) -> Vec<crate::logbuf::LogEntry> {
    use crate::logbuf::LogEntry;
    let rc = "ReplCoord-0";
    let ts = |t: u32| {
        bson::Bson::Timestamp(bson::Timestamp {
            time: t,
            increment: 0,
        })
    };
    let create = created_table_lines(
        rc,
        oplog,
        false,
        doc! {"capped": true, "size": oplog_bytes, "autoIndexId": false},
    );
    let replset = created_table_lines(rc, system_replset, false, doc! {});
    let plain =
        |component: &'static str, id: i32, msg: &str| LogEntry::new("I", component, id, rc, msg);
    let mut lines = create;
    lines.push(oplog_visibility_thread_line(rc));
    lines.extend([
        plain("STORAGE", 10621000, "Creating oplog markers")
            .attr(doc! {"sampling asynchronously": false}),
        plain(
            "STORAGE",
            7393203,
            "The size storer reports that the collection contains",
        )
        .attr(doc! {"numRecords": 0_i64, "dataSize": 0_i64}),
        plain("STORAGE", 22382, "Record store oplog processing finished").attr(doc! {
            "markersCount": 0_i64,
            "markerCreationMethod": "emptyCollection",
            "durationMillis": 0_i64,
        }),
        plain("STORAGE", 10621110, "Initial set of markers created.")
            .attr(doc! {"Oplog size (in bytes)": 0_i64}),
    ]);
    lines.extend(replset);
    lines.extend([
        plain(
            "REPL",
            5872101,
            "Taking a stable checkpoint for replSetInitiate",
        ),
        plain("REPL", 5872100, "Updating commit point for initiate").attr(doc! {
            "_lastCommittedOpTimeAndWallTime": format!(
                "{{ ts: Timestamp({}, {}), t: -1 }}, {}",
                last_ts.time,
                last_ts.increment,
                secantus_core::logtime::log_timestamp(last_wall.timestamp_millis())
            ),
        }),
        plain("STORAGE", 22310, "Triggering the first stable checkpoint").attr(doc! {
            "initialDataTimestamp": Bson::Timestamp(last_ts),
            "prevStableTimestamp": ts(0),
            "currStableTimestamp": Bson::Timestamp(last_ts),
        }),
        plain("REPL", 9036000, "Initial consistent data is now available")
            .attr(doc! {"isDataMajorityCommitted": true, "isRollback": false}),
        plain(
            "QUERY",
            7080100,
            "Starting Change Stream Expired Pre-images Remover thread",
        ),
        plain(
            "CONTROL",
            6608200,
            "Initializing cluster server parameters from disk",
        ),
        plain("SHARDING", 10296101, "Unblocking user writes").attr(doc! {"reason": "Unspecified"}),
    ]);
    lines
}
