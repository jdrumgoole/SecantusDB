//! The handshake command family: `hello` / `isMaster`, `ping`, `buildInfo`.
//!
//! Storage-independent static-ish replies that let a driver complete the
//! connection handshake. Faithful ports of `commands.py::_hello` / `_ping` /
//! `_build_info`.
//!
//! `saslSupportedMechs` lists the queried user's own SCRAM mechanisms.
//! **Deferred:** `speculativeAuthenticate` (folding a SCRAM client-first into
//! `hello`). The driver's `client` metadata is kept for `currentOp` and
//! logged as mongod logs it. The non-auth handshake path — the default, and
//! what most conformance suites exercise — is complete here.

use std::sync::Mutex;

use bson::{doc, oid::ObjectId, Bson, DateTime, Document, Timestamp};

use crate::{
    CommandContext, CommandError, HandlerResult, MAX_BSON_OBJECT_SIZE, MAX_MESSAGE_SIZE,
    SERVER_VERSION, SERVER_VERSION_ARRAY, WIRE_VERSION,
};

/// `topologyVersion.processId` identifies the server *process* and is fixed for
/// its lifetime. The SDAM spec compares it across heartbeats; a *changed*
/// processId is read as "the server restarted", making drivers invalidate and
/// clear the connection pool (close + reconnect). Minting a fresh `ObjectId` per
/// hello therefore triggered a spurious pool-clear on nearly every monitoring
/// heartbeat — so pin it once per process. (Java-gauge finding)
pub(crate) fn hello_process_id() -> ObjectId {
    process().0
}

/// The process's id, and when it first answered anything that asks.
static PROCESS: Mutex<Option<(ObjectId, DateTime)>> = Mutex::new(None);

fn process() -> (ObjectId, DateTime) {
    *PROCESS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(|| (secantus_core::oid::new(), DateTime::now()))
}

/// Forget what tells this process from its maker, just after `fork`.
pub fn just_forked() {
    secantus_core::oid::just_forked();
    *PROCESS.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// When this process first answered anything that asks: the start of the
/// counts it keeps.
pub(crate) fn process_started() -> DateTime {
    process().1
}

/// The counter moves when the TOPOLOGY moves, which for a single-node
/// surrogate means a `replSetStepDown`. A driver ignores a "not primary"
/// error whose topologyVersion is not NEWER than the one it already has,
/// so a counter frozen at 0 would make the step-down error look stale.
fn topology_version(counter: i64) -> Document {
    doc! {
        "processId": hello_process_id(),
        "counter": Bson::Int64(counter),
    }
}

/// What a replica-set member says of itself and its set, in `hello` and in
/// `serverStatus`'s `repl`; `None` on a standalone. `primary_flag` is the
/// name the caller gives the flag that says it is the primary.
pub(crate) fn member_fields(ctx: &CommandContext, primary_flag: &str) -> Option<Document> {
    let set_name = ctx.replica_set_name.as_ref()?;
    let (host, port) = ctx.server_address.as_ref()?;
    let stepped_down = ctx.step_down.as_ref().is_some_and(|s| s.is_stepped_down());
    let topology = topology_version(ctx.step_down.as_ref().map_or(0, |s| s.topology_counter()));
    let mut response = Document::new();
    let addr = format!("{host}:{port}");
    let (applied, committed) = optimes(ctx);
    let term = ctx.storage.as_ref().map_or(1, |s| s.current_term());
    let election = election_id(term);
    response.insert("topologyVersion", topology);
    response.insert("hosts", vec![Bson::String(addr.clone())]);
    response.insert("setName", set_name.clone());
    response.insert("setVersion", 1_i32);
    response.insert(primary_flag, !stepped_down);
    // Measured on a single-node replica set (mongod 8.2.11, 2026-09-29):
    // while a node is stepped down it reports `secondary: true` and DROPS
    // both `primary` and `electionId` -- there is no known primary and no
    // election it won. Reporting a primary that is not writable is the
    // combination SDAM cannot make sense of.
    response.insert("secondary", stepped_down);
    if !stepped_down {
        response.insert("primary", addr.clone());
    }
    response.insert("me", addr);
    if !stepped_down {
        response.insert("electionId", election);
    }
    response.insert(
        "lastWrite",
        doc! {
            "opTime": {"ts": applied, "t": term},
            "lastWriteDate": written_at(applied),
            "majorityOpTime": {"ts": committed, "t": term},
            "majorityWriteDate": written_at(committed),
        },
    );
    Some(response)
}

/// `hello` / `isMaster` / `ismaster`. Advertises a single-node `secantus`
/// replica-set primary when a set name is configured (so pymongo's topology
/// machinery accepts change streams), else a plain standalone primary.
///
/// The reply is mongod 8.2.11's, key for key (measured 2026-10-13 on a
/// replica-set member and on a standalone):
///
/// - `hello` answers `isWritablePrimary` and the two older names answer
///   `ismaster`; neither reply carries both.
/// - `helloOk` is echoed first, and only to a request that carried it.
/// - `connectionId` is an int32, `topologyVersion.counter` and
///   `lastWrite.opTime.t` are int64.
/// - A set member leads with `topologyVersion`, `hosts`, `setName`; a
///   standalone leads with the primary flag. Empty `passives` and `arbiters`
///   are not sent.
pub fn hello(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let legacy = doc.keys().next().is_some_and(|name| name != "hello");
    let hello_ok = validate_hello_arguments(doc)?;

    let topology_counter = ctx.step_down.as_ref().map_or(0, |s| s.topology_counter());
    validate_awaitable_arguments(doc, topology_counter)?;

    // The driver's `client` metadata comes with a connection's FIRST hello
    // and with no later one: mongod answers 186 to a second, whether or not
    // the first carried any. `currentOp` shows what was sent.
    let first_hello = ctx
        .conn_auth
        .as_ref()
        .and_then(|a| a.lock().ok().map(|g| !g.hello_seen))
        .unwrap_or(true);
    if let Some(client) = doc.get("client") {
        if !first_hello {
            return Err(CommandError::new(
                186,
                "ClientMetadataCannotBeMutated",
                "The client metadata document may only be sent in the first hello",
            ));
        }
        validate_client_metadata(client, true)?;
        if let (Some(conn_auth), Bson::Document(client)) = (ctx.conn_auth.as_ref(), client) {
            if let Ok(mut guard) = conn_auth.lock() {
                guard.client_metadata = Some(client.clone());
            }
        }
    }

    // Settled after the arguments, the awaitable fields and the `client`
    // metadata are accepted, and before `saslSupportedMechs` and
    // `speculativeAuthenticate` are looked at: an error from either of those
    // still leaves the new compressors in place (mongod 8.2.11, 2026-10-15).
    let compression = negotiate_compression(doc, ctx);
    if let Some(Bson::Document(client)) = doc.get("client") {
        log_client_metadata(client, compression.as_deref().unwrap_or_default(), ctx);
    }

    // `saslSupportedMechs: "<db>.<user>"` — drivers ask which mechanisms to
    // attempt for a principal. mongod 8.2.11 lists the user's own SCRAM
    // mechanisms, OMITS the field for an unknown user, and refuses a name with
    // no `.` (measured 2026-09-30). This always said `["SCRAM-SHA-256"]`.
    let mut mechanisms = None;
    if let Ok(principal) = doc.get_str("saslSupportedMechs") {
        let Some((db, user)) = principal.split_once('.') else {
            return Err(CommandError::new(
                2,
                "BadValue",
                "UserName must contain a '.' separated database.user pair",
            ));
        };
        mechanisms = user_scram_mechanisms(ctx, db, user);
    }
    if matches!(doc.get("speculativeAuthenticate"), Some(Bson::Document(spec)) if spec.is_empty()) {
        return Err(CommandError::new(
            2,
            "BadValue",
            "hello.speculativeAuthenticate must be a non-empty Object",
        ));
    }

    let now = DateTime::now();
    // Inside a `replSetStepDown` window this node is a SECONDARY. The SDAM spec
    // reads these two fields to place the server in the topology, so they must
    // flip together with the write refusal -- a server that keeps claiming to be
    // primary while rejecting every write is worse than either alone.
    let stepped_down = ctx.step_down.as_ref().is_some_and(|s| s.is_stepped_down());
    let primary_flag = if legacy {
        "ismaster"
    } else {
        "isWritablePrimary"
    };

    let mut response = Document::new();
    // mongod answers `compression` before anything else, `helloOk` included.
    if let Some(names) = compression {
        response.insert("compression", names);
    }
    // A driver puts `helloOk: true` in its handshake to ask whether this server
    // understands the modern `hello`; the server echoes it back to say yes, and
    // the driver then uses `hello` for the life of the connection. Measured on
    // mongod 8.2.11 (2026-09-29): echoed ONLY when the client asked, over both
    // OP_QUERY and OP_MSG.
    //
    // Omitting it is not cosmetic. Without the echo every modern driver decides
    // this server predates `hello` and falls back to the LEGACY `isMaster` on
    // every connection -- which is what mongo-go-driver's SDAM monitor did,
    // taking a different monitoring path from the one it takes against mongod
    // and failing `TestSDAMProse/heartbeats_processed_more_frequently` with 12
    // messages where the formula allows 10.
    if hello_ok {
        response.insert("helloOk", true);
    }

    if let Some(member) = member_fields(ctx, primary_flag) {
        response.extend(member);
    } else {
        response.insert(primary_flag, !stepped_down);
        response.insert("topologyVersion", topology_version(topology_counter));
    }
    response.insert("maxBsonObjectSize", MAX_BSON_OBJECT_SIZE);
    response.insert("maxMessageSizeBytes", MAX_MESSAGE_SIZE);
    response.insert("maxWriteBatchSize", 100_000_i32);
    response.insert("localTime", now);
    // `localLogicalSessionTimeoutMinutes`, which the server may have been
    // started with.
    let timeout =
        ctx.server_params
            .as_ref()
            .map_or(crate::logical_sessions::DEFAULT_TIMEOUT_MINUTES, |p| {
                p.number(
                    "localLogicalSessionTimeoutMinutes",
                    crate::logical_sessions::DEFAULT_TIMEOUT_MINUTES,
                )
            });
    response.insert(
        "logicalSessionTimeoutMinutes",
        i32::try_from(timeout).unwrap_or(i32::MAX),
    );
    // An int32, as mongod sends it; a driver reads either width.
    response.insert("connectionId", ctx.connection_id as i32);
    response.insert("minWireVersion", 0_i32);
    response.insert("maxWireVersion", WIRE_VERSION);
    response.insert("readOnly", false);
    if ctx.require_auth {
        response.insert("accessControlEnabled", true);
    }
    if let Some(mechs) = mechanisms {
        response.insert("saslSupportedMechs", mechs);
    }
    response.insert("ok", 1.0);

    if let Some(conn_auth) = ctx.conn_auth.as_ref() {
        if let Ok(mut guard) = conn_auth.lock() {
            guard.hello_seen = true;
        }
    }
    Ok(response)
}

fn wrong_type(path: &str, value: &Bson, expected: &str) -> CommandError {
    CommandError::new(
        14,
        "TypeMismatch",
        format!(
            "BSON field '{path}' is the wrong type '{}', expected {expected}",
            secantus_core::query::bson_type_name(value)
        ),
    )
}

/// The fields of `hello` mongod's parser types, in the order they were sent
/// (measured 8.2.11, 2026-10-13). A `null` is an absent field, the path says
/// `hello.` for the older names too, and a field the parser does not know is
/// accepted. Returns whether the client asked for `helloOk`.
///
/// `compression` is checked here and answered by [`negotiate_compression`].
/// An empty `speculativeAuthenticate` is refused later, after
/// `saslSupportedMechs`, where mongod refuses it.
fn validate_hello_arguments(doc: &Document) -> Result<bool, CommandError> {
    let mut hello_ok = false;
    for (key, value) in doc {
        if matches!(value, Bson::Null) {
            continue;
        }
        let path = format!("hello.{key}");
        match (key.as_str(), value) {
            // Echoed for any bool or number, `false` and `0` included: the
            // field being there is the question.
            ("helloOk", v) => match crate::util::truthy_number_or_bool(v) {
                Some(_) => hello_ok = true,
                None => {
                    return Err(wrong_type(
                        &path,
                        v,
                        "types '[bool, long, int, decimal, double]'",
                    ))
                }
            },
            ("compression", Bson::Array(names)) => {
                for (i, name) in names.iter().enumerate() {
                    if !matches!(name, Bson::String(_)) {
                        return Err(wrong_type(&format!("{path}.{i}"), name, "type 'string'"));
                    }
                }
            }
            ("compression", v) => return Err(wrong_type(&path, v, "type 'array'")),
            ("saslSupportedMechs", Bson::String(_) | Bson::Document(_)) => {}
            ("saslSupportedMechs", v) => {
                return Err(wrong_type(&path, v, "types '[object, string]'"))
            }
            ("loadBalanced", Bson::Boolean(_)) => {}
            ("loadBalanced", v) => return Err(wrong_type(&path, v, "type 'bool'")),
            ("internalClient", Bson::Document(_)) => {}
            ("internalClient", v) => return Err(wrong_type(&path, v, "type 'object'")),
            ("speculativeAuthenticate", Bson::Document(_)) => {}
            ("speculativeAuthenticate", v) => return Err(wrong_type(&path, v, "type 'object'")),
            _ => {}
        }
    }
    Ok(hello_ok)
}

/// The compressors a `hello` settles on for this connection, as mongod 8.2.11
/// settles them (measured 2026-10-15 over `hello`, `isMaster` and `ismaster`,
/// by `OP_MSG` and by `OP_QUERY`):
///
/// - A `compression` array replaces the connection's list with the names it
///   holds that this server speaks (`snappy`, `zstd`, `zlib`), in the
///   client's order, repeats kept; `noop`, `"ZLIB"` and unknown names drop.
///   An empty array, or one naming none of the three, clears it.
/// - A `hello` without the field, or with `null` there, keeps the list.
/// - The list, when it is not empty, is answered, by every `hello`.
///
/// Settling the list does not decide what the connection may send: mongod
/// decompresses a request under any compressor it has enabled, negotiated or
/// not, and answers it under the same one (`secantus-server`).
/// mongod 8.2.11's `client metadata` line (NETWORK 51800), written when a
/// connection's first `hello` brings the driver's document, after the
/// compressors are settled and before anything else in the request can fail
/// (measured 2026-11-07: a `saslSupportedMechs` refusal still logs it; a
/// `hello` with no `client` logs nothing).
fn log_client_metadata(client: &Document, compressors: &[String], ctx: &CommandContext) {
    let Some(logs) = ctx.logs.as_ref() else {
        return;
    };
    let remote = ctx
        .conn_auth
        .as_ref()
        .and_then(|a| a.lock().ok().and_then(|g| g.peer_address.clone()))
        .unwrap_or_else(|| "unknown".to_string());
    let thread = format!("conn{}", ctx.connection_id);
    logs.log(
        crate::logbuf::LogEntry::new("I", "NETWORK", 51800, thread.clone(), "client metadata")
            .attr(doc! {
                "remote": remote,
                "client": thread,
                "negotiatedCompressors": compressors,
                "doc": client.clone(),
            }),
    );
}

/// mongod's `Received first command on ingress connection since session
/// start or auth handshake` (NETWORK 6788700), from its
/// `IngressHandshakeMetrics` (measured 8.2.11, 2026-11-07). A handshake
/// command -- `hello` / `isMaster`, or an authentication step -- restarts
/// the clock, which starts when the connection does; the first command of
/// any other kind writes the line, once a connection, with the milliseconds
/// since. A command neither server knows does not count (`{nosuchcmd: 1}`
/// leaves the line to the next command). Called as the command is about
/// to run, so one refused before it runs -- for its fields, its namespace,
/// its concerns, its authorization -- is passed over (RM-386); `received`
/// is when it arrived.
pub(crate) fn note_command(name: &str, ctx: &CommandContext, received: std::time::Instant) {
    let known = crate::lookup(name).is_some() || crate::mongod_commands::row(name).is_some();
    if !known {
        return;
    }
    let Some(mut guard) = ctx.conn_auth.as_ref().and_then(|a| a.lock().ok()) else {
        return;
    };
    let Some(since) = guard.awaiting_first_command else {
        return;
    };
    if matches!(
        name,
        "hello" | "isMaster" | "ismaster" | "saslStart" | "saslContinue" | "authenticate"
    ) {
        guard.awaiting_first_command = Some(received);
        return;
    }
    guard.awaiting_first_command = None;
    drop(guard);
    if let Some(logs) = ctx.logs.as_ref() {
        let elapsed = received.saturating_duration_since(since).as_millis() as i64;
        logs.log(
            crate::logbuf::LogEntry::new(
                "I",
                "NETWORK",
                6788700,
                format!("conn{}", ctx.connection_id),
                "Received first command on ingress connection since session start or auth \
                 handshake",
            )
            .attr(doc! {"elapsedMillis": elapsed}),
        );
    }
}

fn negotiate_compression(doc: &Document, ctx: &CommandContext) -> Option<Vec<String>> {
    let offered = match doc.get("compression") {
        Some(Bson::Array(names)) => Some(
            names
                .iter()
                .filter_map(|n| match n {
                    Bson::String(name) => secantus_wire::Compressor::from_name(name),
                    _ => None,
                })
                .map(|c| c.name().to_string())
                .collect::<Vec<_>>(),
        ),
        _ => None,
    };
    let names = match ctx.conn_auth.as_ref().and_then(|a| a.lock().ok()) {
        Some(mut guard) => {
            if let Some(offered) = offered {
                guard.compressors = offered;
            }
            guard.compressors.clone()
        }
        // No connection state (a handshake-only context): answer this
        // request's own list.
        None => offered.unwrap_or_default(),
    };
    (!names.is_empty()).then_some(names)
}

/// mongod's check of a driver's `client` metadata (measured 8.2.11,
/// 2026-10-13). The document is at most 512 bytes when it comes with `hello`
/// (`sized`; the internal `$client` field is not measured). Its fields are
/// read in the order sent, each sub-document finished before the next, and
/// only then is a missing `driver` or `os` reported. Unknown fields pass.
pub(crate) fn validate_client_metadata(client: &Bson, sized: bool) -> Result<(), CommandError> {
    const WHERE: &str = "in the client metadata document";
    let Bson::Document(client) = client else {
        return Err(CommandError::new(
            14,
            "TypeMismatch",
            "The client metadata document must be a document",
        ));
    };
    if sized && crate::bsondoc::to_vec(client).map_or(0, |b| b.len()) > 512 {
        return Err(CommandError::new(
            185,
            "ClientMetadataDocumentTooLarge",
            "The client metadata document must be less than or equal to 512 bytes",
        ));
    }
    let not_document = |field: &str| {
        CommandError::new(
            14,
            "TypeMismatch",
            format!("The '{field}' field is required to be a BSON document {WHERE}"),
        )
    };
    let not_string = |field: &str| {
        CommandError::new(
            14,
            "TypeMismatch",
            format!("The '{field}' field must be a string {WHERE}"),
        )
    };
    let missing = |what: &str, field: &str| {
        CommandError::new(
            183,
            "ClientMetadataMissingField",
            format!("Missing required {what} '{field}' {WHERE}"),
        )
    };
    // Each required string of a sub-document: a wrong type as it is met,
    // then the first one absent.
    let strings = |parent: &str, sub: &Document, required: &[&str]| {
        for (key, value) in sub {
            if required.contains(&key.as_str()) && !matches!(value, Bson::String(_)) {
                return Err(not_string(&format!("{parent}.{key}")));
            }
        }
        match required.iter().find(|name| !sub.contains_key(**name)) {
            Some(name) => Err(missing("field", &format!("{parent}.{name}"))),
            None => Ok(()),
        }
    };
    for (key, value) in client {
        match (key.as_str(), value) {
            ("application", Bson::Document(app)) => match app.get("name") {
                Some(Bson::String(name)) if name.len() > 128 => {
                    return Err(CommandError::new(
                        184,
                        "ClientMetadataAppNameTooLarge",
                        format!(
                            "The 'application.name' field must be less then or equal to 128 \
                             bytes {WHERE}"
                        ),
                    ));
                }
                Some(Bson::String(_)) | None => {}
                Some(_) => return Err(not_string("application.name")),
            },
            ("driver", Bson::Document(driver)) => strings("driver", driver, &["name", "version"])?,
            ("os", Bson::Document(os)) => strings("os", os, &["type"])?,
            ("application" | "driver" | "os", _) => return Err(not_document(key)),
            _ => {}
        }
    }
    for required in ["driver", "os"] {
        if !client.contains_key(required) {
            return Err(missing("sub-document", required));
        }
    }
    Ok(())
}

/// `ping` — the trivial liveness probe.
pub fn ping(_doc: &Document, _ctx: &mut CommandContext) -> HandlerResult {
    Ok(doc! { "ok": 1.0 })
}

/// `replSetGetStatus`. SecantusDB advertises a single-node `secantus` replica
/// set in `hello` (so pymongo's change-stream topology accepts it) but is not a
/// real replica set with a member roster. Return exactly what a standalone
/// mongod returns — `NoReplicationEnabled` (76) with the canonical "not running
/// with --replSet" message. Drivers and their harnesses special-case this
/// message to mean "standalone, skip replica-set-only behaviour" (e.g.
/// libmongoc's `test_framework_replset_member_count`), whereas a bare
/// CommandNotFound (59) is an unexpected error that aborts the harness — which
/// truncated the entire C-driver gauge after the first suite. Mirrors
/// `commands.py::_repl_set_get_status`.
pub fn repl_set_get_status(_doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    // When a set name is configured, `hello` already advertises this node as a
    // single-node replica-set primary (that is what makes drivers accept change
    // streams). Report a matching one-member roster here rather than the
    // standalone error, so the two answers agree.
    //
    // Driver test harnesses read the roster to decide whether replica-set-only
    // behaviour is available: libmongoc's `test_framework_replset_member_count`
    // counts `members`, and with zero it skips every `/change_stream` suite as
    // "standalone" — which is why those suites were excluded from the C gauge
    // entirely. One live member makes them run.
    //
    // With no set name (`--replica-set-name` off) this is a genuine standalone
    // and the `NoReplicationEnabled` error is still the honest answer; harnesses
    // special-case that message to mean "skip replica-set-only behaviour",
    // whereas a bare CommandNotFound aborts them.
    let (Some(set_name), Some((host, port))) =
        (ctx.replica_set_name.as_ref(), ctx.server_address.as_ref())
    else {
        return Ok(doc! {
            "ok": 0.0,
            "errmsg": "not running with --replSet",
            "code": 76_i32,
            "codeName": "NoReplicationEnabled",
        });
    };
    let addr = format!("{host}:{port}");
    let (applied, committed) = optimes(ctx);
    let stable = ctx
        .storage
        .as_ref()
        .map(|s| s.stable_checkpoint_seq())
        .filter(|seq| *seq > 0)
        .map_or(committed, crate::storage::position_ts);
    let now = bson::DateTime::now();
    let term = ctx.storage.as_ref().map_or(1, |s| s.current_term());
    let optime = doc! { "ts": applied, "t": term };
    let committed_optime = doc! { "ts": committed, "t": term };
    // A one-member set elects itself as it starts: this server's election
    // is its start, the term it began is 1, and the opTime it had then is
    // the start's, in no term yet (`t: -1`). mongod's keys, types and order
    // (8.2.11, 2026-10-15).
    let elected = process_started();
    let at_election = doc! {
        "ts": Bson::Timestamp(bson::Timestamp {
            time: (elected.timestamp_millis() / 1000) as u32,
            increment: 1,
        }),
        "t": -1_i64,
    };
    let election_metrics = doc! {
        "lastElectionReason": "electionTimeout",
        "lastElectionDate": elected,
        "electionTerm": term,
        "lastCommittedOpTimeAtElection": at_election.clone(),
        "lastSeenWrittenOpTimeAtElection": at_election.clone(),
        "lastSeenOpTimeAtElection": at_election,
        "numVotesNeeded": 1_i32,
        "priorityAtElection": 1.0,
        "electionTimeoutMillis": 10_000_i64,
        "newTermStartDate": elected,
        "wMajorityWriteAvailabilityDate": elected,
    };
    Ok(doc! {
        "set": set_name.clone(),
        "date": now,
        "myState": 1_i32,
        "term": term,
        "syncSourceHost": "",
        "syncSourceId": -1_i32,
        "heartbeatIntervalMillis": 2000_i64,
        "majorityVoteCount": 1_i32,
        "writeMajorityCount": 1_i32,
        "votingMembersCount": 1_i32,
        "writableVotingMembersCount": 1_i32,
        "optimes": {
            "lastCommittedOpTime": committed_optime.clone(),
            "lastCommittedWallTime": written_at(committed),
            "readConcernMajorityOpTime": committed_optime.clone(),
            "appliedOpTime": optime.clone(),
            "durableOpTime": committed_optime,
            "lastAppliedWallTime": written_at(applied),
            "lastDurableWallTime": written_at(committed),
        },
        "lastStableRecoveryTimestamp": stable,
        "electionCandidateMetrics": election_metrics,
        "members": [
            {
                "_id": 0_i32,
                "name": addr,
                "health": 1.0,
                "state": 1_i32,
                "stateStr": "PRIMARY",
                "uptime": 0_i32,
                "optime": optime.clone(),
                "optimeDate": written_at(applied),
                "lastAppliedWallTime": written_at(applied),
                "lastDurableWallTime": written_at(committed),
                "syncSourceHost": "",
                "syncSourceId": -1_i32,
                "infoMessage": "",
                "electionTime": Bson::Timestamp(ctx.cluster_time),
                "electionDate": now,
                "configVersion": 1_i32,
                "configTerm": 1_i64,
                "self": true,
            }
        ],
        "ok": 1.0,
    })
}

/// `buildInfo` / `buildinfo`. `version` stays at the MongoDB-compatibility value
/// so drivers enable the right feature flags; `secantusVersion` marks the actual
/// build (the crate version here; `commands.py` reads `secantus.__version__`).
pub fn build_info(_doc: &Document, _ctx: &mut CommandContext) -> HandlerResult {
    let mut reply = build_info_document();
    reply.insert("ok", 1.0);
    Ok(reply)
}

/// The build's architecture as mongod names it in `buildInfo`'s
/// `buildEnvironment` (`distarch`, `target_arch`) and the `Build Info`
/// startup line. mongod takes the platform's own name, not the compiler's:
/// macOS arm64 mongod 8.2.11 says `arm64` (measured 2026-11-13), where Rust's
/// `std::env::consts::ARCH` says `aarch64`; Linux names agree with Rust's
/// (`x86_64`, and `aarch64` on Linux arm64).
pub const BUILD_ARCH: &str = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    "arm64"
} else {
    std::env::consts::ARCH
};

/// The build's `target_os` as mongod names it: `macOS` on macOS (mongod
/// 8.2.11, measured 2026-12-01), where Rust says `macos`.
const BUILD_OS: &str = if cfg!(target_os = "macos") {
    "macOS"
} else {
    std::env::consts::OS
};

/// What `buildInfo` reports, without its `ok`: also the `buildinfo` of each
/// `local.startup_log` record, as mongod writes both from one builder.
pub fn build_info_document() -> Document {
    // mongod's keys in mongod's order (8.2.11), each saying what is true of
    // THIS build: no source modules, no script engine, a Rust compiler, and
    // WiredTiger as the one storage engine. `maxBsonObjectSize` is an int64
    // here and an int32 in `hello`, as on mongod.
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut info = doc! {
        "version": SERVER_VERSION,
        "secantusVersion": env!("CARGO_PKG_VERSION"),
        "versionArray": SERVER_VERSION_ARRAY.iter().map(|n| Bson::Int32(*n)).collect::<Vec<_>>(),
        "gitVersion": "0".repeat(40),
        "modules": Vec::<Bson>::new(),
        "allocator": "mimalloc",
        "javascriptEngine": "none",
        "sysinfo": "deprecated",
        "openssl": {"running": "rustls"},
        "buildEnvironment": {
            "distmod": "",
            "distarch": BUILD_ARCH,
            "cc": "rustc",
            "ccflags": "",
            "cxx": "",
            "cxxflags": "",
            "linkflags": "",
            "target_arch": BUILD_ARCH,
            "target_os": BUILD_OS,
            "cppdefines": "",
        },
        "bits": 64_i32,
        "debug": cfg!(debug_assertions),
        "maxBsonObjectSize": Bson::Int64(i64::from(MAX_BSON_OBJECT_SIZE)),
    };
    #[cfg(target_os = "macos")]
    info.insert("macOS", crate::hostinfo::macos_build_info());
    info.insert("storageEngines", vec!["wiredTiger"]);
    info
}

/// `maxAwaitTimeMS` as mongod reads it: any number, truncated toward zero.
/// `None` when absent, `null` or not a number (the handler has already refused
/// a non-number by the time the server asks).
pub fn max_await_time_ms(doc: &Document) -> Option<i64> {
    match doc.get("maxAwaitTimeMS")? {
        Bson::Int32(n) => Some(i64::from(*n)),
        Bson::Int64(n) => Some(*n),
        Bson::Double(d) => Some(d.trunc() as i64),
        Bson::Decimal128(d) => d.to_string().parse::<f64>().ok().map(|f| f.trunc() as i64),
        _ => None,
    }
}

/// True when an awaitable `hello` names the topology this server is in NOW --
/// same `processId`, same counter -- which is the only case mongod HOLDS the
/// reply for `maxAwaitTimeMS`. A different process (the client last saw
/// another server, or this one before a restart) or an older counter means the
/// client is out of date, and mongod answers at once so it catches up.
/// Measured 8.2.11 (2026-09-30), streamed and not.
pub fn awaitable_topology_is_current(doc: &Document, counter: i64) -> bool {
    let Ok(tv) = doc.get_document("topologyVersion") else {
        return false;
    };
    tv.get_object_id("processId").ok() == Some(hello_process_id())
        && tv.get_i64("counter").ok() == Some(counter)
}

/// mongod's parse of the awaitable-hello arguments, in its order (measured
/// 8.2.11, 2026-09-30). Every shape below was ACCEPTED here before, and a
/// malformed or newer-than-ours `topologyVersion` was simply waited on.
///
/// 1. IDL parse, field by field in document order: `topologyVersion` must be an
///    object whose `processId` is an ObjectId and whose `counter` is a LONG (an
///    int32 counter is a type error), with no other field, and with `counter`
///    reported missing before `processId`; `maxAwaitTimeMS` must be a number
///    and, truncated toward zero, not negative. `null` is absent for both. The
///    path says `hello.` for `isMaster` too.
/// 2. The pair: either one without the other is 31368.
/// 3. The counter: negative is 31372; for THIS process, newer than ours is
///    31382 (a counter from another process is merely stale, not an error).
fn validate_awaitable_arguments(doc: &Document, counter: i64) -> Result<(), CommandError> {
    let type_mismatch = |path: &str, v: &Bson, expected: &str| {
        CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field '{path}' is the wrong type '{}', expected {expected}",
                secantus_core::query::bson_type_name(v)
            ),
        )
    };
    let mut topology: Option<&Document> = None;
    let mut max_await = false;
    for (key, value) in doc {
        match (key.as_str(), value) {
            ("topologyVersion", Bson::Null) | ("maxAwaitTimeMS", Bson::Null) => {}
            ("topologyVersion", Bson::Document(tv)) => {
                for (field, v) in tv {
                    let path = format!("hello.topologyVersion.{field}");
                    match (field.as_str(), v) {
                        ("processId", Bson::ObjectId(_)) | ("counter", Bson::Int64(_)) => {}
                        ("processId", v) => {
                            return Err(type_mismatch(&path, v, "type 'objectId'"));
                        }
                        ("counter", v) => return Err(type_mismatch(&path, v, "type 'long'")),
                        _ => {
                            return Err(CommandError::new(
                                40415,
                                "IDLUnknownField",
                                format!("BSON field '{path}' is an unknown field."),
                            ))
                        }
                    }
                }
                for required in ["counter", "processId"] {
                    if !tv.contains_key(required) {
                        return Err(CommandError::new(
                            40414,
                            "IDLFailedToParse",
                            format!(
                                "BSON field 'hello.topologyVersion.{required}' is missing but a \
                                 required field"
                            ),
                        ));
                    }
                }
                topology = Some(tv);
            }
            ("topologyVersion", v) => {
                return Err(type_mismatch("hello.topologyVersion", v, "type 'object'"));
            }
            ("maxAwaitTimeMS", v) => {
                let Some(ms) = max_await_time_ms(doc) else {
                    return Err(type_mismatch(
                        "hello.maxAwaitTimeMS",
                        v,
                        "types '[int, decimal, long, double]'",
                    ));
                };
                if ms < 0 {
                    return Err(CommandError::new(
                        2,
                        "BadValue",
                        format!(
                            "BSON field 'maxAwaitTimeMS' value must be >= 0, actual value '{ms}'"
                        ),
                    ));
                }
                max_await = true;
            }
            _ => {}
        }
    }
    match (topology, max_await) {
        (None, true) => Err(CommandError::new(
            31368,
            "Location31368",
            "A request with 'maxAwaitTimeMS' must include a 'topologyVersion'",
        )),
        (Some(_), false) => Err(CommandError::new(
            31368,
            "Location31368",
            "A request with a 'topologyVersion' must include 'maxAwaitTimeMS'",
        )),
        (Some(tv), true) => {
            let theirs = tv.get_i64("counter").unwrap_or(0);
            if theirs < 0 {
                return Err(CommandError::new(
                    31372,
                    "Location31372",
                    "topologyVersion must have a non-negative counter",
                ));
            }
            if tv.get_object_id("processId").ok() == Some(hello_process_id()) && theirs > counter {
                return Err(CommandError::new(
                    31382,
                    "Location31382",
                    format!(
                        "Received a topology version with counter: {theirs} which is greater \
                         than the server topology version counter: {counter}"
                    ),
                ));
            }
            Ok(())
        }
        (None, false) => Ok(()),
    }
}

/// The SCRAM mechanisms a stored user can authenticate with, in mongod's
/// order, or `None` when there is no such user.
fn user_scram_mechanisms(ctx: &CommandContext, db: &str, user: &str) -> Option<Vec<Bson>> {
    let bytes = ctx.storage.as_deref()?.get_user(db, user).ok()??;
    let record = secantus_core::bsondoc::from_bytes(bytes.as_slice()).ok()?;
    let creds = record.get_document("credentials").ok();
    Some(
        ["SCRAM-SHA-1", "SCRAM-SHA-256"]
            .into_iter()
            .filter(|m| creds.is_some_and(|c| c.contains_key(*m)))
            .map(|m| Bson::String(m.to_string()))
            .collect(),
    )
}

/// The last applied optime and the last majority-committed one: the newest
/// oplog entry, and the newest the journal holds. A handshake with no store,
/// or a store with no oplog, has the cluster's time for both.
fn optimes(ctx: &CommandContext) -> (Timestamp, Timestamp) {
    let Some(storage) = ctx.storage.as_ref() else {
        return (ctx.cluster_time, ctx.cluster_time);
    };
    // Read first, so that it is never the later of the two.
    let committed = storage.majority_tail_seq();
    let applied = i64::try_from(storage.latest_oplog_entry()).unwrap_or(0);
    if applied == 0 {
        let now = storage.current_cluster_time();
        return (now, now);
    }
    (
        crate::storage::position_ts(applied.max(committed)),
        crate::storage::position_ts(committed),
    )
}

/// When the write at `at` was made, to the second: the timestamp's own
/// seconds, as mongod reports its write dates.
fn written_at(at: Timestamp) -> DateTime {
    DateTime::from_millis(i64::from(at.time) * 1000)
}

/// The `electionId` mongod reports for `term`: `OID::fromTerm`, the
/// largest timestamp (`7fffffff`) then the term as eight big-endian bytes.
pub(crate) fn election_id(term: i64) -> ObjectId {
    let mut bytes = [0u8; 12];
    bytes[..4].copy_from_slice(&0x7fff_ffff_u32.to_be_bytes());
    bytes[4..].copy_from_slice(&term.to_be_bytes());
    ObjectId::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    #[test]
    fn election_id_is_mongods_oid_from_term() {
        assert_eq!(super::election_id(1).to_hex(), "7fffffff0000000000000001");
        assert_eq!(super::election_id(258).to_hex(), "7fffffff0000000000000102");
    }

    use super::*;

    fn code_of(doc: Document) -> Option<i32> {
        validate_awaitable_arguments(&doc, 3).err().map(|e| e.code)
    }

    /// `buildInfo` names the architecture as mongod's build for the same
    /// platform does: `arm64` on macOS arm64 (8.2.11), Rust's name elsewhere.
    #[test]
    fn build_environment_names_the_architecture_as_mongod_does() {
        let info = build_info_document();
        let env = info.get_document("buildEnvironment").unwrap();
        let expected = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            "arm64"
        } else {
            std::env::consts::ARCH
        };
        assert_eq!(env.get_str("distarch").unwrap(), expected);
        assert_eq!(env.get_str("target_arch").unwrap(), expected);
    }

    /// mongod's parse of the awaitable-hello arguments, measured 8.2.11.
    #[test]
    fn awaitable_arguments_are_parsed_as_mongod_does() {
        let pid = hello_process_id();
        let tv = doc! {"processId": pid, "counter": 3_i64};
        assert_eq!(
            code_of(doc! {"hello": 1, "topologyVersion": tv.clone(), "maxAwaitTimeMS": 5}),
            None
        );
        assert_eq!(code_of(doc! {"hello": 1}), None);
        assert_eq!(
            code_of(doc! {"hello": 1, "topologyVersion": Bson::Null, "maxAwaitTimeMS": Bson::Null}),
            None
        );
        // An int32 counter is a type error: the field is a long.
        assert_eq!(
            code_of(
                doc! {"hello": 1, "topologyVersion": {"processId": pid, "counter": 3_i32}, "maxAwaitTimeMS": 5}
            ),
            Some(14)
        );
        assert_eq!(
            code_of(doc! {"hello": 1, "topologyVersion": 1, "maxAwaitTimeMS": 5}),
            Some(14)
        );
        assert_eq!(
            code_of(doc! {"hello": 1, "topologyVersion": {"processId": pid}, "maxAwaitTimeMS": 5}),
            Some(40414)
        );
        assert_eq!(
            code_of(
                doc! {"hello": 1, "topologyVersion": {"processId": pid, "counter": 3_i64, "z": 1}, "maxAwaitTimeMS": 5}
            ),
            Some(40415)
        );
        assert_eq!(
            code_of(doc! {"hello": 1, "topologyVersion": tv.clone(), "maxAwaitTimeMS": "x"}),
            Some(14)
        );
        assert_eq!(
            code_of(doc! {"hello": 1, "topologyVersion": tv.clone(), "maxAwaitTimeMS": -1}),
            Some(2)
        );
        // -0.5 truncates to 0, which is allowed.
        assert_eq!(
            code_of(doc! {"hello": 1, "topologyVersion": tv.clone(), "maxAwaitTimeMS": -0.5}),
            None
        );
        assert_eq!(
            code_of(doc! {"hello": 1, "topologyVersion": tv.clone()}),
            Some(31368)
        );
        assert_eq!(code_of(doc! {"hello": 1, "maxAwaitTimeMS": 5}), Some(31368));
        assert_eq!(
            code_of(
                doc! {"hello": 1, "topologyVersion": {"processId": pid, "counter": -1_i64}, "maxAwaitTimeMS": 5}
            ),
            Some(31372)
        );
        // Newer than ours is an error for THIS process, merely stale for another.
        assert_eq!(
            code_of(
                doc! {"hello": 1, "topologyVersion": {"processId": pid, "counter": 4_i64}, "maxAwaitTimeMS": 5}
            ),
            Some(31382)
        );
        assert_eq!(
            code_of(
                doc! {"hello": 1, "topologyVersion": {"processId": ObjectId::new(), "counter": 4_i64}, "maxAwaitTimeMS": 5}
            ),
            None
        );
    }

    #[test]
    fn only_the_current_topology_is_held() {
        let pid = hello_process_id();
        let current = doc! {"topologyVersion": {"processId": pid, "counter": 3_i64}};
        assert!(awaitable_topology_is_current(&current, 3));
        assert!(!awaitable_topology_is_current(&current, 4));
        let other = doc! {"topologyVersion": {"processId": ObjectId::new(), "counter": 3_i64}};
        assert!(!awaitable_topology_is_current(&other, 3));
    }

    /// With a set name configured, `hello` already claims to be a replica-set
    /// primary; `replSetGetStatus` has to agree. Driver harnesses count the
    /// `members` array to decide whether replica-set behaviour is available —
    /// libmongoc's `test_framework_replset_member_count` skipped every
    /// `/change_stream` suite while this reported zero.
    #[test]
    fn repl_set_get_status_reports_one_live_member_when_a_set_is_configured() {
        let mut ctx = CommandContext::new(1);
        ctx.replica_set_name = Some("secantus".to_string());
        ctx.server_address = Some(("127.0.0.1".to_string(), 27017));
        let r = repl_set_get_status(&doc! {"replSetGetStatus": 1}, &mut ctx).unwrap();
        assert_eq!(r.get_f64("ok").unwrap(), 1.0, "{r:?}");
        assert_eq!(r.get_str("set").unwrap(), "secantus");
        assert_eq!(r.get_i32("myState").unwrap(), 1);
        let members = r.get_array("members").unwrap();
        assert_eq!(members.len(), 1, "one live member: {r:?}");
        let m = members[0].as_document().unwrap();
        assert_eq!(m.get_str("stateStr").unwrap(), "PRIMARY");
        assert_eq!(m.get_str("name").unwrap(), "127.0.0.1:27017");
        assert_eq!(m.get_f64("health").unwrap(), 1.0);
        assert!(m.get_bool("self").unwrap());
    }

    /// Without a set name this really is a standalone, and the
    /// `NoReplicationEnabled` error is the honest answer — harnesses read that
    /// message as "skip replica-set-only behaviour", where a bare
    /// CommandNotFound aborts them.
    #[test]
    fn repl_set_get_status_still_reports_standalone_without_a_set_name() {
        let mut ctx = CommandContext::new(1);
        let r = repl_set_get_status(&doc! {"replSetGetStatus": 1}, &mut ctx).unwrap();
        assert_eq!(r.get_f64("ok").unwrap(), 0.0);
        assert_eq!(r.get_str("codeName").unwrap(), "NoReplicationEnabled");
        assert!(r.get("members").is_none(), "no roster for a standalone");
    }

    fn logging_ctx() -> (CommandContext, std::sync::Arc<crate::logbuf::LogBuffer>) {
        let logs = std::sync::Arc::new(crate::logbuf::LogBuffer::new());
        let mut auth = crate::auth::ConnectionAuth::new();
        auth.peer_address = Some("127.0.0.1:5000".to_string());
        let ctx = CommandContext::new(7)
            .with_logs(logs.clone())
            .with_conn_auth(std::sync::Arc::new(std::sync::Mutex::new(auth)));
        (ctx, logs)
    }

    fn ids(logs: &crate::logbuf::LogBuffer) -> Vec<(i32, String)> {
        logs.tail(None)
            .iter()
            .map(|e| (e.id, e.ctx.clone()))
            .collect()
    }

    /// mongod 8.2.11 logs the first `hello`'s `client` document (51800) with
    /// the compressors it settled on, and a `hello` with none logs nothing
    /// (RM-305).
    #[test]
    fn the_first_hellos_client_metadata_is_logged() {
        let (mut ctx, logs) = logging_ctx();
        let client = doc! {"driver": {"name": "d", "version": "1"}, "os": {"type": "Darwin"}};
        hello(
            &doc! {"hello": 1, "client": client.clone(), "compression": ["zlib"]},
            &mut ctx,
        )
        .unwrap();
        let tail = logs.tail(None);
        assert_eq!(tail.len(), 1);
        assert_eq!((tail[0].id, tail[0].ctx.as_str()), (51800, "conn7"));
        assert_eq!(
            tail[0].attr,
            Some(doc! {
                "remote": "127.0.0.1:5000",
                "client": "conn7",
                "negotiatedCompressors": ["zlib"],
                "doc": client,
            })
        );
        let (mut ctx, logs) = logging_ctx();
        hello(&doc! {"hello": 1}, &mut ctx).unwrap();
        assert!(logs.is_empty());
    }

    /// The first command that is not part of the handshake writes 6788700,
    /// once, timed from the last handshake command; a command no server knows
    /// is passed over (mongod 8.2.11, RM-305).
    #[test]
    fn the_first_command_after_the_handshake_is_logged_once() {
        let (ctx, logs) = logging_ctx();
        let start = std::time::Instant::now();
        let later = |ms| start + std::time::Duration::from_millis(ms);
        note_command("hello", &ctx, later(100));
        note_command("saslStart", &ctx, later(200));
        note_command("nosuchcmd", &ctx, later(300));
        assert!(logs.is_empty());
        note_command("ping", &ctx, later(450));
        note_command("find", &ctx, later(900));
        assert_eq!(ids(&logs), vec![(6788700, "conn7".to_string())]);
        assert_eq!(
            logs.tail(None)[0].attr,
            Some(doc! {"elapsedMillis": 250_i64})
        );
    }

    /// A command refused before it runs -- `{find: 1}`, for its namespace --
    /// is passed over, and the next command writes 6788700 (mongod 8.2.11,
    /// RM-386).
    #[test]
    fn a_command_refused_before_it_runs_is_not_the_first_command() {
        let (mut ctx, logs) = logging_ctx();
        ctx.db_name = "admin".to_string();
        let first = |logs: &crate::logbuf::LogBuffer| {
            ids(logs)
                .into_iter()
                .filter(|(id, _)| *id == 6788700)
                .count()
        };
        let refused = crate::dispatch(&doc! {"find": 1, "$db": "admin"}, &mut ctx);
        assert_eq!(refused.get_i32("code"), Ok(73), "{refused:?}");
        assert_eq!(first(&logs), 0);
        crate::dispatch(&doc! {"ping": 1, "$db": "admin"}, &mut ctx);
        assert_eq!(first(&logs), 1);
    }

    /// A command its handler's parse refuses -- an unknown field, a field of
    /// the wrong type, an unknown pipeline stage, an `lsid` that is not a
    /// document -- is refused before it runs: it has not parsed (so it gets
    /// no `Slow query` line), and the next command writes 6788700 (mongod
    /// 8.2.11, RM-386). These need no storage: the parse refuses them first.
    #[test]
    fn a_command_its_handler_refuses_as_it_parses_never_runs() {
        for (refused, code) in [
            (doc! {"find": "c", "bogus": 1, "$db": "d"}, 40415),
            (doc! {"insert": "c", "documents": 1, "$db": "d"}, 14),
            (
                doc! {"aggregate": "c", "pipeline": [{"$bogus": 1}], "cursor": {}, "$db": "d"},
                40324,
            ),
            (doc! {"count": "c", "bogus": 1, "$db": "d"}, 40415),
            (doc! {"getMore": 5_i64, "collection": "", "$db": "d"}, 73),
            (doc! {"ping": 1, "lsid": 1, "$db": "admin"}, 14),
            (
                doc! {"explain": {"find": "c", "limit": "x"}, "$db": "d"},
                14,
            ),
            (
                doc! {"renameCollection": 5, "to": "d.x", "$db": "admin"},
                14,
            ),
        ] {
            let (mut ctx, logs) = logging_ctx();
            ctx.db_name = refused.get_str("$db").unwrap().to_string();
            let reply = crate::dispatch(&refused, &mut ctx);
            assert_eq!(reply.get_i32("code"), Ok(code), "{refused:?}: {reply:?}");
            assert!(!ctx.parsed, "{refused:?} parsed");
            let first = |logs: &crate::logbuf::LogBuffer| {
                ids(logs)
                    .into_iter()
                    .filter(|(id, _)| *id == 6788700)
                    .count()
            };
            assert_eq!(first(&logs), 0, "{refused:?} counted");
            ctx.db_name = "admin".to_string();
            crate::dispatch(&doc! {"ping": 1, "$db": "admin"}, &mut ctx);
            assert!(ctx.parsed);
            assert_eq!(first(&logs), 1, "{refused:?}");
        }
    }

    /// The topologyVersion processId must be identical across calls — a changing
    /// value makes drivers read a server "restart" and clear the connection pool.
    #[test]
    fn hello_process_id_is_stable_across_calls() {
        assert_eq!(hello_process_id(), hello_process_id());
    }
}
