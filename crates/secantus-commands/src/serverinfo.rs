//! Commands that say what the server and the connection are.
//!
//! `listCommands`, `logout`, `replSetGetConfig`,
//! `shardingState`, `fsyncUnlock`, `connectionStatus`, `whatsmyuri`,
//! `killOp`, `getLog` and `getParameter`, each as mongod 8.2.11 answers it
//! (`tools/probes/diagnostic_commands.py`, 2026-10-13). Before that probe
//! five of these answered `CommandNotFound`, `whatsmyuri` said port 0 to
//! every client, and `getParameter` answered `ok: 1` and nothing else for a
//! parameter it did not have.

use bson::spec::BinarySubtype;
use bson::{doc, Binary, Bson, Document};
use secantus_core::query::bson_type_name;

use crate::mongod_commands::{self, ADMIN_ONLY, API_V1, REQUIRES_AUTH, SECONDARY_OK};
use crate::{CommandContext, CommandError, HandlerResult};

fn wrong_type(path: &str, value: &Bson, expected: &str) -> CommandError {
    CommandError::new(
        14,
        "TypeMismatch",
        format!(
            "BSON field '{path}' is the wrong type '{}', expected {expected}",
            bson_type_name(value)
        ),
    )
}

/// A field where mongod takes a bool or any number: how it reads, `false`
/// when absent or null, and mongod's refusal of any other type.
pub(crate) fn flag(doc: &Document, command: &str, field: &str) -> Result<bool, CommandError> {
    match doc.get(field) {
        None | Some(Bson::Null) => Ok(false),
        Some(v) => crate::util::truthy_number_or_bool(v).ok_or_else(|| {
            wrong_type(
                &format!("{command}.{field}"),
                v,
                "types '[bool, long, int, decimal, double]'",
            )
        }),
    }
}

/// The argument of `usersInfo` / `rolesInfo`, checked as mongod checks it
/// (8.2.11): `1` for all of the database's, a name, a `{user|role, db}`
/// document, a list of those, or -- for users only, `for_all_dbs` -- a
/// `{forAllDBs: v}` document whose `v` is true in BSON's sense (a `0` or
/// `false` there makes it a `UserName` with a field it does not have).
/// `kind` is `UserName` or `RoleName` and `field` the name's own field.
/// Returns whether the request names its principals exactly, which the
/// detail options need.
pub(crate) fn principal_argument(
    arg: Option<&Bson>,
    kind: &str,
    field: &str,
    for_all_dbs: bool,
) -> Result<bool, CommandError> {
    let bad = |message: String| CommandError::new(2, "BadValue", message);
    let one = |value: &Bson| -> Result<(), CommandError> {
        match value {
            Bson::String(_) => Ok(()),
            Bson::Document(name) => {
                // A `UserName` refuses a field it does not have, before it
                // looks for the ones it needs; a `RoleName` ignores one.
                if let Some(unknown) = name
                    .keys()
                    .find(|k| k.as_str() != field && k.as_str() != "db")
                    .filter(|_| kind == "UserName")
                {
                    // mongod's own message closes no quote.
                    return Err(bad(format!(
                        "{kind} contains an unknown field named: '{unknown}"
                    )));
                }
                for required in [field, "db"] {
                    match name.get(required) {
                        Some(Bson::String(_)) => {}
                        None => {
                            return Err(bad(format!(
                                "{kind} must contain a field named: {required}"
                            )))
                        }
                        Some(other) => {
                            return Err(bad(format!(
                                "{kind} must contain a string field named: {required}. But, \
                                 has type {}",
                                bson_type_name(other)
                            )))
                        }
                    }
                }
                crate::ddl_checks::check_principal_db(name.get_str("db").unwrap_or_default())
            }
            _ => Err(bad(format!("{kind} must be either a string or an object"))),
        }
    };
    match arg {
        Some(Bson::Int32(1)) | Some(Bson::Int64(1)) => Ok(false),
        Some(Bson::Double(d)) if *d == 1.0 => Ok(false),
        Some(Bson::Document(all))
            if for_all_dbs
                && all.get("forAllDBs").is_some_and(|v| match v {
                    Bson::Null | Bson::Undefined => false,
                    v => crate::util::truthy_number_or_bool(v).unwrap_or(true),
                }) =>
        {
            Ok(false)
        }
        Some(Bson::Array(items)) => {
            items.iter().try_for_each(one)?;
            Ok(true)
        }
        Some(other) => one(other).map(|()| true),
        None => Err(bad(format!("{kind} must be either a string or an object"))),
    }
}

/// `listCommands`: the commands THIS server has, each with mongod's own row
/// for it. A command of this server's own that mongod lacks is listed with
/// what is true of it.
pub fn list_commands(_doc: &Document, _ctx: &mut CommandContext) -> HandlerResult {
    let mut commands = Document::new();
    let entry = |help: &str, flags: u8| {
        let mut row = doc! {
            "help": help,
            "requiresAuth": flags & REQUIRES_AUTH != 0,
            "secondaryOk": flags & SECONDARY_OK != 0,
            "adminOnly": flags & ADMIN_ONLY != 0,
        };
        if flags & mongod_commands::SECONDARY_OVERRIDE_OK != 0 {
            row.insert("secondaryOverrideOk", true);
        }
        let versions: Vec<Bson> = if flags & API_V1 != 0 {
            vec![Bson::String("1".into())]
        } else {
            Vec::new()
        };
        row.insert("apiVersions", versions);
        row.insert("deprecatedApiVersions", Vec::<Bson>::new());
        row
    };
    for (name, flags, help) in mongod_commands::COMMANDS {
        if crate::lookup(name).is_some() {
            commands.insert(*name, entry(help, *flags));
        }
    }
    for name in crate::OWN_COMMANDS {
        commands.insert(
            *name,
            entry("A SecantusDB administration command.", REQUIRES_AUTH),
        );
    }
    Ok(doc! { "commands": commands, "ok": 1.0 })
}

/// `logout`: the connection stops being the users it authenticated as on
/// this database. Always `ok: 1`, authenticated or not.
pub fn logout(_doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    crate::auth::forget_database(ctx);
    Ok(doc! { "ok": 1.0 })
}

/// The one-member set's configuration, in mongod's shape for a
/// configuration nobody has changed.
pub(crate) fn replset_config(
    set_name: &str,
    host_port: &str,
    replica_set_id: bson::oid::ObjectId,
) -> Document {
    doc! {
        "_id": set_name,
        "version": 1_i32,
        "term": 1_i32,
        "members": [{
            "_id": 0_i32,
            "host": host_port,
            "arbiterOnly": false,
            "buildIndexes": true,
            "hidden": false,
            "priority": 1.0,
            "tags": {},
            "secondaryDelaySecs": 0_i64,
            "votes": 1_i32,
        }],
        "protocolVersion": 1_i64,
        "writeConcernMajorityJournalDefault": true,
        "settings": {
            "chainingAllowed": true,
            "heartbeatIntervalMillis": 2000_i32,
            "heartbeatTimeoutSecs": 10_i32,
            "electionTimeoutMillis": 10000_i32,
            "catchUpTimeoutMillis": -1_i32,
            "catchUpTakeoverDelayMillis": 30000_i32,
            "getLastErrorModes": {},
            "getLastErrorDefaults": {"w": 1_i32, "wtimeout": 0_i32},
            "replicaSetId": replica_set_id,
        },
    }
}

/// The configuration stored in `local.system.replset` for `set_name`.
pub fn stored_replset_config(
    storage: &dyn crate::storage::Storage,
    set_name: &str,
) -> Option<Document> {
    let rows = storage
        .find(
            "local",
            "system.replset",
            &doc! {"_id": set_name},
            None,
            None,
        )
        .ok()?;
    let bytes = rows.first()?;
    secantus_core::bsondoc::from_bytes(bytes).ok()
}

/// The name of the set the store's one configuration in
/// `local.system.replset` names, when it holds exactly one: a store mongod
/// initiated under a set name of its own keeps it here, as the member mongod
/// would start it as.
pub fn stored_set_name(storage: &dyn crate::storage::Storage) -> Option<String> {
    let rows = storage
        .find("local", "system.replset", &doc! {}, None, None)
        .ok()?;
    let [only] = rows.as_slice() else {
        return None;
    };
    secantus_core::bsondoc::from_bytes(only)
        .ok()?
        .get_str("_id")
        .ok()
        .map(str::to_string)
}

/// The oplog's collection UUID. mongod mints one when the set is initiated
/// and keeps it; here it is derived from the stored `replicaSetId`, so it
/// too is the same after a restart.
pub(crate) fn oplog_uuid(storage: &dyn crate::storage::Storage) -> Vec<u8> {
    use sha2::Digest;
    let id = storage
        .find("local", "system.replset", &doc! {}, None, None)
        .ok()
        .and_then(|rows| rows.into_iter().next())
        .and_then(|bytes| secantus_core::bsondoc::from_bytes(&bytes).ok())
        .and_then(|d| {
            d.get_document("settings")
                .ok()
                .and_then(|s| s.get_object_id("replicaSetId").ok())
        })
        .unwrap_or_else(crate::handshake::hello_process_id);
    let mut bytes =
        sha2::Sha256::digest([b"local.oplog.rs".as_slice(), &id.bytes()].concat())[..16].to_vec();
    // A version-4 (random) UUID's version and variant bits.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes
}

/// Keep the set's configuration where mongod keeps it, the one document in
/// `local.system.replset`, so its `replicaSetId` is the same after a
/// restart. Called as the server binds: a store that has none gets one, and
/// one whose member is at another address (a server bound to port 0 moves
/// each run) has the address brought up to date, keeping its id.
///
/// Returns how many writes of the collection mongod 8.2.11's `top` counts
/// for this start (measured 2026-12-09, `writeLock` alone): two when the
/// set is initiated (the configuration, then the one its election wrote),
/// one at each later start, whose election writes it again (RM-1082).
pub fn record_replset_config(
    storage: &dyn crate::storage::Storage,
    set_name: &str,
    host: &str,
    port: u16,
) -> Result<u32, crate::storage::StorageError> {
    let host_port = format!("{host}:{port}");
    match stored_replset_config(storage, set_name) {
        Some(stored) => {
            // What `replSetReconfig` changed stays; only the member's address
            // follows the port this run bound.
            let mut config = stored.clone();
            if config.get_document("settings").is_err() || config.get_array("members").is_err() {
                let id = stored
                    .get_document("settings")
                    .ok()
                    .and_then(|s| s.get_object_id("replicaSetId").ok())
                    .unwrap_or_else(secantus_core::oid::new);
                config = replset_config(set_name, &host_port, id);
            }
            if let Ok(members) = config.get_array_mut("members") {
                if let Some(Bson::Document(m)) = members.first_mut() {
                    m.insert("host", host_port.clone());
                }
            }
            // The configuration carries the term the member's election
            // began, as mongod's does (RM-735).
            if config.contains_key("term") {
                config.insert("term", storage.current_term() as i32);
            }
            if stored != config {
                storage.update_matching(
                    "local",
                    "system.replset",
                    &doc! {"_id": set_name},
                    &config,
                    false,
                    false,
                )?;
            }
        }
        None => {
            let mut config = replset_config(set_name, &host_port, secantus_core::oid::new());
            config.insert("term", storage.current_term() as i32);
            let bytes = crate::bsondoc::to_vec(&config)
                .map_err(|e| crate::storage::StorageError::Internal(e.to_string()))?;
            storage.insert("local", "system.replset", vec![bytes], true)?;
            // mongod's `replSetInitiate` writes the configuration and then
            // takes a stable checkpoint, so the collection's catalog entry
            // (in `_mdb_catalog`, which is not logged) is durable before the
            // set serves. Without it, a store killed before its next
            // checkpoint had no `local.system.replset` for mongod 8.2.11,
            // which then started uninitiated, did not replay the oplog, and
            // dropped the tables of every collection made since as unknown
            // idents (measured, storage-model phase 7).
            storage.checkpoint_now()?;
            return Ok(2);
        }
    }
    Ok(1)
}

/// The size mongod gives the capped `local.startup_log` (10 MB).
const STARTUP_LOG_SIZE: i64 = 10 * 1024 * 1024;

/// Record this start in `local.startup_log`, as mongod's `logStartup` does
/// on every start (measured 8.2.1, 2026-11-08): the capped collection is
/// created at 10 MB when the store has none, and one document is added with
/// `_id` `<hostname>-<milliseconds>`, `hostname`, `startTime` (to the
/// second), `startTimeLocal` (`ctime` to the millisecond, without the year),
/// `cmdLine` (what `getCmdLineOpts` reports as `parsed`), `pid` and
/// `buildinfo` (`buildInfo` without its `ok`).
pub fn record_startup(
    storage: &dyn crate::storage::Storage,
    require_auth: bool,
) -> Result<(), crate::storage::StorageError> {
    let internal = |e: String| crate::storage::StorageError::Internal(e);
    if !storage.collection_exists("local", "startup_log")? {
        storage.create_collection_with_options(
            "local",
            "startup_log",
            &doc! {"capped": true, "size": STARTUP_LOG_SIZE},
        )?;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| internal(e.to_string()))?;
    let millis = i64::try_from(now.as_millis()).map_err(|e| internal(e.to_string()))?;
    let hostname = crate::dbhash::host_name();
    let id = format!("{hostname}-{millis}");
    let record = doc! {
        "_id": &id,
        "hostname": hostname,
        "startTime": bson::DateTime::from_millis(millis - millis.rem_euclid(1000)),
        "startTimeLocal": ctime_millis(millis),
        "cmdLine": crate::diagnostics::parsed_options(require_auth),
        "pid": i64::from(std::process::id()),
        "buildinfo": crate::handshake::build_info_document(),
    };
    let bytes = crate::bsondoc::to_vec(&record).map_err(|e| internal(e.to_string()))?;
    let (_, errors) = storage.insert("local", "startup_log", vec![bytes], true)?;
    match errors.first() {
        Some(e) => Err(internal(format!(
            "recording the start in local.startup_log: {e}"
        ))),
        None => storage.note_startup(&id),
    }
}

/// mongod's `dateToCtimeString`: the first 19 characters of `ctime` in local
/// time (`Sun Nov  8 07:01:19`) and the milliseconds, the year left out.
fn ctime_millis(millis: i64) -> String {
    #[cfg(unix)]
    {
        let ms = millis.rem_euclid(1000);
        let t: libc::time_t = millis.div_euclid(1000) as libc::time_t;
        let mut buf = [0 as libc::c_char; 64];
        // SAFETY: `ctime_r` writes at most 26 bytes into a 64-byte buffer.
        let out = unsafe { libc::ctime_r(&t, buf.as_mut_ptr()) };
        if !out.is_null() {
            // SAFETY: on success `buf` holds a NUL-terminated string.
            let text = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
            if let Some(head) = text.get(..19) {
                return format!("{head}.{ms:03}");
            }
        }
    }
    ctime_utc(millis)
}

/// `ctime_millis` in UTC, where there is no `ctime_r` (days to a civil date
/// by Howard Hinnant's `civil_from_days`).
fn ctime_utc(millis: i64) -> String {
    let secs = millis.div_euclid(1000);
    let ms = millis.rem_euclid(1000);
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (days, tod) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    format!(
        "{} {} {day:>2} {:02}:{:02}:{:02}.{ms:03}",
        DAYS[days.rem_euclid(7) as usize],
        MONTHS[(month - 1) as usize],
        tod / 3600,
        tod % 3600 / 60,
        tod % 60,
    )
}

/// `replSetGetConfig`: the one-member set `hello` describes, in the shape
/// of a configuration nobody has changed. A server run without a set name
/// answers as a standalone does.
pub fn repl_set_get_config(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let commitment = match doc.get("commitmentStatus") {
        None => None,
        Some(v) => Some(crate::util::truthy_number_or_bool(v).ok_or_else(|| {
            CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "Expected boolean or number type for field \"commitmentStatus\", found {}",
                    bson_type_name(v)
                ),
            )
        })?),
    };
    let (Some(set_name), Some((host, port))) =
        (ctx.replica_set_name.as_ref(), ctx.server_address.as_ref())
    else {
        return Err(CommandError::new(
            76,
            "NoReplicationEnabled",
            "not running with --replSet",
        ));
    };
    let host_port = format!("{host}:{port}");
    let stored = ctx
        .storage
        .as_ref()
        .and_then(|s| stored_replset_config(s.as_ref(), set_name));
    let config = match stored {
        Some(config) => config,
        // No store to keep it in (a test context): the process's own id
        // stands for the stored one.
        None => replset_config(set_name, &host_port, crate::handshake::hello_process_id()),
    };
    let mut reply = doc! {"config": config};
    if commitment == Some(true) {
        reply.insert("commitmentStatus", true);
    }
    reply.insert("ok", 1.0);
    Ok(reply)
}

/// `shardingState`: this is not a shard.
pub fn sharding_state(_doc: &Document, _ctx: &mut CommandContext) -> HandlerResult {
    Ok(doc! { "enabled": false, "ok": 1.0 })
}

/// `fsyncUnlock`: release one `fsync: {lock: true}`; the writes resume with
/// the last. With none held, mongod's refusal.
pub fn fsync_unlock(_doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    match ctx.locks.as_ref().and_then(|l| l.fsync_unlock()) {
        Some(count) => Ok(doc! {
            "info": "fsyncUnlock completed",
            "lockCount": count as i32,
            "ok": 1.0,
        }),
        None => Err(CommandError::new(
            20,
            "IllegalOperation",
            "fsyncUnlock called when not locked",
        )),
    }
}

/// `connectionStatus`: who this connection has authenticated as, every role
/// its users hold or inherit, by database and then name, and, only when
/// asked for, what those roles allow, one entry for each resource. `--auth`
/// makes no difference to any of it, and a client that has not logged in may
/// ask. mongod 8.2.11 lists the privileges in a hash order that changes from
/// run to run; here they are in the order the roles give them. `uuid` names
/// the connection for as long as it lasts.
pub fn connection_status(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let privileges = flag(doc, "connectionStatus", "showPrivileges")?;
    let authz = crate::rbac::effective(ctx)?;
    let mut users = Vec::new();
    let mut uuid = [0_u8; 16];
    if let Some(auth) = ctx.conn_auth.as_ref().and_then(|a| a.lock().ok()) {
        for (db, user) in &auth.authenticated {
            users.push(Bson::Document(
                doc! {"user": user.clone(), "db": db.clone()},
            ));
        }
        uuid = auth.client_uuid;
    }
    let roles: Vec<Bson> = authz
        .all_roles
        .iter()
        .map(|(db, role)| Bson::Document(doc! {"role": role.as_str(), "db": db.as_str()}))
        .collect();
    let mut info = doc! {
        "authenticatedUsers": users,
        "authenticatedUserRoles": roles,
    };
    if privileges {
        info.insert("authenticatedUserPrivileges", authz.privileges.to_bson());
    }
    Ok(doc! {
        "authInfo": info,
        "uuid": Bson::Binary(Binary { subtype: BinarySubtype::Uuid, bytes: uuid.to_vec() }),
        "ok": 1.0,
    })
}

/// `whatsmyuri`: the address the client connected from.
pub fn whatsmyuri(_doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let peer = ctx
        .conn_auth
        .as_ref()
        .and_then(|a| a.lock().ok())
        .and_then(|a| a.peer_address.clone())
        .unwrap_or_else(|| "127.0.0.1:0".to_string());
    Ok(doc! { "you": peer, "ok": 1.0 })
}

/// `killOp` — close a client connection by its `op` (our per-connection
/// `conn_id`; we model one in-flight op per connection, so the opid a caller
/// reads off `hello`'s `connectionId` / `currentOp` is directly killable). Real
/// mongod signals a per-op interrupt flag long-running paths poll; SecantusDB's
/// faithful analogue is "close the socket" — the connection thread's next read
/// returns 0, the loop exits, and the connection unregisters.
///
/// `op` is any number that is a whole 32-bit value, and the answer does not
/// say whether an operation had that id: mongod says "attempting to kill op"
/// to an id nobody holds.
pub fn kill_op(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let op_id = match doc.get("op") {
        None => {
            return Err(CommandError::new(
                4,
                "NoSuchKey",
                "Missing expected field \"op\"",
            ));
        }
        Some(Bson::Int32(n)) => i64::from(*n),
        Some(Bson::Int64(n)) => *n,
        Some(v @ (Bson::Double(_) | Bson::Decimal128(_))) => {
            let number = match v {
                Bson::Double(d) => *d,
                other => other.to_string().parse::<f64>().unwrap_or(f64::NAN),
            };
            if number.fract() != 0.0 || !number.is_finite() {
                return Err(CommandError::new(
                    2,
                    "BadValue",
                    format!(
                        "Expected field \"op\" to have a value exactly representable as a \
                         64-bit integer, but found op: {v}"
                    ),
                ));
            }
            number as i64
        }
        Some(v) => {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "Expected field \"op\" to have numeric type, but found {}",
                    bson_type_name(v)
                ),
            ));
        }
    };
    if i32::try_from(op_id).is_err() {
        return Err(CommandError::new(
            26823,
            "Location26823",
            format!("invalid op : {op_id}. Op ID cannot be represented with 32 bits"),
        ));
    }
    // The operation `op_id` names, in the registry of running operations,
    // is marked killed; its next interrupt check ends it with 11601. An
    // opid that names nothing running gets the same answer from mongod.
    // (This used to close the CONNECTION whose id matched, so the opid of
    // the caller's own `currentOp` row closed the caller's connection.)
    if let Some(ops) = &ctx.ops {
        ops.kill(op_id);
    }
    Ok(doc! { "info": "attempting to kill op", "ok": 1.0 })
}

/// `getLog` — the server's in-memory log ring buffer. mongod returns the log as
/// a list of pre-formatted strings (`"<ts> <level> <component> <msg>"`); we
/// mirror that format so tooling that grep-parses the response keeps working.
/// Without a buffer wired in (unit tests), reports an empty log.
///
/// `"*"` lists the logs there are; `startupWarnings` is the startup
/// warnings, kept apart from the global log; any other name is refused.
pub fn get_log(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let which = match doc.get("getLog") {
        Some(Bson::String(name)) => name.as_str(),
        None | Some(Bson::Null) => {
            return Err(CommandError::new(
                40414,
                "IDLFailedToParse",
                "BSON field 'getLog.getLog' is missing but a required field",
            ));
        }
        Some(v) => return Err(wrong_type("getLog.getLog", v, "type 'string'")),
    };
    let warnings_only = match which {
        "*" => {
            return Ok(doc! { "names": ["global", "startupWarnings"], "ok": 1.0 });
        }
        "global" => false,
        "startupWarnings" => true,
        other => {
            return Err(CommandError::new(
                96,
                "OperationFailed",
                format!("No log named '{other}'"),
            ));
        }
    };
    // mongod's structured log, its latest lines: `startupWarnings` is the
    // lines tagged for it (measured 8.2.11, 2026-10-24), which it keeps in a
    // log of their own (2026-11-30).
    let selected: Vec<crate::logbuf::LogEntry> = match &ctx.logs {
        Some(logs) if warnings_only => logs.startup_warnings(),
        Some(logs) => logs.tail(None),
        None => Vec::new(),
    };
    let total = if warnings_only {
        selected.len() as u64
    } else {
        ctx.logs.as_ref().map_or(0, |l| l.total_written())
    };
    let from = selected.len().saturating_sub(crate::logbuf::GET_LOG_LINES);
    // Each line keeps the newline that ends it (8.2.11, 2026-11-30).
    let formatted: Vec<Bson> = selected[from..]
        .iter()
        .map(|e| Bson::String(e.render() + "\n"))
        .collect();
    Ok(doc! {
        "totalLinesWritten": i32::try_from(total).unwrap_or(i32::MAX),
        "log": formatted,
        "ok": 1.0,
    })
}

/// A server parameter this server reports: its name, whether mongod lets it
/// be given at startup, and its value when nobody has changed it.
///
/// Only what is TRUE of this server is listed. Each value here is a limit or
/// a setting the server really has (the cursor and transaction lifetimes,
/// the SCRAM iteration counts it stores, the session timeout `hello` gives);
/// a mongod parameter with nothing behind it is not reported, so a client
/// cannot read a setting that changes nothing.
fn parameters(test_commands: bool) -> Vec<(&'static str, bool, Bson)> {
    let mut all = listed(test_commands);
    // mongod's execution admission control (`admission::execution`,
    // RM-355), each settable at startup, with mongod 8.2.11's defaults.
    all.extend(
        crate::admission::execution::defaults()
            .into_iter()
            .map(|(name, value)| (name, true, value)),
    );
    all.sort_by(|a, b| a.0.cmp(b.0));
    all
}

fn listed(test_commands: bool) -> Vec<(&'static str, bool, Bson)> {
    let version = crate::SERVER_VERSION_ARRAY;
    vec![
        // How old a `config.transactions` row must be before the transaction
        // reaper looks at it (`crate::logical_sessions::reap`); startup only.
        (
            "TransactionRecordMinimumLifetimeMinutes",
            true,
            Bson::Int32(30),
        ),
        (
            "authenticationMechanisms",
            true,
            Bson::Array(vec![
                Bson::String("MONGODB-X509".into()),
                Bson::String("SCRAM-SHA-1".into()),
                Bson::String("SCRAM-SHA-256".into()),
            ]),
        ),
        (
            "cursorTimeoutMillis",
            true,
            Bson::Int64((crate::cursors::DEFAULT_IDLE_TTL_SECONDS * 1000.0) as i64),
        ),
        // `dbCheck`'s (RM-688), with mongod 8.2.11's defaults.
        ("dbCheckHealthLogEveryNBatches", true, Bson::Int32(25)),
        (
            "dbCheckMaxConsecutiveIdenticalIndexKeysPerSnapshot",
            true,
            Bson::Int32(1000),
        ),
        ("dbCheckMaxRunsOnQueue", true, Bson::Int32(5)),
        (
            "dbCheckMaxTotalIndexKeysPerSnapshot",
            true,
            Bson::Int32(1000),
        ),
        ("maxDbCheckMBperSec", true, Bson::Int32(1)),
        // mongod's FTDC sampling, honoured by the collector (`crate::ftdc`).
        ("diagnosticDataCollectionEnabled", true, Bson::Boolean(true)),
        (
            "diagnosticDataCollectionPeriodMillis",
            true,
            Bson::Int32(1000),
        ),
        // The FTDC switches that add to the sample (RM-690), off as on
        // mongod 8.2.11.
        (
            "diagnosticDataCollectionEnableLatencyHistograms",
            true,
            Bson::Boolean(false),
        ),
        (
            "diagnosticDataCollectionVerboseTCMalloc",
            true,
            Bson::Boolean(false),
        ),
        // The check of accepted connections (RM-690), off as on mongod
        // 8.2.11.
        (crate::accepted::PARAMETER, true, Bson::Boolean(false)),
        // How many FTDC samples apart the periodic metadata is captured.
        (
            "diagnosticDataCollectionMetadataCaptureFrequency",
            true,
            Bson::Int32(300),
        ),
        // The FTDC archive (`crate::ftdc_file`, RM-417); the directory is
        // the dbpath's, answered by `ftdc_directory`.
        (
            "diagnosticDataCollectionDirectoryPath",
            true,
            Bson::String(String::new()),
        ),
        (
            "diagnosticDataCollectionDirectorySizeMB",
            true,
            Bson::Int32(250),
        ),
        ("diagnosticDataCollectionFileSizeMB", true, Bson::Int32(10)),
        (
            "diagnosticDataCollectionSamplesPerChunk",
            true,
            Bson::Int32(300),
        ),
        (
            "diagnosticDataCollectionSamplesPerInterimUpdate",
            true,
            Bson::Int32(10),
        ),
        // Whether the logical session cache refreshes and reaps at all.
        (
            "disableLogicalSessionCacheRefresh",
            true,
            Bson::Boolean(false),
        ),
        ("enableLocalhostAuthBypass", true, Bson::Boolean(true)),
        // The REAL value, not a constant. Drivers gate on this: while it said
        // false, pymongo's harness skipped ~1,080 unified-spec failpoint tests
        // (measured 2026-09-25). But hardcoding `true` would have made a server
        // that refuses `configureFailPoint` claim to accept it, so the two now
        // come from the same fact -- whether a FailPointRegistry was wired.
        ("enableTestCommands", true, Bson::Boolean(test_commands)),
        // `<major>.<minor>` of the version this server says it is; a literal
        // here once read "7.0" beside a `buildInfo` of 8.2.11.
        (
            "featureCompatibilityVersion",
            false,
            Bson::Document(doc! {"version": format!("{}.{}", version[0], version[1])}),
        ),
        // Ingress admission control (`admission::ingress`, RM-355), with
        // mongod 8.2.11's defaults: on, and a pool and queue of
        // `DEFAULT_MAX_CONN` that limit nothing until lowered.
        ("ingressAdmissionControlEnabled", true, Bson::Boolean(true)),
        (
            "ingressAdmissionControllerMaxQueueDepth",
            true,
            Bson::Int32(crate::admission::ingress::DEFAULT_TICKETS),
        ),
        (
            "ingressAdmissionControllerTicketPoolSize",
            true,
            Bson::Int32(crate::admission::ingress::DEFAULT_TICKETS),
        ),
        // The connection-establishment rate limiter (`params::IngressBucket`),
        // with mongod 8.2.11's defaults: off, and no limit when on.
        (
            "ingressConnectionEstablishmentBurstCapacitySecs",
            true,
            Bson::Double(f64::MAX),
        ),
        (
            "ingressConnectionEstablishmentMaxQueueDepth",
            true,
            Bson::Int32(0),
        ),
        (
            "ingressConnectionEstablishmentRateLimiterBypass",
            true,
            Bson::Document(bson::doc! {"ranges": []}),
        ),
        (
            "ingressConnectionEstablishmentRateLimiterEnabled",
            true,
            Bson::Boolean(false),
        ),
        (
            "ingressConnectionEstablishmentRatePerSec",
            true,
            Bson::Int32(i32::MAX),
        ),
        // The aggregation memory budgets (RM-211), mongod 8.2.11's
        // defaults and types.
        (
            "internalDocumentSourceBucketAutoMaxMemoryBytes",
            true,
            Bson::Int64(104_857_600),
        ),
        (
            "internalDocumentSourceGroupMaxMemoryBytes",
            true,
            Bson::Int64(104_857_600),
        ),
        (
            "internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill",
            true,
            Bson::Int64(104_857_600),
        ),
        (
            "internalDocumentSourceSetWindowFieldsMaxMemoryBytes",
            true,
            Bson::Int64(104_857_600),
        ),
        (
            "internalLookupStageIntermediateDocumentMaxSizeBytes",
            true,
            Bson::Int64(104_857_600),
        ),
        (
            "internalQueryFacetMaxOutputDocSizeBytes",
            true,
            Bson::Int64(104_857_600),
        ),
        (
            "internalQueryCacheMaxEntriesPerCollection",
            true,
            Bson::Int32(5000),
        ),
        (
            "internalQueryCacheMaxSizeBytesBeforeStripDebugInfo",
            true,
            Bson::Int64(512 << 20),
        ),
        (
            "internalQueryMaxAddToSetBytes",
            true,
            Bson::Int64(104_857_600),
        ),
        (
            "internalQueryMaxConcatArraysBytes",
            true,
            Bson::Int64(104_857_600),
        ),
        (
            "internalQueryMaxBlockingSortMemoryUsageBytes",
            true,
            Bson::Int32(104_857_600),
        ),
        // What ends a batch of a batched delete (RM-896).
        ("batchUserMultiDeletes", true, Bson::Boolean(true)),
        ("batchedDeletesTargetBatchDocs", true, Bson::Int64(10)),
        ("batchedDeletesTargetBatchTimeMS", true, Bson::Int64(5)),
        (
            "batchedDeletesTargetStagedDocBytes",
            true,
            Bson::Int64(2 * 1024 * 1024),
        ),
        // mongod's yield period, which this server's plan executors keep
        // (RM-360).
        ("internalQueryExecYieldPeriodMS", true, Bson::Int32(10)),
        ("internalQueryExecYieldIterations", true, Bson::Int32(-1)),
        // Who may read the files the server creates, set only at startup.
        (
            crate::params::HONOR_SYSTEM_UMASK,
            false,
            Bson::Boolean(false),
        ),
        (
            crate::params::PROCESS_UMASK,
            false,
            Bson::Int32(crate::params::DEFAULT_UMASK),
        ),
        // The bounds on a request's nesting and on a pipeline's length,
        // both set only at startup.
        (
            "maxBSONDepth",
            false,
            Bson::Int32(secantus_wire::depth::MAX_BSON_DEPTH as i32),
        ),
        (
            "internalPipelineLengthLimit",
            false,
            Bson::Int32(crate::pipeline_limits::MAX_STAGES as i32),
        ),
        ("internalQueryMaxPushBytes", true, Bson::Int32(104_857_600)),
        (
            "internalQueryMaxSetUnionBytes",
            true,
            Bson::Int64(104_857_600),
        ),
        (
            "internalDocumentSourceGraphLookupMaxMemoryBytes",
            true,
            Bson::Int64(104_857_600),
        ),
        (
            "internalGraphLookupStageIntermediateDocumentMaxSizeBytes",
            true,
            Bson::Int64(104_857_600),
        ),
        (
            "internalQuerySpillingMinAvailableDiskSpaceBytes",
            true,
            Bson::Int64(524_288_000),
        ),
        (
            "internalQueryTopNAccumulatorBytes",
            true,
            Bson::Int32(104_857_600),
        ),
        // How many queries a second the query stats store records for
        // `$queryStats` (RM-215): its default, 0, records none.
        ("internalQueryStatsRateLimit", true, Bson::Int32(0)),
        // The store's budget and its sampling (RM-532): 1% of memory, and
        // no sampling, which leaves the rate limit to decide.
        (
            "internalQueryStatsCacheSize",
            true,
            Bson::String(crate::query_stats::DEFAULT_CACHE_SIZE.into()),
        ),
        ("internalQueryStatsSampleRate", true, Bson::Double(0.0)),
        // The TransactionTooLargeForCache threshold (`crate::params`).
        (
            crate::params::TXN_TOO_LARGE_THRESHOLD,
            true,
            Bson::Double(0.75),
        ),
        // The logical session cache (`crate::logical_sessions`): how long a
        // session record lives, and how often the cache refreshes and reaps.
        // Startup only, as on mongod 8.2.11.
        ("localLogicalSessionTimeoutMinutes", true, Bson::Int32(30)),
        ("logLevel", true, Bson::Int32(0)),
        // Whether `buildInfo` answers before a login (`--auth`).
        (
            crate::params::BUILD_INFO_AUTH_MODE,
            true,
            Bson::String("requiresAuth".into()),
        ),
        ("logicalSessionRefreshMillis", true, Bson::Int32(300_000)),
        // An index build's sorters' memory, in megabytes (RM-187): mongod
        // 8.2.11's default, a double.
        (
            "maxIndexBuildMemoryUsageMegabytes",
            true,
            Bson::Double(200.0),
        ),
        (
            crate::params::MAX_LOG_SIZE_KB,
            true,
            Bson::Int32(crate::logbuf::DEFAULT_MAX_ATTR_KB),
        ),
        (
            "maxTransactionLockRequestTimeoutMillis",
            true,
            Bson::Int32(5),
        ),
        // Honoured: a query the planner would answer with a collection scan
        // is refused (`crate::notablescan`).
        ("notablescan", true, Bson::Boolean(false)),
        ("quiet", true, Bson::Boolean(false)),
        ("scramIterationCount", true, Bson::Int32(10_000)),
        (
            "scramSHA256IterationCount",
            true,
            Bson::Int32(secantus_auth::DEFAULT_ITERATIONS as i32),
        ),
        // The idle bucket expiry of the time-series bucket catalog
        // (`bucket_catalog::expire_idle`): the threshold takes a percentage
        // of the machine's memory up to 100 and bytes above, and is a
        // long; the count per attempt is startup only (mongod 8.2.11).
        (
            "timeseriesIdleBucketExpiryMaxCountPerAttempt",
            true,
            Bson::Int32(3),
        ),
        // The primary's noop writer (RM-700): how often it looks at the
        // oplog, startup only and 1 to 10, and whether it writes a
        // `periodic noop` when nothing else has (mongod 8.2.11).
        ("periodicNoopIntervalSecs", true, Bson::Int32(10)),
        (
            "timeseriesIdleBucketExpiryMemoryUsageThreshold",
            true,
            Bson::Int64(5),
        ),
        // Since mongod 8.2.12.
        (crate::ts_buckets::LAX_VALIDATOR, true, Bson::Boolean(false)),
        ("transactionLifetimeLimitSeconds", true, Bson::Int32(60)),
        ("ttlMonitorEnabled", true, Bson::Boolean(true)),
        ("ttlMonitorSleepSecs", true, Bson::Int32(60)),
        ("writePeriodicNoops", true, Bson::Boolean(true)),
    ]
}

/// A TTL monitor setting, read from the monitor itself: the cadence and the
/// switch the server was started with until a client sets them, as mongod
/// reports a `--setParameter` startup value. `None` for any other parameter,
/// or a backend with no monitor.
/// The FTDC archive's directory, `<dbpath>/diagnostic.data` as the dbpath
/// was given; empty for a server with no dbpath.
pub(crate) fn ftdc_directory(ctx: &CommandContext) -> String {
    ctx.storage()
        .ok()
        .and_then(|s| s.data_path())
        .map(|d| crate::ftdc_file::directory_of(&d))
        .unwrap_or_default()
}

pub(crate) fn ttl_monitor_param(ctx: &CommandContext, name: &str) -> Option<Bson> {
    let (secs, enabled, _, _) = ctx.storage().ok()?.ttl_monitor()?;
    match name {
        "ttlMonitorSleepSecs" if secs > 0 => {
            Some(Bson::Int32(i32::try_from(secs).unwrap_or(i32::MAX)))
        }
        "ttlMonitorEnabled" => Some(Bson::Boolean(enabled)),
        _ => None,
    }
}

/// The parameters and their defaults, as one document (`setParameter` reads
/// the previous value from it).
pub(crate) fn known_params(test_commands: bool) -> Document {
    parameters(test_commands)
        .into_iter()
        .map(|(name, _, value)| (name.to_string(), value))
        .collect()
}

/// `getParameter`, as mongod answers it (8.2.11):
///
/// - the parameters asked for come back in NAME order, whatever order they
///   were asked in and whatever value was put beside each name;
/// - a name the server does not have is left out, and a request that names
///   nothing the server has is `72 no option found to get`;
/// - `"*"` or `{allParameters: true}` is every parameter;
/// - `{showDetails: true}` wraps each value with whether it can be set at
///   runtime and at startup, and `{setAt: ...}` keeps only those that can.
pub fn get_parameter(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let mut details = false;
    let mut everything = false;
    let mut set_at: Option<&str> = None;
    match doc.get("getParameter") {
        Some(Bson::String(s)) if s == "*" => everything = true,
        Some(Bson::Document(options)) => {
            for (key, value) in options {
                match (key.as_str(), value) {
                    ("showDetails", _) => details = flag(options, "getParameter", key)?,
                    ("allParameters", _) => everything = flag(options, "getParameter", key)?,
                    ("setAt", Bson::String(when)) if when == "startup" || when == "runtime" => {
                        set_at = Some(when);
                    }
                    ("setAt", Bson::String(when)) => {
                        return Err(CommandError::new(
                            2,
                            "BadValue",
                            format!(
                                "Enumeration value '{when}' for field 'getParameter.setAt' is \
                                 not a valid value."
                            ),
                        ));
                    }
                    ("setAt", v) => {
                        return Err(wrong_type("getParameter.setAt", v, "type 'string'"))
                    }
                    _ => {
                        return Err(CommandError::new(
                            40415,
                            "IDLUnknownField",
                            format!("BSON field 'getParameter.{key}' is an unknown field."),
                        ));
                    }
                }
            }
        }
        _ => {}
    }
    let current = ctx.server_params.clone();
    let mut out = Document::new();
    for (name, at_startup, default) in parameters(ctx.failpoints.is_some()) {
        if !everything && !doc.contains_key(name) {
            continue;
        }
        let at_runtime = crate::params::settable(name);
        match set_at {
            Some("startup") if !at_startup => continue,
            Some("runtime") if !at_runtime => continue,
            _ => {}
        }
        // A value `setParameter` changed wins over the default, so the two
        // commands cannot disagree about what the server holds.
        let value = current
            .as_ref()
            .and_then(|s| s.get(name))
            .unwrap_or(default);
        let value = ttl_monitor_param(ctx, name).unwrap_or_else(|| value.clone());
        // The FCV is what `setFeatureCompatibilityVersion` recorded, when
        // it recorded one.
        let value = if name == "featureCompatibilityVersion" {
            Bson::Document(doc! {"version": crate::cluster_admin::current_fcv(ctx)})
        } else if name == crate::ftdc_file::DIRECTORY_PATH {
            Bson::String(ftdc_directory(ctx))
        } else {
            value
        };
        if details {
            out.insert(
                name,
                doc! {
                    "value": value,
                    "settableAtRuntime": at_runtime,
                    "settableAtStartup": at_startup,
                },
            );
        } else {
            out.insert(name, value);
        }
    }
    if out.is_empty() {
        return Err(CommandError::new(
            72,
            "InvalidOptions",
            "no option found to get",
        ));
    }
    out.insert("ok", 1.0);
    Ok(out)
}

/// `shutdown`: mongod 8.2.11 answers nothing -- it closes the connection
/// (the driver sees a network error) and the process stops cleanly (RM-724).
/// The server's hook runs the same stop a SIGTERM does. Without one (an
/// embedded server, whose embedder owns its lifetime) the command stays
/// unregistered, as before.
pub fn shutdown(_doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let Some(hook) = ctx.shutdown_hook.clone() else {
        return Err(CommandError::command_not_found("shutdown"));
    };
    ctx.close_connection = true;
    hook();
    Ok(doc! { "ok": 1.0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_calls_the_hook_and_closes_the_connection() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let called = Arc::new(AtomicBool::new(false));
        let seen = called.clone();
        let mut ctx = CommandContext::new(1)
            .with_shutdown_hook(Some(Arc::new(move || seen.store(true, Ordering::SeqCst))));
        shutdown(&doc! {"shutdown": 1}, &mut ctx).unwrap();
        assert!(called.load(Ordering::SeqCst) && ctx.close_connection);
        let mut bare = CommandContext::new(1);
        assert_eq!(
            shutdown(&doc! {"shutdown": 1}, &mut bare).unwrap_err().code,
            59
        );
    }

    #[test]
    fn startup_log_time_is_ctime_to_the_millisecond_without_the_year() {
        // mongod 8.2.1 wrote `Sun Nov  8 07:01:19.040` for 1794121279040.
        assert_eq!(
            super::ctime_utc(1_794_121_279_040),
            "Sun Nov  8 07:01:19.040"
        );
        assert_eq!(super::ctime_utc(0), "Thu Jan  1 00:00:00.000");
        assert_eq!(super::ctime_utc(951_782_400_007), "Tue Feb 29 00:00:00.007");
        let local = super::ctime_millis(1_794_121_279_040);
        assert_eq!(local.len(), 23, "{local}");
        assert!(local.ends_with(":19.040"), "{local}");
    }

    fn ctx() -> CommandContext {
        let mut ctx = CommandContext::new(1);
        ctx.db_name = "admin".to_string();
        ctx
    }

    #[test]
    fn get_parameter_answers_in_name_order_and_refuses_when_it_has_none() {
        let reply = get_parameter(
            &doc! {"getParameter": 1, "quiet": 1, "logLevel": 0},
            &mut ctx(),
        )
        .unwrap();
        assert_eq!(
            reply.keys().map(String::as_str).collect::<Vec<_>>(),
            ["logLevel", "quiet", "ok"]
        );
        for request in [
            doc! {"getParameter": 1},
            doc! {"getParameter": 1, "bogus": 1},
        ] {
            let e = get_parameter(&request, &mut ctx()).unwrap_err();
            assert_eq!((e.code, e.errmsg.as_str()), (72, "no option found to get"));
        }
        let all = get_parameter(&doc! {"getParameter": "*"}, &mut ctx()).unwrap();
        assert!(all.contains_key("featureCompatibilityVersion"));
    }

    #[test]
    fn show_details_says_when_a_parameter_can_be_set() {
        let request = doc! {
            "getParameter": {"showDetails": true},
            "quiet": 1,
            "featureCompatibilityVersion": 1,
        };
        let reply = get_parameter(&request, &mut ctx()).unwrap();
        let quiet = reply.get_document("quiet").unwrap();
        assert_eq!(
            quiet,
            &doc! {"value": false, "settableAtRuntime": true, "settableAtStartup": true}
        );
        let fcv = reply.get_document("featureCompatibilityVersion").unwrap();
        assert_eq!(fcv.get_bool("settableAtStartup"), Ok(false));
        let runtime = doc! {"getParameter": {"setAt": "runtime"}, "enableTestCommands": 1};
        assert_eq!(get_parameter(&runtime, &mut ctx()).unwrap_err().code, 72);
    }

    #[test]
    fn kill_op_reads_any_whole_number_and_never_says_what_it_found() {
        for op in [Bson::Int32(7), Bson::Double(7.0), Bson::Int64(-1)] {
            let reply = kill_op(&doc! {"killOp": 1, "op": op}, &mut ctx()).unwrap();
            assert_eq!(reply.get_str("info"), Ok("attempting to kill op"));
        }
        let code = |op: Bson| {
            kill_op(&doc! {"killOp": 1, "op": op}, &mut ctx())
                .unwrap_err()
                .code
        };
        assert_eq!(code(Bson::String("x".into())), 14);
        assert_eq!(code(Bson::Double(2.5)), 2);
        assert_eq!(code(Bson::Int64(1 << 40)), 26823);
        assert_eq!(
            kill_op(&doc! {"killOp": 1}, &mut ctx()).unwrap_err().code,
            4
        );
    }

    #[test]
    fn get_log_names_its_logs_and_refuses_another() {
        let names = get_log(&doc! {"getLog": "*"}, &mut ctx()).unwrap();
        assert_eq!(names.get_array("names").unwrap().len(), 2);
        assert_eq!(
            get_log(&doc! {"getLog": "bogus"}, &mut ctx())
                .unwrap_err()
                .code,
            96
        );
        assert_eq!(
            get_log(&doc! {"getLog": 1}, &mut ctx()).unwrap_err().code,
            14
        );
    }
}
