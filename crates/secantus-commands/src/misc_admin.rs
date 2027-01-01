//! Administrative commands with a short answer on a single node (RM-219).
//! Each reply was measured against mongod 8.2.11 on a one-member replica set
//! (2026-10-20), and each is true of this server, not a stand-in: it keeps
//! no egress connection pool, no storage resources on an idle cursor, and
//! has never rolled back.

use bson::{doc, Bson, Document};

use crate::tomcrypt_md5::Md5State;
use crate::{CommandContext, CommandError, HandlerResult};

fn wrong_type(path: &str, value: &Bson, expected: &str) -> CommandError {
    CommandError::new(
        14,
        "TypeMismatch",
        format!(
            "BSON field '{path}' is the wrong type '{}', expected type '{expected}'",
            secantus_core::query::bson_type_name(value)
        ),
    )
}

/// `invalidateUserCache`: every connection's privileges are read again on
/// its next command.
pub fn invalidate_user_cache(_doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    if let Some(p) = &ctx.server_params {
        p.invalidate_user_cache();
    }
    Ok(doc! {"ok": 1.0})
}

/// `replSetGetRBID`: the rollback id, 1 on a node that has never rolled
/// back -- which a single node never does.
pub fn repl_set_get_rbid(_doc: &Document, _ctx: &mut CommandContext) -> HandlerResult {
    Ok(doc! {"rbid": 1_i32, "ok": 1.0})
}

/// `replSetMaintenance`: a primary cannot enter maintenance mode.
pub fn repl_set_maintenance(_doc: &Document, _ctx: &mut CommandContext) -> HandlerResult {
    Err(CommandError::new(
        95,
        "NotSecondary",
        "primaries can't modify maintenance mode",
    ))
}

/// `dropConnections`: drop the egress connections to the hosts named. This
/// server opens none, so there is nothing to drop once the list is read.
pub fn drop_connections(doc: &Document, _ctx: &mut CommandContext) -> HandlerResult {
    parse_drop_connections(doc)?;
    Ok(doc! {"ok": 1.0})
}

pub(crate) fn parse_drop_connections(doc: &Document) -> Result<(), CommandError> {
    const PATH: &str = "dropConnections.hostAndPort";
    match doc.get("hostAndPort") {
        Some(Bson::Array(hosts)) => match hosts
            .iter()
            .enumerate()
            .find(|(_, host)| !matches!(host, Bson::String(_)))
        {
            Some((i, other)) => Err(wrong_type(&format!("{PATH}.{i}"), other, "string")),
            None => hosts
                .iter()
                .filter_map(Bson::as_str)
                .try_for_each(host_and_port),
        },
        None | Some(Bson::Null) => Err(CommandError::new(
            40414,
            "IDLFailedToParse",
            format!("BSON field '{PATH}' is missing but a required field"),
        )),
        Some(other) => Err(wrong_type(PATH, other, "array")),
    }
}

/// Whether `text` names a host, as mongod's `HostAndPort` reads one
/// (measured 8.2.12).
fn host_and_port(text: &str) -> Result<(), CommandError> {
    let refused = |message: String| Err(CommandError::new(9, "FailedToParse", message));
    let (host, port) = if text.starts_with('[') {
        let Some(end) = text.find(']') else {
            return refused(format!(
                "ipv6 address is missing closing ']' in hostname in {text}"
            ));
        };
        (&text[1..end], text[end + 1..].strip_prefix(':'))
    } else {
        match text.split_once(':') {
            Some((_, rest)) if rest.contains(':') => {
                return refused(format!(
                    "More than one ':' detected. If this is an ipv6 address, it needs to be \
                     surrounded by '[' and ']'; {text}"
                ))
            }
            Some((host, port)) => (host, Some(port)),
            None => (text, None),
        }
    };
    if host.is_empty() {
        return refused(format!(
            "Empty host component parsing HostAndPort from \"{text}\""
        ));
    }
    let Some(port) = port else { return Ok(()) };
    match crate::params::startup_integer::<i32>(port) {
        Err(problem) => refused(problem.to_string()),
        Ok(1..=65535) => Ok(()),
        Ok(n) => refused(format!(
            "Port number {n} out of range parsing HostAndPort from \"{text}\""
        )),
    }
}

/// The cursors a `releaseMemory` names.
pub(crate) fn parse_release_memory(doc: &Document) -> Result<Vec<i64>, CommandError> {
    const PATH: &str = "releaseMemory.releaseMemory";
    let ids = match doc.get("releaseMemory") {
        Some(Bson::Array(ids)) => ids,
        None | Some(Bson::Null) => return Ok(Vec::new()),
        Some(other) => return Err(wrong_type(PATH, other, "array")),
    };
    ids.iter()
        .enumerate()
        .map(|(i, id)| match id {
            Bson::Int64(id) => Ok(*id),
            other => Err(wrong_type(&format!("{PATH}.{i}"), other, "long")),
        })
        .collect()
}

/// `releaseMemory`: let go of what an idle cursor holds of the storage
/// engine. A cursor here holds none between batches, so every live one is
/// released as it is and keeps answering `getMore`.
pub fn release_memory(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let mut live = Vec::new();
    let mut not_found = Vec::new();
    for id in &parse_release_memory(doc)? {
        let found = ctx
            .cursors
            .as_ref()
            .and_then(|c| Some((c.owner(*id)?, c.namespace_of(*id)?)));
        match found {
            Some((owner, namespace)) => live.push((*id, owner, namespace)),
            None => not_found.push(Bson::Int64(*id)),
        }
    }
    // `releaseMemoryAnyCursor` on the cluster or on the cursor's namespace,
    // whoever opened it: no built-in role but `__system` has it, so mongod
    // 8.2.11 refuses even `root` its own cursor (measured 2026-12-29).
    if let Some(az) = crate::rbac::enforced(ctx)? {
        const ANY: [&str; 1] = ["releaseMemoryAnyCursor"];
        let allowed = az.is_authorized(&crate::privileges::Resource::Cluster, &ANY)
            || live.iter().all(|(_, _, namespace)| {
                crate::authz_pipeline::namespace(namespace)
                    .is_some_and(|target| az.is_authorized(&target, &ANY))
            });
        if !allowed {
            return Err(crate::authz::unauthorized(&ctx.db_name, doc));
        }
    }
    let used = crate::session::request_key(doc, ctx);
    let mut released = Vec::new();
    let mut with_errors = Vec::new();
    for (id, owner, _) in &live {
        let opened_in = owner.as_ref().map(|o| &o.lsid);
        match crate::session::session_privilege_problem(opened_in, used.as_ref(), ctx) {
            Some(e) => with_errors.push(Bson::Document(doc! {
                "cursorId": *id,
                "status": { "code": e.code, "codeName": &e.code_name, "errmsg": &e.errmsg },
            })),
            None => released.push(Bson::Int64(*id)),
        }
    }
    Ok(doc! {
        "cursorsReleased": released,
        "cursorsNotFound": not_found,
        "cursorsCurrentlyPinned": [],
        "cursorsWithErrors": with_errors,
        "ok": 1.0,
    })
}

/// `filemd5`: the MD5 of a GridFS file's chunks, read in `n` order through
/// an index, as mongod reads them (it runs this query with `notablescan`).
pub fn filemd5(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let files_id = doc.get("filemd5").cloned().unwrap_or(Bson::Null);
    let root = match doc.get("root") {
        None => "fs".to_string(),
        Some(Bson::String(s)) => s.clone(),
        Some(_) => {
            return Err(CommandError::new(
                73,
                "InvalidNamespace",
                "'root' must be of type String",
            ))
        }
    };
    // `partialOk` answers the hash's state as well, and takes one back
    // (`md5state`) with the chunk number to resume at (`startAt`), so a
    // client can hash a file in pieces.
    let partial_ok = doc.get("partialOk").is_some_and(crate::util::true_value);
    let mut md5 = Md5State::new();
    let mut start_at: i32 = 0;
    if partial_ok {
        if let Some(state) = doc.get("md5state") {
            let Bson::Binary(b) = state else {
                return Err(CommandError::new(
                    50847,
                    "Location50847",
                    format!(
                        "The element that calls binDataClean() must be type of BinData, but \
                         type of {} found.",
                        secantus_core::query::bson_type_name(state)
                    ),
                ));
            };
            md5 = Md5State::from_bytes(&b.bytes).ok_or_else(|| {
                CommandError::new(16247, "Location16247", "md5 state not correct size")
            })?;
        }
        start_at = doc.get("startAt").map_or(0, number_int);
    }
    let chunks = format!("{root}.chunks");
    let db = ctx.db_name.clone();
    let storage = ctx.storage()?;
    // An index whose leading field is `files_id` or `n` gives the query a
    // plan; without one, mongod's `notablescan` refuses it.
    let indexed = storage
        .list_indexes(&db, &chunks)
        .map_err(crate::util::command_error)?
        .iter()
        .filter_map(|ix| ix.get_document("key").ok())
        .any(|key| {
            matches!(
                key.keys().next().map(String::as_str),
                Some("files_id" | "n")
            )
        });
    // A collection that is not there needs no plan: mongod answers no
    // chunks (measured 8.2.11, 2026-10-24).
    let exists = storage.collection_exists(&db, &chunks).unwrap_or(true);
    if !indexed && exists {
        return Err(CommandError::new(
            291,
            "NoQueryExecutionPlans",
            format!(
                "error processing query: ns={db}.{chunks}Tree: $and\n    files_id $eq {}\n    n \
                 $gte {start_at}\nSort: {{ files_id: 1, n: 1 }}\nProj: {{}}\n planner returned error :: \
                 caused by :: No indexed plans available, and running with 'notablescan' 2",
                crate::argtypes::render_stage_value(&files_id)
            ),
        ));
    }
    let filter = doc! {"files_id": files_id.clone(), "n": {"$gte": start_at}};
    let sort = doc! {"files_id": 1_i32, "n": 1_i32};
    let rows = storage
        .find(&db, &chunks, &filter, Some(&sort), None)
        .map_err(crate::util::command_error)?;
    let executor = |code: i32, why: String| {
        CommandError::new(
            code,
            crate::util::error_code_name(code),
            format!("Executor error during filemd5 command :: caused by :: {why}"),
        )
    };
    let mut count = start_at;
    for raw in rows {
        let chunk = secantus_core::bsondoc::from_bytes(&raw)
            .map_err(|e| CommandError::new(1, "InternalError", e.to_string()))?;
        let n = chunk.get("n").and_then(crate::util::as_i64).unwrap_or(-1);
        if n != i64::from(count) {
            // A skipped chunk is probably on another shard, as mongod puts it.
            if partial_ok {
                break;
            }
            return Err(executor(10040, "chunks out of order".to_string()));
        }
        match chunk.get("data") {
            Some(Bson::Binary(b)) => md5
                .append(&b.bytes)
                .map_err(|_| executor(MD5_FAILED, "MD5 operation failed".to_string()))?,
            // mongod's own spelling, "misisng" included.
            None => {
                return Err(executor(
                    50848,
                    "The element that calls binDataClean() must be type of BinData, but type \
                     of misisng found. Field name is required"
                        .to_string(),
                ))
            }
            Some(other) => {
                return Err(executor(
                    50849,
                    format!(
                        "The element that calls binDataClean() must be type of BinData, but \
                         type of {} found.",
                        secantus_core::query::bson_type_name(other)
                    ),
                ))
            }
        }
        count = count.wrapping_add(1);
    }
    let mut out = Document::new();
    if partial_ok {
        out.insert(
            "md5state",
            Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: md5.0.to_vec(),
            }),
        );
    }
    let digest = md5
        .finish()
        .map_err(|_| CommandError::new(MD5_FAILED, "Location12220700", "MD5 operation failed"))?;
    out.insert("numChunks", count);
    out.insert(
        "md5",
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
    );
    out.insert("ok", 1.0);
    Ok(out)
}

/// libtomcrypt failing an MD5 step, as mongod reports it.
const MD5_FAILED: i32 = 12220700;

/// mongod's `BSONElement::numberInt`: a number saturated at the int32 range
/// (a double truncated, a decimal rounded half to even, NaN as 0), anything
/// else 0.
pub(crate) fn number_int(v: &Bson) -> i32 {
    let clamp = |n: i64| n.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    match v {
        Bson::Int32(n) => *n,
        Bson::Int64(n) => clamp(*n),
        Bson::Double(d) => *d as i32,
        Bson::Decimal128(_) => secantus_core::decimal_to_i64_saturating(v).map_or(0, clamp),
        _ => 0,
    }
}

/// The reasons `setUserWriteBlockMode` takes, as mongod 8.2.11 names them.
const WRITE_BLOCK_REASONS: &[&str] = &[
    "Unspecified",
    "ClusterToClusterMigrationInProgress",
    "DiskUseThresholdExceeded",
];

/// Whether a `setUserWriteBlockMode` blocks writes, and the reason it gives.
pub(crate) fn parse_user_write_block(doc: &Document) -> Result<(bool, String), CommandError> {
    let mut global = None;
    let mut reason = "Unspecified".to_string();
    for (k, v) in doc.iter().skip(1) {
        match k.as_str() {
            "global" | "reason" if matches!(v, Bson::Null) => {}
            "global" => match v {
                Bson::Boolean(b) => global = Some(*b),
                other => return Err(wrong_type("setUserWriteBlockMode.global", other, "bool")),
            },
            "reason" => match v {
                Bson::String(s) if WRITE_BLOCK_REASONS.contains(&s.as_str()) => reason = s.clone(),
                Bson::String(s) => {
                    return Err(CommandError::new(
                        2,
                        "BadValue",
                        format!(
                            "Enumeration value '{s}' for field 'setUserWriteBlockMode.reason' is \
                             not a valid value."
                        ),
                    ))
                }
                other => return Err(wrong_type("setUserWriteBlockMode.reason", other, "string")),
            },
            k if crate::params::is_generic_arg(k) => {}
            k => {
                return Err(CommandError::new(
                    40415,
                    "IDLUnknownField",
                    format!("BSON field 'setUserWriteBlockMode.{k}' is an unknown field."),
                ))
            }
        }
    }
    match global {
        Some(global) => Ok((global, reason)),
        None => Err(CommandError::new(
            40414,
            "IDLFailedToParse",
            "BSON field 'setUserWriteBlockMode.global' is missing but a required field",
        )),
    }
}

/// `setUserWriteBlockMode`: block every write to a database other than
/// `admin`, `config` and `local` (371 UserWritesBlocked) until it is lifted
/// with the reason it was set with. The block is refused at the write
/// itself, so a command that would change nothing still succeeds; it
/// persists in `config.user_writes_critical_sections`, as mongod's does, and
/// a user holding `bypassWriteBlockingMode` writes past it. Measured on
/// mongod 8.2.11 (2026-10-20), which refuses it on a standalone.
pub fn set_user_write_block_mode(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let (global, reason) = parse_user_write_block(doc)?;
    if ctx.replica_set_name.is_none() {
        return Err(CommandError::new(
            20,
            "IllegalOperation",
            "setUserWriteBlockMode cannot be run on standalones",
        ));
    }
    let storage = ctx.storage()?;
    let current = storage.user_writes_blocked();
    match (global, current) {
        (true, Some(current)) if current != reason => Err(CommandError::new(
            20,
            "IllegalOperation",
            format!(
                "Cannot acquire user writes critical section with different options than the \
                 already existing one. reason: {reason}, current: {current}"
            ),
        )),
        (true, Some(_)) => Ok(doc! {"ok": 1.0}),
        (true, None) => {
            storage
                .set_user_write_block(Some(&reason))
                .map_err(crate::util::command_error)?;
            Ok(doc! {"ok": 1.0})
        }
        (false, Some(current)) if current != reason => Err(CommandError::new(
            20,
            "IllegalOperation",
            format!(
                "Cannot release user writes critical section with different reason than the \
                 already existing one. reason: {reason}, current: {current}"
            ),
        )),
        (false, Some(_)) => {
            storage
                .set_user_write_block(None)
                .map_err(crate::util::command_error)?;
            Ok(doc! {"ok": 1.0})
        }
        (false, None) => Ok(doc! {"ok": 1.0}),
    }
}

/// A guard that lets this command's writes pass a user write block: for an
/// authenticated user holding `bypassWriteBlockingMode`. With authorization
/// off no user holds it, and mongod blocks every client (measured 8.2.11).
pub(crate) fn write_block_bypass(ctx: &CommandContext) -> Option<Box<dyn std::any::Any>> {
    if !ctx.require_auth {
        return None;
    }
    let storage = ctx.storage.as_ref()?;
    storage.user_writes_blocked()?;
    let authenticated = ctx.conn_auth.as_ref().is_some_and(|a| {
        a.lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_authenticated()
    });
    if !authenticated {
        return None;
    }
    let az = crate::rbac::effective(ctx).ok()?;
    az.is_authorized(
        &crate::privileges::Resource::Cluster,
        &["bypassWriteBlockingMode"],
    )
    .then(|| storage.bypass_user_write_block())
    .flatten()
}

/// `rotateCertificates`: re-read the TLS certificate, key and CA files and
/// use them for new connections. With TLS off there is nothing to rotate and
/// mongod 8.2.11 answers `ok`; a file that does not load is 140
/// InvalidSSLConfiguration and the certificate in use stays.
pub fn rotate_certificates(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    for (k, v) in doc.iter().skip(1) {
        match k.as_str() {
            "message" => {
                if !matches!(v, Bson::String(_)) {
                    return Err(wrong_type("rotateCertificates.message", v, "string"));
                }
            }
            k if crate::params::is_generic_arg(k) => {}
            k => {
                return Err(CommandError::new(
                    40415,
                    "IDLUnknownField",
                    format!("BSON field 'rotateCertificates.{k}' is an unknown field."),
                ))
            }
        }
    }
    if let Some(rotator) = &ctx.cert_rotator {
        rotator
            .rotate()
            .map_err(|why| CommandError::new(140, "InvalidSSLConfiguration", why))?;
    }
    Ok(doc! {"ok": 1.0})
}

/// A `validateDBMetadata` request, parsed.
pub(crate) struct ValidateDbMetadata {
    pub(crate) db: Option<String>,
    pub(crate) collection: Option<String>,
    api: Document,
}

/// Parse a `validateDBMetadata` as mongod's parser does, before the command
/// runs and so before it takes a lock (RM-185): its fields in the order
/// sent, a null one absent, and `apiParameters` a struct of its own whose
/// `version` is required (measured 8.2.11).
pub(crate) fn parse_validate_db_metadata(
    doc: &Document,
) -> Result<ValidateDbMetadata, CommandError> {
    let mut api = None;
    let mut db = None;
    let mut collection = None;
    for (k, v) in doc.iter().skip(1) {
        match (k.as_str(), v) {
            ("apiParameters" | "db" | "collection", Bson::Null) => {}
            ("apiParameters", Bson::Document(d)) => api = Some(api_parameters(d)?),
            ("apiParameters", other) => {
                return Err(wrong_type(
                    "validateDBMetadata.apiParameters",
                    other,
                    "object",
                ))
            }
            ("db", Bson::String(s)) => db = Some(s.clone()),
            ("db", other) => return Err(wrong_type("validateDBMetadata.db", other, "string")),
            ("collection", Bson::String(s)) => collection = Some(s.clone()),
            ("collection", other) => {
                return Err(wrong_type("validateDBMetadata.collection", other, "string"))
            }
            (k, _) if crate::params::is_generic_arg(k) => {}
            (k, _) => {
                return Err(CommandError::new(
                    40415,
                    "IDLUnknownField",
                    format!("BSON field 'validateDBMetadata.{k}' is an unknown field."),
                ))
            }
        }
    }
    let Some(api) = api else {
        return Err(CommandError::new(
            40414,
            "IDLFailedToParse",
            "BSON field 'validateDBMetadata.apiParameters' is missing but a required field",
        ));
    };
    Ok(ValidateDbMetadata {
        db,
        collection,
        api,
    })
}

/// `validateDBMetadata.apiParameters`: `version` a string, and required;
/// `strict` and `deprecationErrors` booleans, which a null is not; nothing
/// else (measured 8.2.11).
fn api_parameters(api: &Document) -> Result<Document, CommandError> {
    let mut version = false;
    for (k, v) in api {
        match (k.as_str(), v) {
            ("version", Bson::Null) => {}
            ("version", Bson::String(_)) => version = true,
            ("version", other) => {
                return Err(wrong_type(
                    "validateDBMetadata.apiParameters.version",
                    other,
                    "string",
                ))
            }
            ("strict" | "deprecationErrors", Bson::Boolean(_)) => {}
            ("strict" | "deprecationErrors", other) => {
                return Err(CommandError::new(
                    14,
                    "TypeMismatch",
                    format!(
                        "Field '{k}' should be a boolean value, but found: {}",
                        secantus_core::query::bson_type_name(other)
                    ),
                ))
            }
            (k, _) => {
                return Err(CommandError::new(
                    40415,
                    "IDLUnknownField",
                    format!(
                        "BSON field 'validateDBMetadata.apiParameters.{k}' is an unknown field."
                    ),
                ))
            }
        }
    }
    if !version {
        return Err(CommandError::new(
            40414,
            "IDLFailedToParse",
            "BSON field 'validateDBMetadata.apiParameters.version' is missing but a required field",
        ));
    }
    Ok(api.clone())
}

/// `validateDBMetadata`: what in the catalog API Version 1 does not allow,
/// with `apiParameters: {version: "1", strict: true}` (any other API
/// parameters find nothing). Measured on mongod 8.2.11: a `sparse` or `text`
/// index is listed as 323; a view whose pipeline, nested ones included, uses
/// a stage outside the API fails the command with that stage's 323; other
/// index types, options, validators and collection kinds pass. With no `db`
/// every database is read, in name order, and a database or collection that
/// does not exist has nothing to report.
pub fn validate_db_metadata(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let ValidateDbMetadata {
        db: db_arg,
        collection: coll_arg,
        api,
    } = parse_validate_db_metadata(doc)?;
    let strict_v1 = api.get_str("version") == Ok("1") && api.get_bool("strict") == Ok(true);
    let mut errors: Vec<Bson> = Vec::new();
    if strict_v1 {
        let storage = ctx.storage()?;
        let mut dbs = match db_arg {
            Some(db) => vec![db],
            None => storage
                .list_databases()
                .map_err(crate::util::command_error)?,
        };
        dbs.sort();
        for db in dbs {
            let mut colls = storage
                .list_collections(&db)
                .map_err(crate::util::command_error)?;
            colls.sort();
            for coll in colls {
                if coll_arg.as_ref().is_some_and(|c| *c != coll) {
                    continue;
                }
                let options = storage
                    .get_collection_options(&db, &coll)
                    .unwrap_or_default();
                if options.contains_key("viewOn") {
                    // The catalog keeps a view's pipeline as `viewPipeline`.
                    if let Ok(pipeline) = options.get_array("viewPipeline") {
                        if let Some(stage) = crate::first_non_v1_stage(pipeline) {
                            return Err(crate::api_strict_stage_error(&stage));
                        }
                    }
                    continue;
                }
                for ix in storage.list_indexes(&db, &coll).unwrap_or_default() {
                    let sparse = ix.get_bool("sparse").unwrap_or(false);
                    let text = ix
                        .get_document("key")
                        .is_ok_and(|k| k.values().any(|v| v.as_str() == Some("text")));
                    if sparse || text {
                        errors.push(Bson::Document(doc! {
                            "ns": format!("{db}.{coll}"),
                            "code": 323,
                            "codeName": "APIStrictError",
                            "errmsg": format!(
                                "The index with name {} is not allowed in API version 1.",
                                ix.get_str("name").unwrap_or_default()
                            ),
                        }));
                    }
                }
            }
        }
    }
    Ok(doc! {"apiVersionErrors": errors, "ok": 1.0})
}

#[cfg(test)]
mod tests {
    use super::parse_validate_db_metadata;
    use bson::{doc, Bson, Document};

    fn refusal(doc: Document) -> (i32, String) {
        let e = parse_validate_db_metadata(&doc).err().expect("refused");
        (e.code, e.errmsg)
    }

    /// mongod 8.2.11's answers, measured 2026-11-08.
    #[test]
    fn validate_db_metadata_parses_api_parameters_as_mongod() {
        let missing = "is missing but a required field";
        let (code, msg) = refusal(doc! {"validateDBMetadata": 1, "apiParameters": {}});
        assert_eq!(code, 40414);
        assert_eq!(
            msg,
            format!("BSON field 'validateDBMetadata.apiParameters.version' {missing}")
        );
        let (code, msg) = refusal(doc! {"validateDBMetadata": 1, "apiParameters": Bson::Null});
        assert_eq!(code, 40414);
        assert_eq!(
            msg,
            format!("BSON field 'validateDBMetadata.apiParameters' {missing}")
        );
        let (code, msg) = refusal(doc! {
            "validateDBMetadata": 1, "apiParameters": {"version": "1", "strict": Bson::Null}
        });
        assert_eq!(code, 14);
        assert_eq!(
            msg,
            "Field 'strict' should be a boolean value, but found: null"
        );
        let (code, msg) = refusal(doc! {"validateDBMetadata": 1, "apiParameters": {"bogus": 1}});
        assert_eq!(code, 40415);
        assert_eq!(
            msg,
            "BSON field 'validateDBMetadata.apiParameters.bogus' is an unknown field."
        );
        // In the order sent.
        let (_, msg) = refusal(doc! {
            "validateDBMetadata": 1, "collection": 1, "apiParameters": {"version": 1}
        });
        assert!(msg.contains("'validateDBMetadata.collection'"), "{msg}");
        // A null `db` is no `db`.
        let parsed = parse_validate_db_metadata(&doc! {
            "validateDBMetadata": 1, "db": Bson::Null, "apiParameters": {"version": "1"}
        })
        .unwrap();
        assert_eq!(parsed.db, None);
    }
}
