//! The session and transaction fields any command may carry -- `lsid`,
//! `txnNumber`, `autocommit`, `startTransaction` -- and what they make of the
//! command: a statement of a multi-document transaction, a retryable write,
//! or an ordinary command that belongs to a session.
//!
//! Every rule here was measured against mongod 8.2.11 with
//! `tools/probes/transactions.py`. Three of them are easy to get wrong:
//!
//! * A command a transaction does not allow at all (`count`, `ping`, ...) is
//!   refused BEFORE the transaction is touched: as a first statement it starts
//!   nothing, and later it leaves the transaction open. A statement that
//!   fails while RUNNING (a `$out` stage, a duplicate key) aborts it.
//! * A retryable write is remembered per STATEMENT, and only for a statement
//!   that wrote. A retry answers for the statements already applied
//!   (`retriedStmtIds`) and runs the rest.
//! * A cursor belongs to the session, and the transaction, that opened it.

use crate::util::ReplyOk;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use bson::{doc, Bson, Document};

use crate::cursors::CursorOwner;
use crate::transactions::{self, StmtRecord, Transaction, TransactionRegistry};
use crate::{CommandContext, CommandError, Handler};

/// A command's session fields, checked.
pub(crate) struct Envelope {
    pub lsid: Option<Vec<u8>>,
    pub txn_number: Option<i64>,
    /// `autocommit: false`: a statement of a multi-document transaction.
    pub in_txn: bool,
    pub start: bool,
}

/// The name mongod's parser gives a command's own fields in a type error:
/// the command name, except for `find`.
fn struct_name(command: &str) -> &str {
    if command == "find" {
        "FindCommandRequest"
    } else {
        command
    }
}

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

fn invalid_options(message: impl Into<String>) -> CommandError {
    CommandError::new(72, "InvalidOptions", message)
}

fn not_in_transaction(message: impl Into<String>) -> CommandError {
    CommandError::new(263, "OperationNotSupportedInTransaction", message)
}

pub(crate) fn binary_subtype_name(subtype: bson::spec::BinarySubtype) -> &'static str {
    use bson::spec::BinarySubtype as B;
    match subtype {
        B::Generic => "general",
        B::Function => "function",
        B::BinaryOld => "byte(deprecated)",
        B::UuidOld => "UUID(deprecated)",
        B::Uuid => "UUID",
        B::Md5 => "MD5",
        B::Encrypted => "encrypt",
        B::Column => "column",
        B::Sensitive => "sensitive",
        B::Vector => "vector",
        _ => "Custom",
    }
}

/// The 16 bytes of a session id document `{id: UUID}`, whose fields are named
/// under `path` in an error.
pub(crate) fn session_id(lsid: &Document, path: &str) -> Result<Vec<u8>, CommandError> {
    let id = session_shape(lsid, path)?;
    txn_number_needs_uuid(lsid)?;
    Ok(id)
}

/// [`session_id`], less what mongod checks of it only once the whole command
/// has parsed. The fields are checked in the order they were sent.
pub(crate) fn session_shape(lsid: &Document, path: &str) -> Result<Vec<u8>, CommandError> {
    let mut id = None;
    for (key, value) in lsid {
        let here = || format!("{path}.{key}");
        match (key.as_str(), value) {
            ("id" | "uid" | "txnNumber" | "txnUUID", Bson::Null) => {}
            ("id", v) => id = Some(crate::generic::uuid(&here(), v)?.to_vec()),
            ("txnUUID", v) => {
                crate::generic::uuid(&here(), v)?;
            }
            ("txnNumber", Bson::Int64(_)) => {}
            ("txnNumber", v) => return Err(wrong_type(&here(), v, "long")),
            ("uid", Bson::Binary(uid)) if uid.subtype != bson::spec::BinarySubtype::Generic => {
                return Err(CommandError::new(
                    14,
                    "TypeMismatch",
                    format!(
                        "BSON field '{path}.uid' is the wrong binData type '{}', expected type \
                         'general'",
                        binary_subtype_name(uid.subtype)
                    ),
                ));
            }
            ("uid", Bson::Binary(uid)) if uid.bytes.len() != DIGEST_LEN => {
                return Err(CommandError::new(
                    12,
                    "UnsupportedFormat",
                    format!("Unsupported SHA256Block hash length: {}", uid.bytes.len()),
                ));
            }
            ("uid", Bson::Binary(_)) => {}
            ("uid", v) => return Err(wrong_type(&here(), v, "binData")),
            _ => {
                return Err(CommandError::new(
                    40415,
                    "IDLUnknownField",
                    format!("BSON field '{path}.{key}' is an unknown field."),
                ))
            }
        }
    }
    id.ok_or_else(|| {
        CommandError::new(
            40414,
            "IDLFailedToParse",
            format!("BSON field '{path}.id' is missing but a required field"),
        )
    })
}

fn txn_number_needs_uuid(lsid: &Document) -> Result<(), CommandError> {
    if lsid.contains_key("txnNumber") && !lsid.contains_key("txnUUID") {
        return Err(invalid_options(
            "Cannot specify txnNumber in lsid without specifying txnUUID",
        ));
    }
    Ok(())
}

/// The commands that run in no transaction and take no transaction number,
/// and say so before anything else about their session fields.
fn takes_no_transaction(name: &str) -> bool {
    matches!(
        name,
        "hello" | "isMaster" | "ismaster" | "ping" | "connectionStatus" | "listCommands"
    )
}

/// The bytes of a session's UUID and of its owner's SHA-256.
const ID_LEN: usize = 16;
const DIGEST_LEN: usize = 32;

/// What this server keeps a session under: its id followed by the digest of
/// the user it belongs to. mongod's `LogicalSessionId` is the pair, so two
/// users naming one id have a session each, and neither can reach the
/// other's transaction, retryable writes or cursors.
pub(crate) fn session_key(id: &[u8], uid: &[u8]) -> Vec<u8> {
    [id, uid].concat()
}

/// The id and the owner's digest a session key is made of. Bytes that are
/// no key are an id of no user.
pub(crate) fn key_parts(key: &[u8]) -> (Vec<u8>, Vec<u8>) {
    if key.len() == ID_LEN + DIGEST_LEN {
        let (id, uid) = key.split_at(ID_LEN);
        (id.to_vec(), uid.to_vec())
    } else {
        (key.to_vec(), user_digest(&[]))
    }
}

/// Whether the connection has access control on and nobody logged in:
/// mongod gives such a command no session, whatever `lsid` it carries.
fn nobody_logged_in(ctx: &CommandContext) -> bool {
    ctx.require_auth && authenticated(ctx).is_empty()
}

/// The digest of the user the session `lsid` belongs to: the one it names,
/// which `check_uid` has allowed, and otherwise the caller's.
fn owner_digest(lsid: &Document, ctx: &CommandContext) -> Vec<u8> {
    match lsid.get("uid") {
        Some(Bson::Binary(uid)) if uid.bytes.len() == DIGEST_LEN && !nobody_logged_in(ctx) => {
            uid.bytes.clone()
        }
        _ => user_digest(&authenticated(ctx)),
    }
}

/// mongod's `makeLogicalSessionId`: a session id may name its owner when
/// that is the caller, or when the caller may take `action` on the cluster.
fn check_uid(lsid: &Document, ctx: &CommandContext, action: &str) -> Result<(), CommandError> {
    let Some(Bson::Binary(uid)) = lsid.get("uid") else {
        return Ok(());
    };
    if !ctx.require_auth || uid.bytes == user_digest(&authenticated(ctx)) {
        return Ok(());
    }
    let allowed = crate::rbac::effective(ctx)?
        .is_authorized(&crate::privileges::Resource::Cluster, &[action]);
    if allowed {
        return Ok(());
    }
    Err(CommandError::new(
        13,
        "Unauthorized",
        "Unauthorized to set user digest in LogicalSessionId",
    ))
}

/// Refuse a command whose `lsid` names another user's session: after the
/// command's parse and before its authorization, where mongod does
/// (measured 8.2.11, 2026-12-29).
pub(crate) fn check_owner(doc: &Document, ctx: &CommandContext) -> Result<(), CommandError> {
    match doc.get("lsid") {
        Some(Bson::Document(lsid)) if !nobody_logged_in(ctx) => check_uid(lsid, ctx, "impersonate"),
        _ => Ok(()),
    }
}

/// The key of the session a command runs in, if it names one.
pub(crate) fn request_key(doc: &Document, ctx: &CommandContext) -> Option<Vec<u8>> {
    let lsid = doc.get_document("lsid").ok()?;
    let id = session_id(lsid, "lsid").ok()?;
    Some(session_key(&id, &owner_digest(lsid, ctx)))
}

fn bool_field(doc: &Document, field: &str, command: &str) -> Result<Option<bool>, CommandError> {
    match doc.get(field) {
        None | Some(Bson::Null) => Ok(None),
        Some(Bson::Boolean(b)) => Ok(Some(*b)),
        Some(other) => Err(wrong_type(
            &format!("{}.{field}", struct_name(command)),
            other,
            "bool",
        )),
    }
}

type Fields = (Option<Vec<u8>>, Option<i64>, Option<bool>, Option<bool>);

fn fields(name: &str, doc: &Document) -> Result<Fields, CommandError> {
    let owner = struct_name(name);
    let lsid = match doc.get("lsid") {
        None | Some(Bson::Null) => None,
        Some(Bson::Document(d)) => Some(session_shape(d, &format!("{owner}.lsid"))?),
        Some(other) => return Err(wrong_type(&format!("{owner}.lsid"), other, "object")),
    };
    let txn_number = match doc.get("txnNumber") {
        None | Some(Bson::Null) => None,
        Some(Bson::Int64(n)) => Some(*n),
        Some(other) => return Err(wrong_type(&format!("{owner}.txnNumber"), other, "long")),
    };
    let autocommit = bool_field(doc, "autocommit", name)?;
    let start = bool_field(doc, "startTransaction", name)?;
    Ok((lsid, txn_number, autocommit, start))
}

/// What mongod checks of a command's session fields before it runs the
/// command: who owns the session, that this server keeps transactions at
/// all, and [`parse`].
pub(crate) fn check(name: &str, doc: &Document, ctx: &CommandContext) -> Result<(), CommandError> {
    check_owner(doc, ctx)?;
    refuse_on_standalone(name, doc, ctx)?;
    let env = parse(name, doc)?;
    // Killing sessions is no statement of the transaction it is sent in.
    if env.txn_number.is_none()
        || matches!(
            name,
            "killSessions" | "killAllSessions" | "killAllSessionsByPattern"
        )
    {
        return Ok(());
    }
    if !env.in_txn {
        if is_retryable_write(name) {
            return Ok(());
        }
        return Err(not_a_retryable_write(name));
    }
    match forbidden_in_transaction(name, doc, ctx, env.start) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// A standalone mongod refuses every command that carries a `txnNumber`,
/// before the checks of [`parse`]. The commands that take no transaction
/// number answer 50889 first, and the commands that kill sessions pass
/// (measured 8.2.11 without `--replSet`).
fn refuse_on_standalone(
    name: &str,
    doc: &Document,
    ctx: &CommandContext,
) -> Result<(), CommandError> {
    if ctx.replica_set_name.is_some()
        || takes_no_transaction(name)
        || matches!(
            name,
            "killSessions" | "killAllSessions" | "killAllSessionsByPattern"
        )
        || fields(name, doc)?.1.is_none()
    {
        return Ok(());
    }
    Err(CommandError::new(
        20,
        "IllegalOperation",
        "Transaction numbers are only allowed on a replica set member or mongos",
    ))
}

/// Read and check a command's session fields: their parse, and then what
/// mongod checks of them once the command has parsed, before it runs (a
/// `txnNumber` with no `lsid`, `autocommit: true`, ...: written to the slow
/// log, and not a connection's first command, measured 8.2.11).
pub(crate) fn parse(name: &str, doc: &Document) -> Result<Envelope, CommandError> {
    let (lsid, txn_number, autocommit, start) = fields(name, doc)?;

    if takes_no_transaction(name) {
        if autocommit.is_some() {
            return Err(not_in_transaction(
                "This command is not supported in transactions",
            ));
        }
        if txn_number.is_some() {
            return Err(CommandError::new(
                50889,
                "Location50889",
                "It is illegal to provide a txnNumber for this command",
            ));
        }
    }
    if let Ok(id) = doc.get_document("lsid") {
        txn_number_needs_uuid(id)?;
        // A session id with a `txnUUID` is one mongod makes for itself, for
        // a transaction it runs inside another command.
        let in_transaction = autocommit == Some(false) && txn_number.is_some();
        if id.contains_key("txnUUID") && !in_transaction {
            return Err(invalid_options(
                "Internal sessions are not supported outside of transactions",
            ));
        }
    }
    if txn_number.is_some() && lsid.is_none() {
        return Err(invalid_options(
            "Transaction number requires a session ID to also be specified",
        ));
    }
    if txn_number.is_some_and(|n| n < 0) {
        return Err(invalid_options("Transaction number cannot be negative"));
    }
    if autocommit.is_some() && txn_number.is_none() {
        return Err(invalid_options(
            "'autocommit' field requires a transaction number to also be specified",
        ));
    }
    if autocommit == Some(true) {
        return Err(invalid_options(
            "Specifying autocommit=true is not allowed.",
        ));
    }
    if start.is_some() && autocommit.is_none() {
        return Err(invalid_options(
            "'startTransaction' field requires 'autocommit' field to also be specified",
        ));
    }
    if start == Some(false) {
        return Err(invalid_options(
            "Specifying startTransaction=false is not allowed.",
        ));
    }
    if txn_number.is_some()
        && autocommit.is_none()
        && !matches!(doc.get("txnRetryCounter"), None | Some(Bson::Null))
    {
        return Err(invalid_options(
            "Cannot specify txnRetryCounter for a retryable write",
        ));
    }
    Ok(Envelope {
        lsid,
        txn_number,
        in_txn: autocommit == Some(false),
        start: start == Some(true),
    })
}

fn is_ending(name: &str) -> bool {
    name == "commitTransaction" || name == "abortTransaction"
}

fn is_retryable_write(name: &str) -> bool {
    matches!(
        name,
        "insert" | "update" | "delete" | "findAndModify" | "findandmodify" | "bulkWrite"
    )
}

/// Run `handler` for `name` as its session fields direct.
pub(crate) fn run(
    name: &str,
    handler: Handler,
    doc: &Document,
    ctx: &mut CommandContext,
) -> Document {
    if ctx.replica_set_name.is_none()
        && matches!(
            name,
            "killSessions" | "killAllSessions" | "killAllSessionsByPattern"
        )
    {
        return crate::run_handler(handler, doc, ctx);
    }
    if let Err(e) = refuse_on_standalone(name, doc, ctx) {
        return e.into_reply();
    }
    let env = match parse(name, doc) {
        Ok(mut env) => {
            env.lsid = request_key(doc, ctx);
            if let (Some(key), Some(server)) = (&env.lsid, &ctx.server_params) {
                server.note_session(key);
            }
            env
        }
        Err(e) => return e.into_reply(),
    };
    let owner = env.lsid.clone().map(|lsid| CursorOwner {
        lsid,
        txn_number: env.txn_number.filter(|_| env.in_txn),
    });
    let users = authenticated(ctx);
    // A transaction statement's writes name the transaction in the oplog,
    // by the logical session as mongod records it: the id the client sent
    // and the SHA-256 of `user@db`, which is of the empty string for none
    // (mongod 8.2.11).
    let txn_session = env
        .lsid
        .clone()
        .zip(env.txn_number)
        .filter(|_| env.in_txn)
        .and_then(|(key, txn)| {
            crate::bsondoc::to_vec(&logical_session_id(&key))
                .ok()
                .map(|bytes| (bytes, txn))
        });
    if let Some(s) = ctx.storage.as_ref() {
        s.set_oplog_session(txn_session);
    }
    // A cursor the command opens keeps whether it runs under a write
    // concern, as mongod's keeps its opener's (RM-489).
    let write_concern = crate::opdebug::has_write_concern(doc);
    let reply = crate::cursors::with_opener(owner, users, write_concern, || {
        run_checked(name, handler, doc, ctx, &env)
    });
    if let Some(s) = ctx.storage.as_ref() {
        s.set_oplog_session(None);
    }
    reply
}

fn run_checked(
    name: &str,
    handler: Handler,
    doc: &Document,
    ctx: &mut CommandContext,
    env: &Envelope,
) -> Document {
    // A command with a `txnNumber` checks its session out for as long as it
    // runs, and one that finds it out waits (mongod 8.2.11). Commands with
    // only an `lsid` do not wait, and neither do the commands that kill
    // sessions, which end the command holding one.
    let _checkout = match (&env.lsid, env.txn_number, ctx.transactions.clone()) {
        (Some(lsid), Some(_), Some(registry))
            if !matches!(
                name,
                "killSessions" | "killAllSessions" | "killAllSessionsByPattern"
            ) =>
        {
            match registry.check_out(lsid, crate::ops::current_killed) {
                Some(out) => Some(out),
                None => return crate::ops::kill_error().into_reply(),
            }
        }
        _ => None,
    };
    if is_ending(name) {
        if let Some(e) = ending_problem(name, ctx, env) {
            return e.into_reply();
        }
        if let (Some(lsid), Some(_), Some(registry)) =
            (&env.lsid, env.txn_number, &ctx.transactions)
        {
            registry.first_checkout(lsid);
        }
        // A commit of an open transaction takes mongod's commit locks, not a
        // statement's chain (RM-355).
        if name == "commitTransaction" && ctx.replica_set_name.is_some() && ctx.locks.is_some() {
            if let (Some(lsid), Some(n), Some(registry)) =
                (&env.lsid, env.txn_number, &ctx.transactions)
            {
                if let Some(plan) = registry.open_for_commit(lsid, n) {
                    ctx.commit_plan = Some(plan);
                    ctx.txn_locks = true;
                }
            }
        }
        return crate::run_handler(handler, doc, ctx);
    }
    let (Some(lsid), Some(txn_number)) = (&env.lsid, env.txn_number) else {
        if name == "getMore" {
            if let Some(e) = cursor_problem(doc, ctx, env) {
                return e.into_reply();
            }
        }
        return crate::run_handler(handler, doc, ctx);
    };
    if !env.in_txn {
        if ctx.db_name == "local" && name != "bulkWrite" {
            if let Some(reply) = unreplicated_retryable_write(name, doc, ctx) {
                return reply;
            }
            return crate::run_handler(handler, doc, ctx);
        }
        let Some(registry) = ctx.transactions.clone() else {
            return crate::run_handler(handler, doc, ctx);
        };
        return retryable_write(name, handler, doc, ctx, &registry, lsid, txn_number);
    }
    // Killing sessions is no statement of the transaction it is sent in: it
    // runs, and may well abort that very transaction.
    if matches!(
        name,
        "killSessions" | "killAllSessions" | "killAllSessionsByPattern"
    ) {
        return crate::run_handler(handler, doc, ctx);
    }
    if let Some(e) = statement_refusal(doc, env) {
        return e.into_reply();
    }
    let Some(registry) = ctx.transactions.clone() else {
        return crate::run_handler(handler, doc, ctx);
    };
    // The session's participant reads its history at its first checkout,
    // whatever command it is, a transaction's first statement included.
    if registry.first_checkout(lsid) && ctx.replica_set_name.is_some() {
        let session = logical_session_id(lsid);
        // A session the catalog has not seen but storage holds a row for (a
        // restart) refreshes through that row, a transaction's first
        // statement too (RM-355).
        let mut row_txn = None;
        if !registry.knows(lsid) {
            if let Some(s) = ctx.storage.as_ref() {
                if let Ok(Some((active, _))) = retryable_history(s.as_ref(), &session) {
                    row_txn = Some(active);
                }
            }
        }
        if let Err(e) = refresh_session_reads(ctx, &session, row_txn, true) {
            registry.refresh_failed(lsid);
            return e.into_reply();
        }
        crate::lock_manager::note_command_transition_taken();
    }
    let txn = match registry.for_statement(lsid, txn_number, env.start) {
        Ok(t) => t,
        Err(reply) => return reply,
    };
    note_statement(doc, ctx, env, &txn);
    let began = std::time::Instant::now();
    let reply = statement(name, handler, doc, ctx, env, &registry, &txn);
    let mut t = txn.lock().unwrap_or_else(|e| e.into_inner());
    t.active_micros += began.elapsed().as_micros() as i64;
    crate::rwconcern::count_read(doc, &reply, ctx, Some(t.read_concern.as_ref()));
    reply
}

/// Record on the transaction what its `idleSession` row lists of the
/// statement about to run: the connection, and on its first statement the
/// `readConcern` with mongod's `provenance` (RM-216).
fn note_statement(
    doc: &Document,
    ctx: &CommandContext,
    env: &Envelope,
    txn: &Arc<Mutex<Transaction>>,
) {
    let (client, meta) = ctx
        .conn_auth
        .as_ref()
        .map(|a| {
            let g = a.lock().unwrap_or_else(|e| e.into_inner());
            (g.peer_address.clone(), g.client_metadata.clone())
        })
        .unwrap_or_default();
    let mut t = txn.lock().unwrap_or_else(|e| e.into_inner());
    t.last_client = Some((ctx.connection_id, client, meta));
    if env.start {
        t.read_concern = match doc.get("readConcern") {
            Some(Bson::Document(rc)) if rc.contains_key("level") => {
                let mut rc = rc.clone();
                rc.insert("provenance", "clientSupplied");
                Some(rc)
            }
            _ => None,
        };
    }
}

fn not_a_retryable_write(name: &str) -> CommandError {
    CommandError::new(
        50768,
        "NotARetryableWriteCommand",
        format!(
            "txnNumber may only be provided for multi-document transactions and retryable \
             write commands. autocommit:false was not provided, and {name} is not a retryable \
             write command."
        ),
    )
}

/// Why a `commitTransaction` / `abortTransaction` cannot run as sent.
fn ending_problem(name: &str, ctx: &CommandContext, env: &Envelope) -> Option<CommandError> {
    if env.txn_number.is_none() {
        return Some(CommandError::new(
            125,
            "CommandFailed",
            format!("{name} must be run within a transaction"),
        ));
    }
    if ctx.db_name != "admin" {
        return Some(CommandError::new(
            13,
            "Unauthorized",
            format!("{name} may only be run against the admin database."),
        ));
    }
    None
}

/// Commands a multi-document transaction may contain.
fn allowed_in_transaction(name: &str) -> bool {
    matches!(
        name,
        "insert"
            | "update"
            | "delete"
            | "findAndModify"
            | "findandmodify"
            | "find"
            | "getMore"
            | "killCursors"
            | "aggregate"
            | "distinct"
            | "bulkWrite"
            | "create"
            | "createIndexes"
    )
}

/// Why a command cannot be a statement of a transaction at all. Checked with
/// the session's fields, before anything else of the command, so it neither
/// starts nor aborts one.
fn forbidden_in_transaction(
    name: &str,
    doc: &Document,
    ctx: &CommandContext,
    start: bool,
) -> Option<CommandError> {
    if is_ending(name) {
        let what = if name == "commitTransaction" {
            "a commit"
        } else {
            "an abort"
        };
        return start
            .then(|| not_in_transaction(format!("Cannot start a transaction with {what}")));
    }
    if !allowed_in_transaction(name) {
        return Some(not_in_transaction(match name {
            _ if takes_no_transaction(name) => {
                "This command is not supported in transactions".to_string()
            }
            "count" => "Cannot run 'count' in a multi-document transaction. Please see \
                        http://dochub.mongodb.org/core/transaction-count for a recommended \
                        alternative."
                .to_string(),
            _ => format!("Cannot run '{name}' in a multi-document transaction."),
        }));
    }
    match ctx.db_name.as_str() {
        "config" => {
            return Some(not_in_transaction(
                "Cannot run command against the config database in a transaction.",
            ))
        }
        "local" => {
            return Some(not_in_transaction(
                "Cannot run command against the 'local' database in a transaction.",
            ))
        }
        _ => {}
    }
    if doc.get_str(name) == Ok("system.views") {
        return Some(not_in_transaction(format!(
            "Cannot run command against the '{}.system.views' collection in a transaction.",
            ctx.db_name
        )));
    }
    if name == "killCursors" && start {
        return Some(not_in_transaction(
            "Cannot run killCursors as the first operation in a multi-document transaction.",
        ));
    }
    None
}

/// The concerns a statement of a transaction may not carry. Checked before
/// the transaction is looked up, so a refused one neither starts nor aborts
/// it.
fn statement_refusal(doc: &Document, env: &Envelope) -> Option<CommandError> {
    if doc.get("writeConcern").is_some_and(|w| *w != Bson::Null) {
        return Some(invalid_options(
            "writeConcern is not allowed within a multi-statement transaction",
        ));
    }
    if let Some(Bson::Document(rc)) = doc.get("readConcern") {
        if !env.start {
            if !rc.is_empty() {
                return Some(invalid_options(
                    "Only the first command in a transaction may specify a readConcern",
                ));
            }
        } else if let Some(level) = rc.get("level").and_then(Bson::as_str) {
            if !matches!(level, "local" | "majority" | "snapshot") {
                return Some(invalid_options(
                    "The readConcern level must be either 'local' (default), 'majority' or \
                     'snapshot' in order to run in a transaction",
                ));
            }
        }
    }
    None
}

/// The users the connection has authenticated, as `(db, user)`.
pub(crate) fn authenticated(ctx: &CommandContext) -> Vec<(String, String)> {
    ctx.conn_auth
        .as_ref()
        .map(|a| {
            a.lock()
                .unwrap_or_else(|e| e.into_inner())
                .authenticated
                .clone()
        })
        .unwrap_or_default()
}

/// The `uid` of a logical session as mongod stamps it: the SHA-256 of
/// `user@db` for the one authenticated user, of the empty string for none.
pub(crate) fn user_digest(users: &[(String, String)]) -> Vec<u8> {
    use sha2::Digest;
    match users {
        [(db, user)] => sha2::Sha256::digest(format!("{user}@{db}").as_bytes()).to_vec(),
        _ => sha2::Sha256::digest(b"").to_vec(),
    }
}

/// Why a logged-in user may not touch a cursor of session `opened_in` from
/// session `used`: only a user who may impersonate can.
pub(crate) fn session_privilege_problem(
    opened_in: Option<&Vec<u8>>,
    used: Option<&Vec<u8>>,
    ctx: &CommandContext,
) -> Option<CommandError> {
    if !ctx.require_auth || opened_in == used || nobody_logged_in(ctx) {
        return None;
    }
    match crate::rbac::effective(ctx) {
        Ok(az) if az.is_authorized(&crate::privileges::Resource::Cluster, &["impersonate"]) => None,
        Ok(_) => {
            let text = |key: Option<&Vec<u8>>| {
                key.map_or_else(|| "none".to_string(), |k| transactions::session_text(k))
            };
            Some(CommandError::new(
                13,
                "Unauthorized",
                format!(
                    "Cursor session id ({}) is not the same as the operation context's \
                     session id ({})",
                    text(opened_in),
                    text(used)
                ),
            ))
        }
        Err(e) => Some(e),
    }
}

/// Why a `getMore` may not read its cursor: a cursor is read only by the
/// user, the session and the transaction that opened it.
fn cursor_problem(doc: &Document, ctx: &CommandContext, env: &Envelope) -> Option<CommandError> {
    let id = doc.get("getMore").and_then(crate::util::as_i64)?;
    if let Some(e) = crate::cursors::user_problem(id, ctx) {
        return Some(e);
    }
    let cursors = ctx.cursors.as_ref()?;
    if cursors.in_use(id) {
        return Some(crate::cursors::in_use_error(id));
    }
    let opened_by = cursors.owner(id)?;
    // With a user logged in, mongod checks the session as a privilege before
    // it checks how the cursor was opened (measured 8.2.11, 2026-12-29).
    let opened_in = opened_by.as_ref().map(|o| &o.lsid);
    if let Some(e) = session_privilege_problem(opened_in, env.lsid.as_ref(), ctx) {
        return Some(e);
    }
    let refuse = |code: i32, rest: String| {
        Some(CommandError::new(
            code,
            format!("Location{code}"),
            format!("Cannot run getMore on cursor {id}, which was {rest}"),
        ))
    };
    let Some(owner) = opened_by else {
        return match &env.lsid {
            Some(lsid) => refuse(
                50736,
                format!(
                    "not created in a session, in session {}",
                    transactions::session_text(lsid)
                ),
            ),
            None => None,
        };
    };
    let created = transactions::session_text(&owner.lsid);
    let Some(lsid) = &env.lsid else {
        return refuse(
            50737,
            format!("created in session {created}, without an lsid"),
        );
    };
    if *lsid != owner.lsid {
        return refuse(
            50738,
            format!(
                "created in session {created}, in session {}",
                transactions::session_text(lsid)
            ),
        );
    }
    let now = env.txn_number.filter(|_| env.in_txn);
    match (owner.txn_number, now) {
        (None, Some(n)) => refuse(
            50739,
            format!("not created in a transaction, in transaction {n}"),
        ),
        (Some(m), None) => refuse(
            50740,
            format!("created in transaction {m}, without a txnNumber"),
        ),
        (Some(m), Some(n)) if m != n => refuse(
            50741,
            format!("created in transaction {m}, in transaction {n}"),
        ),
        _ => None,
    }
}

/// How mongod words the refusal of `stage` in a transaction, when it refuses
/// it for what it is.
fn refused_stage(stage: &Bson) -> Option<String> {
    let name = crate::aggregate::stage_name(stage);
    Some(match name {
        "$out" | "$merge" => format!("{name} cannot be used in a transaction"),
        "$changeStream" | "$listLocalSessions" | "$listSessions" => format!(
            "Operation not permitted in transaction :: caused by :: Aggregation stage \
             {name} cannot run within a multi-document transaction."
        ),
        "$collStats" | "$indexStats" | "$unionWith" | "$currentOp" | "$planCacheStats" => {
            format!("Stage not supported inside of a multi-document transaction: {name}")
        }
        _ => return None,
    })
}

/// The stages of the view `coll` is, empty for a collection.
fn view_stages(storage: Option<&dyn crate::storage::Storage>, db: &str, coll: &str) -> Vec<Bson> {
    storage
        .filter(|s| crate::views::is_view(*s, db, coll))
        .and_then(|s| crate::aggregate::resolve_view(s, db, coll, Vec::new()).ok())
        .map_or_else(Vec::new, |(_, stages)| stages)
}

/// The refusal of a stage of `pipeline`, over `coll`, that a transaction does
/// not run (measured 8.2.11, 2027-01-02). First those of the pipelines its
/// stages hold, with the view each reads, as the stages are parsed; then an
/// `$out` or a `$merge` of its own; then the same of the view `coll` is, whose
/// stages come ahead of its own. What a `$graphLookup` reads is refused as it runs
/// ([`view_refusal`]).
fn stage_refusal(
    storage: Option<&dyn crate::storage::Storage>,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
) -> Option<CommandError> {
    let held = |stage: &Bson| {
        let spec = stage.as_document().and_then(|d| d.values().next());
        let from = match (crate::aggregate::stage_name(stage), spec) {
            ("$unionWith", Some(Bson::String(coll))) => Some(coll.as_str()),
            ("$unionWith", Some(Bson::Document(spec))) => spec.get_str("coll").ok(),
            ("$lookup", Some(Bson::Document(spec))) => spec.get_str("from").ok(),
            _ => None,
        };
        let pipelines = crate::aggregate::sub_pipelines(stage);
        if pipelines.is_empty() {
            return stage_refusal(storage, db, from?, &[]);
        }
        pipelines
            .into_iter()
            .find_map(|(_, stages, _)| stage_refusal(storage, db, from.unwrap_or(""), stages))
    };
    if let Some(refused) = pipeline.iter().find_map(held) {
        return Some(refused);
    }
    let writes = |s: &&Bson| matches!(crate::aggregate::stage_name(s), "$out" | "$merge");
    let view = view_stages(storage, db, coll);
    if let Some(message) = pipeline.iter().find(writes).and_then(refused_stage) {
        return Some(not_in_transaction(message));
    }
    view.iter().find_map(held).or_else(|| {
        let refused = view.iter().chain(pipeline).find_map(refused_stage);
        refused.map(not_in_transaction)
    })
}

/// Why the statement this thread runs cannot read the view `coll`: a stage of
/// the view that no transaction runs.
pub(crate) fn view_refusal(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
) -> Option<CommandError> {
    crate::lock_manager::in_transaction_command()
        .then(|| stage_refusal(Some(storage), db, coll, &[]))
        .flatten()
}

/// What a transaction knows of a collection it created: whether it has since
/// put a document in it.
type Created = HashMap<String, bool>;

/// Why a statement that IS allowed in a transaction cannot run in this one.
/// The transaction is open by now, and this aborts it.
fn running_refusal(
    name: &str,
    doc: &Document,
    ctx: &CommandContext,
    env: &Envelope,
    created: &Created,
) -> Option<CommandError> {
    if name == "getMore" {
        return cursor_problem(doc, ctx, env);
    }
    if name == "aggregate" {
        if let Some(Bson::Array(pipeline)) = doc.get("pipeline") {
            let refusal = stage_refusal(
                ctx.storage.as_deref(),
                &ctx.db_name,
                doc.get_str(name).unwrap_or(""),
                pipeline,
            );
            // The refused statement ran no plan, and counts its checks as
            // the statements it would have been: the locks' and dispatch's
            // (measured 8.2.11, 2026-12-11: 27 for `$unionWith`,
            // `$collStats`, `$indexStats`, `$out` and `$merge`, a planning
            // check short of a `$match`'s 28).
            if refusal.is_some() {
                secantus_core::deadline::pipeline_counted();
            }
            return refusal;
        }
        return None;
    }
    let coll = doc.get_str(name).ok()?;
    let ns = format!("{}.{coll}", ctx.db_name);
    let storage = ctx.storage.as_ref()?;
    // Whether it existed before this transaction: the checks read on the
    // transaction's session, which sees what the transaction made itself, and
    // that is `created`'s to say.
    let exists = !created.contains_key(&ns)
        && storage
            .collection_exists(&ctx.db_name, coll)
            .unwrap_or(false);
    let is_write = matches!(
        name,
        "insert" | "update" | "delete" | "findAndModify" | "findandmodify"
    );
    match name {
        "find" => {
            if doc.get("tailable").is_some_and(crate::util::truthy) {
                return Some(invalid_options(
                    "It is illegal to open a tailable cursor in a transaction",
                ));
            }
        }
        "create" => {
            if doc.contains_key("viewOn") {
                return Some(not_in_transaction(
                    "Cannot create a view in a multi-document transaction.",
                ));
            }
            if doc.contains_key("timeseries") {
                return Some(not_in_transaction(
                    "Cannot create a time-series collection in a multi-document transaction.",
                ));
            }
            if exists || created.contains_key(&ns) {
                return Some(CommandError::new(
                    48,
                    "NamespaceExists",
                    format!("Collection {ns} already exists."),
                ));
            }
        }
        "createIndexes" => {
            let have: HashSet<String> = storage
                .list_indexes(&ctx.db_name, coll)
                .unwrap_or_default()
                .iter()
                .filter_map(|ix| ix.get_str("name").ok().map(String::from))
                .collect();
            let all_exist = exists
                && doc.get_array("indexes").is_ok_and(|specs| {
                    specs.iter().all(|spec| {
                        spec.as_document()
                            .and_then(|s| s.get_str("name").ok())
                            .is_some_and(|n| have.contains(n))
                    })
                });
            if exists && !all_exist {
                return Some(not_in_transaction(format!(
                    "Cannot create new indexes on existing collection {ns} in a multi-document \
                     transaction."
                )));
            }
            if created.get(&ns) == Some(&true) {
                return Some(not_in_transaction(format!(
                    "Cannot create new indexes on non-empty collection {ns} in a multi-document \
                     transaction."
                )));
            }
        }
        _ => {}
    }
    // mongod writes a time-series collection's buckets in a transaction
    // (measured 8.2.12, 2026-12-29).
    if is_write
        && coll.starts_with("system.")
        && !coll.starts_with(crate::ts_buckets::BUCKETS_PREFIX)
    {
        return Some(CommandError::new(
            50791,
            "Location50791",
            format!("Cannot write to system collection {ns} within a transaction."),
        ));
    }
    if name == "insert" && exists {
        let options = storage
            .get_collection_options(&ctx.db_name, coll)
            .unwrap_or_default();
        if options.contains_key("timeseries") {
            return Some(not_in_transaction(format!(
                "time-series insert failed: {ns} :: caused by :: Cannot insert into a \
                 time-series collection in a multi-document transaction: {ns}"
            )));
        }
    }
    None
}

/// Run a statement inside its transaction, which `for_statement` resolved.
fn statement(
    name: &str,
    handler: Handler,
    doc: &Document,
    ctx: &mut CommandContext,
    env: &Envelope,
    registry: &TransactionRegistry,
    txn: &Arc<Mutex<Transaction>>,
) -> Document {
    let created = txn
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .created
        .clone();
    // What the catalog says before the statement runs: whether it may run
    // in this transaction, and the namespace it may bring into being.
    enum Before {
        Abort(Document),
        Finish(Document),
        Run(Option<String>),
    }
    let check = |ctx: &CommandContext| -> Before {
        if let Some(e) = running_refusal(name, doc, ctx, env, &created) {
            return Before::Abort(e.into_reply());
        }
        if let Some(reply) = crate::capped_write_in_txn(name, doc, ctx) {
            return Before::Abort(reply);
        }
        if let Some(reply) = crate::collection_uuid::refusal(name, doc, ctx) {
            return Before::Abort(reply);
        }
        if let Some(reply) = crate::views::refusal(name, doc, ctx) {
            return Before::Finish(reply);
        }
        let target = ctx.storage.as_ref().and_then(|storage| {
            let coll = doc.get_str(name).ok()?;
            let makes = matches!(
                name,
                "insert"
                    | "update"
                    | "findAndModify"
                    | "findandmodify"
                    | "create"
                    | "createIndexes"
            );
            let ns = format!("{}.{coll}", ctx.db_name);
            // Made by this transaction counts as made by it, as before the
            // checks read on its session.
            let exists = !created.contains_key(&ns)
                && storage
                    .collection_exists(&ctx.db_name, coll)
                    .unwrap_or(true);
            (makes && !exists).then_some(ns)
        });
        Before::Run(target)
    };
    // Once the transaction has begun, the checks read on its session, as
    // mongod reads everything a transaction's statement reads on the
    // transaction's recovery unit: under a stuck cache WiredTiger rolls back
    // only the oldest transaction's own session, and a check read beside it
    // waited in eviction for the transaction's whole lifetime.
    let before = {
        let mut t = txn.lock().unwrap_or_else(|e| e.into_inner());
        match (ctx.storage.clone(), t.handle.as_mut()) {
            (Some(storage), Some(handle)) => {
                let mut out = None;
                let checked = storage
                    .check_in_user_transaction(handle.as_mut(), &mut || out = Some(check(ctx)));
                drop(t);
                if let Err(e) = checked {
                    let mut reply = refused_after_statement(name, doc, None, e);
                    crate::finish_txn_statement(registry, txn, &mut reply);
                    return reply;
                }
                out.expect("the checks ran")
            }
            _ => {
                drop(t);
                check(ctx)
            }
        }
    };
    // A `createIndexes` that the transaction cannot run (a new index on a
    // collection that existed before it, or on one it has put documents in)
    // is refused by the command, with the statement's locks taken: the
    // refusal comes after the grants every statement counts (RM-355,
    // measured 8.2.11, 2026-12-11: 27 checks for the first statement of a
    // new client's transaction, as for one that runs).
    let mut refused_after_locks: Option<Document> = None;
    let target = match before {
        // An aggregate's refused stage too: its pipeline is parsed after
        // the statement's locks are taken (measured 8.2.11, 2026-12-11: 27
        // for `$unionWith`, `$collStats`, `$indexStats`, `$out` and
        // `$merge`, a first statement's with no planning check).
        Before::Abort(reply) if name == "createIndexes" || name == "aggregate" => {
            refused_after_locks = Some(reply);
            None
        }
        Before::Abort(reply) => {
            registry.abort_in_progress(txn);
            return reply;
        }
        Before::Finish(mut reply) => {
            crate::finish_txn_statement(registry, txn, &mut reply);
            return reply;
        }
        Before::Run(target) => target,
    };
    let Some(storage) = ctx.storage.clone() else {
        return crate::run_handler(handler, doc, ctx);
    };
    // The first error ends a transaction, so an unordered batch has nothing to
    // carry on to: mongod stops at the first failed statement either way.
    let ordered;
    let doc = if matches!(doc.get("ordered"), Some(Bson::Boolean(false))) {
        let mut copy = doc.clone();
        copy.insert("ordered", true);
        ordered = copy;
        &ordered
    } else {
        doc
    };
    // Create the WT transaction lazily at the first statement (the snapshot
    // pins here).
    {
        let mut t = txn.lock().unwrap_or_else(|e| e.into_inner());
        if t.handle.is_none() {
            match storage.begin_user_transaction() {
                Ok(h) => t.handle = Some(h),
                Err(e) => return crate::util::command_error(e).into_reply(),
            }
        }
    }
    // The transaction takes this statement's locks under its own owner and
    // keeps the collection intents to its end (RM-084): a concurrent
    // `drop` / `createIndexes` / `renameCollection` / `collMod` then waits
    // on it, and its deadline answers 50. `run_handler` skips its own
    // statement-scoped acquisition while the flag is set, so the statement
    // is counted once and its collection lock is not released early.
    // The transaction's guard is let go before the wait: held across it,
    // a second command on this session waits for it under the registry,
    // and every session's command then waits too.
    let owner = txn.lock().unwrap_or_else(|e| e.into_inner()).lock_owner;
    // The statement's execution ticket is returned at its end, the
    // transaction keeping its locks (mongod's stash), and taken again by
    // its next statement (RM-355).
    let mut _stash = None;
    if let (Some(lm), Some(owner)) = (ctx.locks.clone(), owner) {
        let mut chain = crate::lock_manager::statement_chain(doc, &ctx.db_name);
        // A `$planCacheStats` a transaction refuses is refused before its
        // pipeline names a collection to lock: the global lock alone is
        // taken (measured 8.2.11, 2026-12-11: 25 checks, two short of the
        // other refused stages' 27).
        if name == "aggregate"
            && doc.get_array("pipeline").is_ok_and(|p| {
                p.iter().any(|s| {
                    s.as_document()
                        .is_some_and(|d| d.contains_key("$planCacheStats"))
                })
            })
        {
            chain.retain(|(res, _)| matches!(res, crate::lock_manager::Resource::Global));
        }
        // A collection a transaction creates is invisible to everyone else
        // until it commits, and mongod 8.2.11 finds two transactions creating
        // one name at COMMIT (112 "Collection namespace ... is already in
        // use", for whichever commits second), not at a lock: a second
        // transaction may create, insert into or read the name meanwhile. So
        // the create holds the collection in IX, which still holds off a
        // concurrent drop's X (RM-084). This took X, and the second
        // transaction's statement timed out (24; RM-202).
        if matches!(
            doc.keys().next().map(String::as_str),
            Some("create" | "createIndexes")
        ) {
            for (res, mode) in chain.iter_mut() {
                if matches!(res, crate::lock_manager::Resource::Collection(_))
                    && *mode == crate::lock_manager::Mode::X
                {
                    *mode = crate::lock_manager::Mode::Ix;
                }
            }
        }
        // A transaction takes its intent locks exclusive, reads too:
        // mongod upgrades a multi-document transaction's IS to IX (measured
        // 8.2.11 2026-11-28, RM-357: a `find` in a transaction counts the
        // global, database and collection lock in `w`).
        for (_, mode) in chain.iter_mut() {
            if *mode == crate::lock_manager::Mode::Is {
                *mode = crate::lock_manager::Mode::Ix;
            }
        }
        // Each lock request of a transaction gives up after
        // `maxTransactionLockRequestTimeoutMillis` (mongod's 5 ms): a
        // transaction waiting on another's lock fails, transiently, rather
        // than waiting for it to end (mongod 8.2.11: 24 LockTimeout).
        let limit = ctx
            .server_params
            .as_ref()
            .and_then(|p| p.get("maxTransactionLockRequestTimeoutMillis"))
            .and_then(|v| v.as_i32())
            .unwrap_or(5);
        // The statement counts on from its transaction's earlier ones; the
        // first counts the transaction's own locks and ticket (RM-715).
        match txn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lock_stats
            .clone()
        {
            Some(stats) => {
                crate::lock_manager::resume_transaction_lock_stats(&stats);
                if crate::lock_manager::note_restored_statement().is_err() {
                    lm.release(owner);
                    let mut reply = CommandError::max_time_expired().into_reply();
                    registry.abort_in_progress(txn);
                    crate::finish_txn_statement(registry, txn, &mut reply);
                    return reply;
                }
            }
            None => {
                if crate::lock_manager::note_transaction_begun().is_err() {
                    lm.release(owner);
                    let mut reply = CommandError::max_time_expired().into_reply();
                    registry.abort_in_progress(txn);
                    crate::finish_txn_statement(registry, txn, &mut reply);
                    return reply;
                }
                // A first statement carrying `readConcern.afterClusterTime`
                // (a causally consistent session's, every one after the
                // session's first command) waits for the oplog writes
                // before its read time to be visible, in
                // `waitForReadConcern` and before the unstash: a
                // `GlobalLock` in IS, which on a transaction's operation
                // takes the barrier and the transition lock beside the
                // global lock, one execution admission, and one more check
                // of its own wait (`waitForAllEarlierOplogWritesToBeVisible`;
                // measured 8.2.11, 2026-12-11: 5 admissions where a
                // session's first command counts 4, and 4 more interrupt
                // checks: the three grants and the wait's).
                if doc
                    .get_document("readConcern")
                    .is_ok_and(|rc| rc.contains_key("afterClusterTime"))
                {
                    let extra = lm.statement_owner();
                    let taken = lm
                        .acquire(
                            extra,
                            &crate::lock_manager::Resource::MdtBarrier,
                            crate::lock_manager::Mode::Is,
                        )
                        .and_then(|()| {
                            lm.acquire(
                                extra,
                                &crate::lock_manager::Resource::ReplicationStateTransition,
                                crate::lock_manager::Mode::Ix,
                            )
                        })
                        .and_then(|()| {
                            lm.acquire(
                                extra,
                                &crate::lock_manager::Resource::Global,
                                crate::lock_manager::Mode::Is,
                            )
                        })
                        .and_then(|()| secantus_core::deadline::check_for_interrupt());
                    lm.release(extra);
                    if taken.is_err() {
                        let mut reply = CommandError::max_time_expired().into_reply();
                        lm.release(owner);
                        registry.abort_in_progress(txn);
                        crate::finish_txn_statement(registry, txn, &mut reply);
                        return reply;
                    }
                }
            }
        }
        let mut failed = None;
        for (res, mode) in &chain {
            // The ticket the global lock takes first is waited for as
            // mongod waits for it: not within the lock request's bound.
            if lm.take_global_ticket(owner, res, *mode).is_err() {
                failed = Some((res.clone(), *mode, false));
                break;
            }
            // A lock the transaction holds already is re-used, not taken
            // again (RM-715).
            if lm.holds_covering(owner, res, *mode) {
                continue;
            }
            let budget_left = secantus_core::deadline::remaining_ms();
            let bounded = limit >= 0 && budget_left.is_none_or(|left| left > f64::from(limit));
            let _lock_budget =
                bounded.then(|| secantus_core::deadline::arm(Some(i64::from(limit.max(1)))));
            if lm.acquire(owner, res, *mode).is_err() {
                failed = Some((res.clone(), *mode, bounded));
                break;
            }
        }
        if failed.is_none()
            && name == "findAndModify"
            && !doc.get_bool("remove").unwrap_or(false)
            && crate::lock_manager::note_nested_db_lock(&ctx.db_name).is_err()
        {
            failed = Some((
                crate::lock_manager::Resource::Global,
                crate::lock_manager::Mode::Ix,
                false,
            ));
        }
        match failed {
            None => {
                ctx.txn_locks = true;
                _stash = Some(crate::lock_manager::TicketStash::new(lm, owner));
            }
            Some((res, mode, bounded)) => {
                lm.release(owner);
                let mut reply = if let Some(e) = crate::lock_manager::take_ticket_error() {
                    e.into_reply()
                } else if bounded {
                    let conn = ctx.connection_id;
                    CommandError::new(
                        24,
                        "LockTimeout",
                        format!(
                            "Unable to acquire {} lock on '{}' within {limit}ms. opId: {conn}, op: \
                             conn{conn}, connId: {conn}.",
                            mode.name(),
                            res.described()
                        ),
                    )
                    .into_reply()
                } else {
                    CommandError::max_time_expired().into_reply()
                };
                registry.abort_in_progress(txn);
                crate::finish_txn_statement(registry, txn, &mut reply);
                return reply;
            }
        }
    }
    // A transaction may not write to a collection whose catalog entry (an
    // index, its options, the collection itself) changed after its snapshot
    // was taken: mongod 8.2.11 fails the write before it runs, whether or
    // not it would match anything (RM-320). Written past the change, the
    // document missed an index committed since.
    let changed = {
        let t = txn.lock().unwrap_or_else(|e| e.into_inner());
        if t.state != crate::transactions::TxnState::InProgress {
            let number = t.txn_number;
            drop(t);
            return ended_under_statement(registry, txn, number);
        }
        let handle = t.handle.as_ref().expect("handle created above").as_ref();
        txn_write_targets(name, doc, &ctx.db_name)
            .into_iter()
            .find(|(db, coll)| storage.catalog_changed_since_snapshot(handle, db, coll))
    };
    if let Some((db, coll)) = changed {
        let mut reply = CommandError::new(
            112,
            "WriteConflict",
            format!(
                "Caused by :: Unable to write to collection '{db}.{coll}' due to catalog \
                 changes; please retry the operation :: Please retry your operation or \
                 multi-document transaction."
            ),
        )
        .into_reply();
        crate::finish_txn_statement(registry, txn, &mut reply);
        return reply;
    }
    let mut result = if let Some(reply) = refused_after_locks {
        // The command was dispatched, and its check made, before it was
        // refused (`run_handler`'s, which this statement does not reach).
        match secantus_core::deadline::check_for_interrupt() {
            Ok(()) => reply,
            Err(e) => CommandError::from(e).into_reply(),
        }
    } else {
        let mut t = txn.lock().unwrap_or_else(|e| e.into_inner());
        if t.state != crate::transactions::TxnState::InProgress {
            let number = t.txn_number;
            drop(t);
            return ended_under_statement(registry, txn, number);
        }
        let locked = t.locked.clone();
        let handle = t.handle.as_mut().expect("handle created above").as_mut();
        // A cause left by an earlier statement is not this one's.
        let _ = storage.take_write_conflict_cause();
        let _txn_statement = crate::lock_manager::txn_statement();
        let mut ran: Option<Document> = None;
        crate::lock_manager::begin_held_collections(locked);
        let outcome = storage.run_in_user_transaction(handle, &mut || {
            let reply = crate::run_handler(handler, doc, ctx);
            ran = Some(reply.clone());
            reply
        });
        t.locked = crate::lock_manager::end_held_collections(
            doc.get_str(name)
                .ok()
                .map(|c| format!("{}.{c}", ctx.db_name)),
        );
        match outcome {
            Ok(r) => r,
            Err(e) => refused_after_statement(name, doc, ran, e),
        }
    };
    if ctx.txn_locks {
        txn.lock().unwrap_or_else(|e| e.into_inner()).lock_stats =
            Some(crate::lock_manager::operation_lock_stats());
    }
    let code = result.get_i32("code").unwrap_or(0);
    if crate::util::did_not_parse(&result) {
        // The command did not parse, so mongod never took it into the
        // transaction: one it would have started does not exist, and one
        // already open stays open.
        if env.start {
            if let Some(lsid) = &env.lsid {
                registry.forget_started(lsid, txn);
            }
        }
        return result;
    }
    if name == "insert" && code == 112 {
        // An insert conflicts on an index, and mongod names that index and
        // its table as the cause (`WiredTigerIdIndex::_insert: ...` for the
        // `_id` index), or nothing where the storage does not say (RM-087).
        let cause = storage.take_write_conflict_cause().unwrap_or_default();
        result.insert(
            "errmsg",
            format!(
                "Caused by :: {cause} :: Please retry your operation or multi-document \
                 transaction."
            ),
        );
    }
    crate::finish_txn_statement(registry, txn, &mut result);
    if let Some(ns) = target {
        if result.ok_number().unwrap_or(0.0) == 1.0 && !result.contains_key("writeErrors") {
            let wrote = match name {
                "insert" => crate::util::as_i64_field(&result, "n") > 0,
                "update" => result.contains_key("upserted"),
                "create" | "createIndexes" => false,
                _ => result
                    .get_document("lastErrorObject")
                    .is_ok_and(|l| l.contains_key("upserted")),
            };
            if wrote || matches!(name, "create" | "createIndexes") {
                let mut t = txn.lock().unwrap_or_else(|e| e.into_inner());
                let entry = t.created.entry(ns).or_insert(false);
                *entry = *entry || wrote;
            }
            // mongod reports the collection as made by this command even when
            // an earlier `create` of the same transaction made it.
            if name == "createIndexes" && result.contains_key("createdCollectionAutomatically") {
                result.insert("createdCollectionAutomatically", true);
            }
        }
    } else if matches!(
        name,
        "insert" | "update" | "findAndModify" | "findandmodify"
    ) {
        if let Ok(coll) = doc.get_str(name) {
            let ns = format!("{}.{coll}", ctx.db_name);
            let mut t = txn.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(non_empty) = t.created.get_mut(&ns) {
                *non_empty = true;
            }
        }
    }
    result
}

/// What a statement answers whose transaction ended while it waited for its
/// ticket or a lock: another command killed the session. The interrupt, when
/// that reached the statement too, and otherwise that there is no such
/// transaction any more.
fn ended_under_statement(
    registry: &crate::transactions::TransactionRegistry,
    txn: &std::sync::Arc<std::sync::Mutex<crate::transactions::Transaction>>,
    txn_number: i64,
) -> Document {
    let mut reply = if crate::ops::current_killed() {
        crate::ops::kill_error().into_reply()
    } else {
        crate::transactions::transaction_aborted(txn_number)
    };
    crate::finish_txn_statement(registry, txn, &mut reply);
    reply
}

/// The collections a write command in a transaction writes, `(db,
/// collection)`, in the order its statements reach them: a `bulkWrite`'s
/// by its ops (mongod 8.2.11 names the first op's namespace whose catalog
/// changed, not the first in `nsInfo`). Empty for any other command.
fn txn_write_targets(name: &str, doc: &Document, db_name: &str) -> Vec<(String, String)> {
    match name {
        "insert" | "update" | "delete" | "findAndModify" | "findandmodify" => doc
            .get_str(name)
            .map(|coll| vec![(db_name.to_string(), coll.to_string())])
            .unwrap_or_default(),
        "bulkWrite" => {
            let ns: Vec<&str> = doc
                .get_array("nsInfo")
                .map(|a| {
                    a.iter()
                        .map(|e| match e {
                            Bson::Document(d) => d.get_str("ns").unwrap_or(""),
                            _ => "",
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut out: Vec<(String, String)> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for op in doc.get_array("ops").map(Vec::as_slice).unwrap_or_default() {
                let Bson::Document(op) = op else { continue };
                let Some(idx) = ["insert", "update", "delete"]
                    .iter()
                    .find_map(|k| op.get(*k).and_then(crate::util::as_i64))
                else {
                    continue;
                };
                let Some((db, coll)) = usize::try_from(idx)
                    .ok()
                    .and_then(|i| ns.get(i))
                    .and_then(|n| n.split_once('.'))
                else {
                    continue;
                };
                if seen.insert((db, coll)) {
                    out.push((db.to_string(), coll.to_string()));
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

// ------------------------------------------------------------ retryable writes

fn ok(reply: &Document) -> bool {
    reply.ok_number().unwrap_or(0.0) == 1.0
}

/// The statement id of each of a write command's `count` statements:
/// `stmtIds`, or `stmtId` (default 0) counting up.
fn statement_ids(name: &str, doc: &Document, count: usize) -> Result<Vec<i32>, CommandError> {
    let first = match doc.get("stmtId") {
        None | Some(Bson::Null) => None,
        Some(Bson::Int32(n)) => Some(*n),
        Some(other) => return Err(wrong_type(&format!("{name}.stmtId"), other, "int")),
    };
    let listed = match doc.get("stmtIds") {
        None | Some(Bson::Null) => None,
        Some(Bson::Array(ids)) => Some(
            ids.iter()
                .map(|v| crate::util::as_i64(v).unwrap_or(0) as i32)
                .collect::<Vec<i32>>(),
        ),
        Some(other) => return Err(wrong_type(&format!("{name}.stmtIds"), other, "array")),
    };
    match (first, listed) {
        (Some(_), Some(_)) => Err(invalid_options(
            "May not specify both stmtId and stmtIds in write command.",
        )),
        (_, Some(ids)) if ids.len() != count => Err(CommandError::new(
            16,
            "InvalidLength",
            format!(
                "Number of statement ids must match the number of batch entries. Got {} \
                 statement ids but {count} operations.",
                ids.len()
            ),
        )),
        (_, Some(ids)) => Ok(ids),
        (first, None) => {
            let first = first.unwrap_or(0);
            Ok((0..count).map(|i| first.wrapping_add(i as i32)).collect())
        }
    }
}

fn indices_of(reply: &Document, field: &str) -> HashSet<usize> {
    reply
        .get_array(field)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| e.as_document()?.get("index").and_then(crate::util::as_i64))
                .map(|i| i as usize)
                .collect()
        })
        .unwrap_or_default()
}

/// Rewrite the `index` of each entry of `reply[field]` through `original`.
fn remap_indices(reply: &mut Document, field: &str, original: &[usize]) {
    if let Ok(entries) = reply.get_array_mut(field) {
        for entry in entries.iter_mut() {
            if let Bson::Document(d) = entry {
                if let Some(i) = d.get("index").and_then(crate::util::as_i64) {
                    if let Some(orig) = original.get(i as usize) {
                        d.insert("index", *orig as i32);
                    }
                }
            }
        }
    }
}

fn sort_by_index(reply: &mut Document, field: &str) {
    if let Ok(entries) = reply.get_array_mut(field) {
        entries.sort_by_key(|e| {
            e.as_document()
                .and_then(|d| d.get("index"))
                .and_then(crate::util::as_i64)
                .unwrap_or(0)
        });
    }
}

fn add_count(reply: &mut Document, field: &str, by: i32) {
    let now = crate::util::as_i64_field(reply, field) as i32;
    reply.insert(field, now + by);
}

fn push_entry(reply: &mut Document, field: &str, entry: Document) {
    match reply.get_array_mut(field) {
        Ok(entries) => entries.push(Bson::Document(entry)),
        Err(_) => {
            reply.insert(field, vec![Bson::Document(entry)]);
        }
    }
}

/// A retryable write to `local`, which mongod does not replicate and so
/// cannot retry: every statement that would write fails with 20
/// (`IllegalOperation`), and one that would not runs as it always does
/// (measured 8.2.11, 2026-10-15). An insert always writes; an update or a
/// delete writes when its filter matches, an upsert always. `None` when no
/// statement writes, and the command runs as usual.
fn unreplicated_retryable_write(
    name: &str,
    doc: &Document,
    ctx: &mut CommandContext,
) -> Option<Document> {
    let coll = doc.get_str(name).ok()?.to_string();
    let ns = format!("local.{coll}");
    let refused = format!("retryable writes is not supported for unreplicated ns: {ns}");
    let storage = ctx.storage.clone()?;
    let matches = |filter: Option<&Bson>| match filter {
        Some(Bson::Document(q)) => storage
            .count_matching("local", &coll, q)
            .is_ok_and(|n| n > 0),
        _ => false,
    };
    let ordered = doc.get_bool("ordered").unwrap_or(true);
    let (statements, verb) = match name {
        "insert" => (doc.get_array("documents").ok()?, None),
        "update" => (doc.get_array("updates").ok()?, Some("update")),
        "delete" => (doc.get_array("deletes").ok()?, Some("delete")),
        _ => {
            let writes = truthy_field(doc, "upsert") || matches(doc.get("query"));
            return writes.then(|| {
                CommandError::new(
                    20,
                    "IllegalOperation",
                    format!("Plan executor error during findAndModify :: caused by :: {refused}"),
                )
                .into_reply()
            });
        }
    };
    let message = match verb {
        Some(verb) => format!("Plan executor error during {verb} :: caused by :: {refused}"),
        None => refused,
    };
    let mut errors = Vec::new();
    for (index, statement) in statements.iter().enumerate() {
        let writes = match (verb, statement.as_document()) {
            (None, _) => true,
            (Some(_), Some(s)) => truthy_field(s, "upsert") || matches(s.get("q")),
            (Some(_), None) => false,
        };
        if writes {
            errors.push(Bson::Document(doc! {
                "index": index as i32,
                "code": 20_i32,
                "errmsg": message.clone(),
            }));
            if ordered {
                break;
            }
        }
    }
    if errors.is_empty() {
        return None;
    }
    let mut reply = doc! {"n": 0_i32, "writeErrors": errors};
    if name == "update" {
        reply.insert("nModified", 0_i32);
    }
    reply.insert("ok", 1.0);
    Some(reply)
}

fn truthy_field(doc: &Document, field: &str) -> bool {
    doc.get(field).is_some_and(crate::util::truthy)
}

fn retryable_write(
    name: &str,
    handler: Handler,
    doc: &Document,
    ctx: &mut CommandContext,
    registry: &TransactionRegistry,
    lsid: &[u8],
    txn_number: i64,
) -> Document {
    // The statement ids are part of the command: a malformed set is refused
    // before the session's number moves.
    let count = match name {
        // mongod drops a null from `documents` before it counts them
        // against `stmtIds` (RM-087, 8.2.11).
        "insert" => match (&ctx.raw_insert_documents, doc.get_array("documents")) {
            (Some(raw), _) => raw.len(),
            (None, Ok(docs)) => docs.iter().filter(|d| !matches!(d, Bson::Null)).count(),
            _ => 0,
        },
        "update" => doc.get_array("updates").map_or(0, Vec::len),
        "delete" => doc.get_array("deletes").map_or(0, Vec::len),
        "bulkWrite" => doc.get_array("ops").map_or(0, Vec::len),
        _ => 1,
    };
    let ids = match statement_ids(name, doc, count) {
        Ok(ids) => ids,
        // mongod parses the command before the session sees it: what its
        // parse refuses, in the order it checks, comes first (RM-087).
        Err(e) => {
            let parsed = match name {
                "insert" | "update" | "delete" => {
                    crate::crud::write_parse_problem(name, doc, ctx.raw_insert_documents.as_deref())
                }
                _ => None,
            };
            return parsed.unwrap_or(e).into_reply();
        }
    };
    let session = logical_session_id(lsid);
    // The first time the session catalog checks the session out, its
    // participant reads the session's history (`refreshFromStorageIfNeeded`).
    let first = registry.first_checkout(lsid);
    // The transaction number of the session's row, when it has one.
    let mut row_txn: Option<i64> = None;
    if !registry.knows(lsid) {
        if let Some(s) = ctx.storage.as_ref() {
            match retryable_history(s.as_ref(), &session) {
                Ok(Some((active, applied))) => {
                    row_txn = Some(active);
                    registry.restore_retryable(lsid, active, applied)
                }
                Ok(None) => {}
                Err(e) => return e.into_reply(),
            }
        }
    }
    // mongod checks the session out before the write runs, waiting until
    // no other operation has it (`SessionCatalog::_checkOutSessionInner`):
    // a check before it waits (RM-360).
    if let Err(e) = secantus_core::deadline::check_for_interrupt() {
        return crate::CommandError::from(e).into_reply();
    }
    if first && ctx.replica_set_name.is_some() {
        if let Err(e) = refresh_session_reads(ctx, &session, row_txn, false) {
            registry.refresh_failed(lsid);
            return e.into_reply();
        }
    }
    let done = match registry.begin_retryable(lsid, txn_number) {
        Ok(done) => done,
        Err(reply) => return reply,
    };
    crate::lock_manager::retryable_write_transition_lock(ctx.locks.as_ref());
    // The write's locks are held until its session's row is kept.
    let held = crate::lock_manager::hold_to_end();
    // A retryable write names its session and statements in its oplog
    // entries, as mongod's do (RM-224); a `bulkWrite` names each op's
    // statement as it runs it (`bulkwrite::bulk_write`).
    let fam = matches!(name, "findAndModify" | "findandmodify");
    if let (Some(s), Ok(bytes)) = (ctx.storage.as_ref(), crate::bsondoc::to_vec(&session)) {
        s.set_statement_position(None);
        s.set_retryable_session(Some((bytes, txn_number, ids.clone())));
        s.take_last_retryable_ts();
        if fam {
            // A `findAndModify` is one statement, and names the image a
            // retry of it returns.
            s.set_statement_position(Some(0));
            s.set_retry_image(Some(doc.get("new").is_some_and(crate::util::truthy)));
        }
    }
    // The write and its session's row (and a `findAndModify`'s image) are
    // one operation: the row commits at the timestamp of the write's entry,
    // as mongod writes it in the write's unit of work (RM-746).
    let _op = ctx.storage.as_ref().and_then(|s| s.op_scope());
    // An `insert` keeps it itself only as it writes a time-series
    // collection's buckets.
    let per_statement = matches!(name, "insert" | "update" | "delete");
    if per_statement {
        STATEMENT_ROW.with(|r| {
            *r.borrow_mut() = Some(StatementRow {
                session: session.clone(),
                txn_number,
                kept: None,
                error: None,
            })
        });
    }
    let (mut reply, records) = match name {
        "insert" => retry_insert(handler, doc, ctx, &ids, &done),
        "update" | "delete" => retry_batch(name, handler, doc, ctx, &ids, &done),
        "findAndModify" | "findandmodify" => {
            retry_find_and_modify(handler, doc, ctx, &ids, &done, (&session, txn_number))
        }
        "bulkWrite" => {
            crate::bulkwrite::with_retry(&ids, &done, || crate::run_handler(handler, doc, ctx))
        }
        _ => (crate::run_handler(handler, doc, ctx), Vec::new()),
    };
    let statement_row = if per_statement {
        STATEMENT_ROW.with(|r| r.borrow_mut().take())
    } else {
        None
    };
    if let Some(s) = ctx.storage.as_ref() {
        s.set_retryable_session(None);
        s.set_statement_position(None);
        s.set_insert_positions(None);
        s.set_retry_image(None);
        // An update's or delete's statements kept the row as they ended.
        let (kept, row_error) = statement_row.map_or((None, None), |r| (r.kept, r.error));
        if let Some(e) = row_error {
            reply = e.into_reply();
        }
        // The time of the last entry this write logged, if it logged any.
        if let Some(ts) = s.take_last_retryable_ts() {
            pin_operation_time(&mut reply, ctx.replica_set_name.is_some(), s.as_ref());
            let kept = if fam {
                keep_retry_image(
                    s.as_ref(),
                    doc,
                    &reply,
                    (&held, session.clone()),
                    txn_number,
                    ts,
                )
            } else {
                Ok(())
            };
            let kept = kept.and_then(|()| {
                held.write_round("config", "transactions")
                    .map_err(|_| CommandError::max_time_expired())?;
                record_session_transaction(s.as_ref(), session, txn_number, ts, None)
            });
            if kept.is_ok() {
                crate::run_counts::wrote_transaction_row();
            }
            if let Err(e) = kept {
                reply = e.into_reply();
            }
        } else if kept.is_some() {
            pin_operation_time(&mut reply, ctx.replica_set_name.is_some(), s.as_ref());
        }
    }
    drop(held);
    registry.record_statements(lsid, txn_number, records);
    reply
}

/// The reads mongod's `TransactionParticipant::refreshFromStorageIfNeeded`
/// makes the first time a session is checked out, which the command that
/// checked it out counts in its line (measured 8.2.11, 2026-12-10; r8.2.11
/// `transaction_participant.cpp`):
///
/// - `fetchActiveTransactionHistory` takes the global lock in IS and finds
///   the session's row of `config.transactions` by `_id` -- two global IS
///   grants of its operation, the second the lock-free read's, under one
///   execution ticket;
/// - `fetchHighestTxnNumberWithInternalSessions` runs a `find` of the
///   sessions' child sessions through a `DBDirectClient`, hinted at the
///   `parent_lsid` index: admitted again at ingress, exempt, taking the
///   transition lock in IX and the global lock in IS under a ticket of its
///   own, and logged as a `Slow query` line of its own, which counts the
///   storage statistics read of its own (a global IS, and a ticket).
///
/// What the line then prints: one transition lock and four global IS more,
/// three execution admissions and one exempt ingress admission more, and
/// eight interrupt checks more than a later write of the session.
///
/// A TRANSACTION's first statement reads the same history (`in_txn`), and
/// there every `Lock::GlobalLock` of the opCtx takes the
/// `MultiDocumentTransactionsBarrier` and the replication state transition
/// lock beside the global lock, in IX, and the collections are read with
/// database and collection locks, not lock-free (`d_concurrency.cpp`,
/// `GlobalLock::GlobalLock`; measured 8.2.11, 2026-12-11: the nested
/// `find`'s line counts barrier `w` 3, transition `w` 4, global `w` 3,
/// database `w` 2 and collection `w` 2, a read-only transaction's too).
/// The history's read is one `GlobalLock` and one collection acquisition
/// (which nests a `GlobalLock`), the nested `find` the command's transition
/// lock and one more of each.
fn refresh_session_reads(
    ctx: &mut CommandContext,
    session: &Document,
    row_txn: Option<i64>,
    in_txn: bool,
) -> Result<(), CommandError> {
    use crate::lock_manager::{Mode, Resource};
    let Some(lm) = ctx.locks.clone() else {
        return Ok(());
    };
    let _flow = crate::lock_manager::keep_flow_control();
    let grant = |owner, resource: Resource, mode| {
        lm.acquire(owner, &resource, mode).map_err(|e| {
            crate::lock_manager::take_ticket_error().unwrap_or_else(|| CommandError::from(e))
        })
    };
    // A `GlobalLock` of a transaction's opCtx, and what a read under it
    // takes of the collection.
    let global_lock = |owner| -> Result<(), CommandError> {
        grant(owner, Resource::MdtBarrier, Mode::Ix)?;
        grant(owner, Resource::ReplicationStateTransition, Mode::Ix)?;
        grant(owner, Resource::Global, Mode::Ix)
    };
    let collection_locks = |owner| -> Result<(), CommandError> {
        grant(owner, Resource::Database("config".to_string()), Mode::Ix)?;
        grant(
            owner,
            Resource::Collection("config.transactions".to_string()),
            Mode::Ix,
        )
    };
    // The history's own read.
    let owner = lm.statement_owner();
    let mut first = if in_txn {
        global_lock(owner)
            .and_then(|()| global_lock(owner))
            .and_then(|()| collection_locks(owner))
    } else {
        grant(owner, Resource::Global, Mode::Is)
            .and_then(|()| grant(owner, Resource::Global, Mode::Is))
    };
    // A row found is read through one more global IS (measured 8.2.11,
    // 2026-12-10: the first nested line counts 4, not 3). On a
    // transaction's operation it is read through the oplog: one more
    // `GlobalLock`, the `local` database and the oplog (measured 8.2.11,
    // 2026-12-11: the first nested line counts barrier, transition, global
    // and database `w` one more, and `oplog: {w: 1}`).
    if row_txn.is_some() {
        first = first.and_then(|()| {
            if in_txn {
                global_lock(owner)
                    .and_then(|()| grant(owner, Resource::Database("local".to_string()), Mode::Ix))
                    .and_then(|()| grant(owner, Resource::Oplog, Mode::Ix))
                    // The read of the row's oplog entry plans a query, which
                    // checks as every plan does.
                    .and_then(|()| {
                        secantus_core::deadline::check_for_interrupt().map_err(CommandError::from)
                    })
            } else {
                grant(owner, Resource::Global, Mode::Is)
            }
        });
    }
    lm.release(owner);
    first?;
    // The nested `find`.
    if let Some(params) = ctx.server_params.clone() {
        let _ = params
            .ingress_admission()
            .admit(&ctx.ingress_admission, false, &mut || Ok(()));
    }
    let started = std::time::Instant::now();
    // The nested command is checked for interrupt before it runs, as every
    // command is (`ExecCommandDatabase::_initiateCommand`).
    secantus_core::deadline::check_for_interrupt().map_err(CommandError::from)?;
    let owner = lm.statement_owner();
    let taken = grant(owner, Resource::ReplicationStateTransition, Mode::Ix).and_then(|()| {
        if in_txn {
            global_lock(owner).and_then(|()| collection_locks(owner))
        } else {
            grant(owner, Resource::Global, Mode::Is)
        }
    });
    lm.release(owner);
    taken?;
    {
        let _in_txn = crate::lock_manager::nested_in_txn(in_txn);
        nested_session_find(ctx, session, None, started);
    }
    // A session holding a retryable write (its row has no state) refreshes
    // the participants of the write's internal transactions too
    // (`_refreshActiveTransactionParticipantsFromStorageIfNeeded`): a second
    // `find`, of the children from the active transaction number on, which
    // the transition lock of its operation is not taken for again and
    // which counts its checks (measured 8.2.11, 2026-12-10: the write's
    // line counts 3 global IS, 1 ingress and 2 execution admissions and 8
    // interrupt checks more).
    if let Some(active) = row_txn {
        if let Some(params) = ctx.server_params.clone() {
            let _ = params
                .ingress_admission()
                .admit(&ctx.ingress_admission, false, &mut || Ok(()));
        }
        let started = std::time::Instant::now();
        let owner = lm.statement_owner();
        let taken = if in_txn {
            // The command's start, then the locks of a read on a
            // transaction's operation (its transition lock one of them, as
            // the find of a session without an operation of its own takes
            // it), and the check of its read of the history.
            secantus_core::deadline::check_for_interrupt().map_err(CommandError::from)?;
            secantus_core::deadline::check_for_interrupt().map_err(CommandError::from)?;
            global_lock(owner).and_then(|()| collection_locks(owner))
        } else {
            // The command's start, and the checks of the transition lock the
            // find takes (it counts no grant) and of its read of the history.
            for _ in 0..3 {
                secantus_core::deadline::check_for_interrupt().map_err(CommandError::from)?;
            }
            grant(owner, Resource::Global, Mode::Is)
        };
        lm.release(owner);
        taken?;
        let _in_txn = crate::lock_manager::nested_in_txn(in_txn);
        nested_session_find(ctx, session, Some(active), started);
    }
    Ok(())
}

/// The line of the `find` [`refresh_session_reads`] logs: a read of
/// `config.transactions` of its own, by the `parentLsid` the session names,
/// whose counts are the operation's so far.
fn nested_session_find(
    ctx: &CommandContext,
    session: &Document,
    from_txn: Option<i64>,
    started: std::time::Instant,
) {
    let request = match from_txn {
        None => doc! {
            "find": "transactions",
            "filter": {"parentLsid": session.clone()},
            "projection": {"_id": 1},
            "sort": {"_id.txnNumber": -1},
            "hint": {"$hint": "parent_lsid"},
            "limit": 1_i64,
            "readConcern": {},
            "$db": "config",
        },
        Some(txn) => doc! {
            "find": "transactions",
            "filter": {
                "parentLsid": session.clone(),
                "_id.txnNumber": {"$gte": txn},
            },
            "projection": {"_id": 1},
            "hint": {"$hint": "parent_lsid"},
            "readConcern": {},
            "$db": "config",
        },
    };
    let _slow = crate::slowop::enter(ctx);
    let mut nested = ctx.clone();
    nested.db_name = "config".to_string();
    nested.exec_stats = None;
    nested.op_counts = None;
    nested.pending_batch = None;
    nested.op_locks = Some(crate::lock_manager::operation_locks(false));
    // It counts as the read it is: `opcounters.query`, and `top`'s query and
    // read lock of the collection.
    if let Some(stats) = &ctx.top_stats {
        stats.count_op(&request);
    }
    let running = crate::topstats::enter(ctx.top_stats.as_ref(), "find");
    let access = crate::topstats::command("find", &request, "config", ctx.storage.as_deref());
    let planning = crate::explain::planning_scope();
    let mut reply = match crate::find::find(&request, &mut nested) {
        Ok(reply) => reply,
        Err(e) => e.into_reply(),
    };
    drop(access);
    drop(running);
    nested.planning_micros = planning.micros();
    crate::attach_cluster_time_gossip(&request, &mut reply, &nested);
    // Reading what the line says of the read plans it, which checks for
    // interrupt, whether or not the line is written.
    let mut read = crate::slowop::read_attributes(&request, &reply, &nested);
    // The nested command is no client's: no query shape, no read concern.
    for key in ["queryShapeHash", "readConcern", "queues"] {
        read.remove(key);
    }
    let worked = started.elapsed();
    let attr = crate::slowop::attributes(&request, &reply, read, "config", worked, worked);
    crate::slowop::statement("COMMAND", attr, worked);
    // The write's own planning is checked as its own: the nested read's was
    // the read's.
    crate::explain::begin_operation();
}

/// What a session's last retryable write did, read from what the server
/// keeps of it in storage, for a session it holds nothing for in memory: a
/// server that restarted, or one that forgot an idle session the logical
/// session reaper has not yet removed. mongod's
/// `TransactionParticipant::refreshFromStorageIfNeeded` does the same: the
/// session's `config.transactions` row names its transaction number and last
/// write, the oplog entries of that number name the statements that ran, and
/// a `findAndModify`'s image is in `config.image_collection`. `None` when
/// the row is missing or is a transaction's.
fn retryable_history(
    storage: &dyn crate::Storage,
    session: &Document,
) -> Result<Option<(i64, transactions::Applied)>, CommandError> {
    let first = |db: &str, coll: &str| -> Result<Option<Document>, CommandError> {
        let rows = storage
            .find(db, coll, &doc! {"_id": session.clone()}, None, None)
            .map_err(crate::util::command_error)?;
        Ok(rows
            .first()
            .and_then(|b| secantus_core::bsondoc::from_bytes(b).ok()))
    };
    let Some(row) = first("config", "transactions")? else {
        return Ok(None);
    };
    if row.contains_key("state") {
        return Ok(None);
    }
    let Some(txn_number) = row.get("txnNum").and_then(crate::util::as_i64) else {
        return Ok(None);
    };
    let entries = storage
        .find(
            "local",
            "oplog.rs",
            &doc! {"lsid": session.clone(), "txnNumber": txn_number},
            None,
            None,
        )
        .map_err(crate::util::command_error)?;
    let image = first("config", "image_collection")?.filter(|image| {
        image.get("txnNum").and_then(crate::util::as_i64) == Some(txn_number)
            && !image.get("invalidated").is_some_and(crate::util::truthy)
    });
    let mut records = Vec::new();
    for bytes in entries {
        let Ok(entry) = secantus_core::bsondoc::from_bytes(&bytes) else {
            continue;
        };
        // An insert group is one `applyOps` entry, each insert naming its
        // own statement.
        let ops = match entry
            .get_document("o")
            .ok()
            .and_then(|o| o.get_array("applyOps").ok())
        {
            Some(ops) if entry.get_str("op") == Ok("c") => ops
                .iter()
                .filter_map(|op| op.as_document().cloned())
                .collect(),
            _ => vec![entry],
        };
        for op in ops {
            // A time-series bucket's entry names every statement whose
            // measurement it took in.
            let mut named = match op.get("stmtId") {
                Some(Bson::Array(ids)) => ids.iter().filter_map(crate::util::as_i64).collect(),
                Some(id) => Vec::from_iter(crate::util::as_i64(id)),
                None => Vec::new(),
            };
            let Some(stmt_id) = named.pop() else {
                continue;
            };
            let bucketed = |id: i64| (id as i32, StmtRecord::Insert { id: None });
            records.extend(named.into_iter().map(bucketed));
            let record = match (op.get_str("op").unwrap_or(""), &image) {
                (kind @ ("u" | "d"), Some(image)) if op.contains_key("needsRetryImage") => {
                    let remove = kind == "d";
                    let last_error = if remove {
                        doc! {"n": 1}
                    } else {
                        doc! {"n": 1, "updatedExisting": true}
                    };
                    StmtRecord::FindAndModify {
                        reply: doc! {
                            "lastErrorObject": last_error,
                            "value": image.get("image").cloned().unwrap_or(Bson::Null),
                            "ok": 1.0,
                        },
                        remove,
                        new: image.get_str("imageKind") == Ok("postImage"),
                    }
                }
                ("i", _) => StmtRecord::Insert {
                    id: op
                        .get_document("o")
                        .ok()
                        .and_then(|o| o.get("_id").cloned()),
                },
                ("u", _) => StmtRecord::Update { upserted: None },
                ("d", _) => StmtRecord::Delete,
                _ => continue,
            };
            records.push((stmt_id as i32, record));
        }
    }
    Ok(Some((
        txn_number,
        transactions::Applied::from_records(records),
    )))
}

/// Pin a reply's `operationTime` to the cluster time now, before the
/// command keeps what mongod keeps beside the oplog (a session's row, a
/// retry image): those writes log nothing, but committing them moves the
/// clock on, and a client that starts a change stream at the
/// `operationTime` would miss the command's own write (mongod 8.2.11
/// answers the time of that write). A member of a replica set only: a
/// standalone sends no `operationTime`.
pub(crate) fn pin_operation_time(reply: &mut Document, member: bool, storage: &dyn crate::Storage) {
    if member && !reply.contains_key("operationTime") {
        reply.insert("operationTime", storage.peek_cluster_time());
    }
}

/// The logical session mongod records a session's writes under, from its
/// key: the id the client sent and the SHA-256 of `user@db` (of the empty
/// string for no user, mongod 8.2.11).
pub(crate) fn logical_session_id(key: &[u8]) -> Document {
    let (id, uid) = key_parts(key);
    crate::ops::lsid_document(&id, &uid)
}

/// A retryable `update` or `delete` on this thread: the session whose row
/// each statement keeps as it ends.
struct StatementRow {
    session: Document,
    txn_number: i64,
    /// The time of the last entry a statement kept the row for.
    kept: Option<bson::Timestamp>,
    /// The first error keeping the row raised; the statements after it keep
    /// none.
    error: Option<CommandError>,
}

thread_local! {
    static STATEMENT_ROW: std::cell::RefCell<Option<StatementRow>> =
        const { std::cell::RefCell::new(None) };
}

/// Whether the running `update` or `delete` is a retryable write's, one
/// that keeps its session's row per statement.
pub(crate) fn in_retryable_statement() -> bool {
    STATEMENT_ROW.with(|r| r.borrow().is_some())
}

/// The running statement of a retryable `update` or `delete` ends: when it
/// logged an entry, keep its session's row now, under the statement's own
/// locks and before its line, as mongod 8.2.11's `performUpdates` /
/// `performDeletes` do per statement (`onWriteOpCompletedOnPrimary`;
/// measured 2026-11-07, RM-357). Nothing outside such a write.
pub(crate) fn keep_statement_row(storage: &dyn crate::Storage) {
    keep_row(storage, true);
}

/// [`keep_statement_row`] for a bucket a retryable insert wrote. mongod
/// writes the command's buckets, and the row, at once: they count as one
/// write of the row.
pub(crate) fn keep_bucket_row(storage: &dyn crate::Storage) {
    keep_row(storage, false);
}

fn keep_row(storage: &dyn crate::Storage, each_counts: bool) {
    STATEMENT_ROW.with(|r| {
        let mut r = r.borrow_mut();
        let Some(row) = r.as_mut().filter(|row| row.error.is_none()) else {
            return;
        };
        let Some(ts) = storage.take_last_retryable_ts() else {
            return;
        };
        let counts = each_counts || row.kept.is_none();
        row.kept = Some(ts);
        let kept = crate::lock_manager::held_write_round("config", "transactions")
            .map_err(|_| CommandError::max_time_expired())
            .and_then(|()| {
                record_session_transaction(storage, row.session.clone(), row.txn_number, ts, None)
            });
        if counts && kept.is_ok() {
            crate::run_counts::wrote_transaction_row();
        }
        if let Err(e) = kept {
            row.error = Some(e);
        }
    });
}

/// Keep the session's row in `config.transactions`, as mongod 8.2.11 keeps
/// it once a retryable write or a transaction of the session has logged a
/// write: `{_id: lsid, txnNum, lastWriteOpTime: {ts, t}, lastWriteDate}`,
/// and `state: "committed"` for a transaction. The row is written without
/// an oplog entry (mongod derives it from the entries), and is what the
/// logical session reaper deletes once the session has expired
/// (`logical_sessions::reap`). A write that logged nothing leaves the row as
/// it was.
pub(crate) fn record_session_transaction(
    storage: &dyn crate::Storage,
    lsid: Document,
    txn_number: i64,
    ts: bson::Timestamp,
    state: Option<&str>,
) -> Result<(), CommandError> {
    let mut row = doc! {
        "_id": lsid.clone(),
        "txnNum": txn_number,
        "lastWriteOpTime": {"ts": ts, "t": storage.current_term()},
        "lastWriteDate": bson::DateTime::now(),
    };
    if let Some(state) = state {
        row.insert("state", state);
    }
    let _unreplicated = storage.unreplicated();
    storage
        .update_matching(
            "config",
            "transactions",
            &doc! {"_id": lsid},
            &row,
            false,
            true,
        )
        .map_err(crate::util::command_error)?;
    Ok(())
}

/// Keep a retryable `findAndModify`'s image where mongod 8.2.11 keeps it:
/// one document per session in `config.image_collection` (`{_id: lsid,
/// txnNum, ts, imageKind, image, invalidated}`), written without an oplog
/// entry, the image being the document the command returned. An upsert that
/// inserted keeps none.
fn keep_retry_image(
    storage: &dyn crate::Storage,
    doc: &Document,
    reply: &Document,
    (held, lsid): (&crate::lock_manager::HeldToEnd, Document),
    txn_number: i64,
    ts: bson::Timestamp,
) -> Result<(), CommandError> {
    if !ok(reply) {
        return Ok(());
    }
    let upserted = reply
        .get_document("lastErrorObject")
        .is_ok_and(|l| l.contains_key("upserted"));
    let Some(Bson::Document(image)) = reply.get("value") else {
        return Ok(());
    };
    if upserted {
        return Ok(());
    }
    let remove = doc.get("remove").is_some_and(crate::util::truthy);
    let post = !remove && doc.get("new").is_some_and(crate::util::truthy);
    let row = doc! {
        "_id": lsid.clone(),
        "txnNum": txn_number,
        "ts": ts,
        "imageKind": if post { "postImage" } else { "preImage" },
        "image": image.clone(),
        "invalidated": false,
    };
    // mongod writes the image in the command's own unit of work, so a
    // failure to keep it fails the command; it logs no entry for it. It
    // takes the image collection under the command's locks (RM-357).
    held.image_round()
        .map_err(|_| CommandError::max_time_expired())?;
    // The write is an update plan of its own, interrupt-only, with one
    // `work()` call (`writeToImageCollection`): one ping of its tracker.
    secantus_core::deadline::interrupt_only_pings(1)
        .map_err(|_| CommandError::max_time_expired())?;
    let _unreplicated = storage.unreplicated();
    storage
        .update_matching(
            "config",
            "image_collection",
            &doc! {"_id": lsid},
            &row,
            false,
            true,
        )
        .map_err(crate::util::command_error)?;
    Ok(())
}

type Ran = (Document, Vec<(i32, StmtRecord)>);

fn with_retried(mut reply: Document, retried: Vec<i32>) -> Document {
    if !retried.is_empty() {
        reply.insert("retriedStmtIds", retried);
    }
    reply
}

fn retry_insert(
    handler: Handler,
    doc: &Document,
    ctx: &mut CommandContext,
    ids: &[i32],
    done: &transactions::Applied,
) -> Ran {
    let fresh: Vec<usize> = (0..ids.len()).filter(|i| !done.contains(ids[*i])).collect();
    let retried: Vec<i32> = ids
        .iter()
        .copied()
        .filter(|id| done.contains(*id))
        .collect();
    // The documents of a driver's insert arrive as a document sequence the
    // handler consumes, so their `_id`s are read before it runs.
    let sequence_ids: Option<Vec<Option<Bson>>> = ctx.raw_insert_documents.as_ref().map(|docs| {
        docs.iter()
            .map(|bytes| {
                bson::RawDocument::from_bytes(bytes)
                    .ok()?
                    .get("_id")
                    .ok()??
                    .to_raw_bson()
                    .try_into()
                    .ok()
            })
            .collect()
    });
    let id_of = |index: usize| -> Option<Bson> {
        if let Some(ids) = &sequence_ids {
            return ids.get(index).cloned().flatten();
        }
        doc.get_array("documents")
            .ok()?
            .get(index)?
            .as_document()?
            .get("_id")
            .cloned()
    };
    let mut reply = if retried.is_empty() {
        crate::run_handler(handler, doc, ctx)
    } else if fresh.is_empty() {
        ctx.raw_insert_documents = None;
        doc! { "n": 0_i32, "ok": 1.0 }
    } else {
        let mut reduced = doc.clone();
        if let Some(raw) = ctx.raw_insert_documents.take() {
            ctx.raw_insert_documents = Some(fresh.iter().map(|i| raw[*i].clone()).collect());
        } else if let Ok(docs) = doc.get_array("documents") {
            reduced.insert(
                "documents",
                fresh
                    .iter()
                    .map(|i| docs[*i].clone())
                    .collect::<Vec<Bson>>(),
            );
        }
        reduced.remove("stmtIds");
        reduced.remove("stmtId");
        if let Some(s) = ctx.storage.as_ref() {
            s.remap_retryable_statements(fresh.iter().map(|i| ids[*i]).collect());
        }
        crate::run_handler(handler, &reduced, ctx)
    };
    if !ok(&reply) {
        return (reply, Vec::new());
    }
    // Which of the fresh statements were applied: in an ordered batch those
    // before the first failure, otherwise every one that did not fail.
    let failed = indices_of(&reply, "writeErrors");
    let ordered = !matches!(doc.get("ordered"), Some(Bson::Boolean(false)));
    let stop = failed.iter().min().copied();
    let records: Vec<(i32, StmtRecord)> = fresh
        .iter()
        .enumerate()
        .filter(|(position, _)| match (ordered, stop) {
            (true, Some(stop)) => *position < stop,
            _ => !failed.contains(position),
        })
        .map(|(_, index)| (ids[*index], StmtRecord::Insert { id: id_of(*index) }))
        .collect();
    if !retried.is_empty() {
        remap_indices(&mut reply, "writeErrors", &fresh);
        add_count(&mut reply, "n", retried.len() as i32);
    }
    // mongod's reply to a time-series insert does not name the statements
    // it had run before (measured 8.2.11, 2026-12-31).
    let time_series = ctx.storage.as_ref().zip(doc.get_str("insert").ok());
    if time_series.is_some_and(|(s, coll)| {
        crate::ts_store::layout_of(s.as_ref(), &ctx.db_name, coll).is_some()
    }) {
        if let (Some(stats), false) = (&ctx.top_stats, retried.is_empty()) {
            stats.status.retried_statements(retried.len() as i64);
        }
        return (reply, records);
    }
    (with_retried(reply, retried), records)
}

fn retry_batch(
    name: &str,
    handler: Handler,
    doc: &Document,
    ctx: &mut CommandContext,
    ids: &[i32],
    done: &transactions::Applied,
) -> Ran {
    let key = if name == "update" {
        "updates"
    } else {
        "deletes"
    };
    let Ok(statements) = doc.get_array(key) else {
        return (crate::run_handler(handler, doc, ctx), Vec::new());
    };
    let ordered = !matches!(doc.get("ordered"), Some(Bson::Boolean(false)));
    // A statement that may touch many documents cannot be retried safely, and
    // mongod refuses it where it stands in the batch.
    let many = |statement: &Bson| -> bool {
        let Some(s) = statement.as_document() else {
            return false;
        };
        if name == "update" {
            s.get("multi").is_some_and(crate::util::truthy)
        } else {
            s.get("limit").and_then(crate::util::as_i64) == Some(0)
        }
    };
    let mut fresh: Vec<usize> = Vec::new();
    let mut retried: Vec<usize> = Vec::new();
    let mut refused: Vec<usize> = Vec::new();
    for (index, statement) in statements.iter().enumerate() {
        if done.contains(ids[index]) {
            retried.push(index);
        } else if many(statement) {
            refused.push(index);
            if ordered {
                break;
            }
        } else {
            fresh.push(index);
        }
    }
    let direct = fresh.len() == statements.len();
    let (mut reply, noted) = transactions::collect_statements(|| {
        if direct {
            crate::run_handler(handler, doc, ctx)
        } else if fresh.is_empty() {
            let mut empty = doc! { "n": 0_i32 };
            if name == "update" {
                empty.insert("nModified", 0_i32);
            }
            empty.insert("ok", 1.0);
            empty
        } else {
            let mut reduced = doc.clone();
            reduced.insert(
                key,
                fresh
                    .iter()
                    .map(|i| statements[*i].clone())
                    .collect::<Vec<Bson>>(),
            );
            reduced.remove("stmtIds");
            reduced.remove("stmtId");
            if let Some(s) = ctx.storage.as_ref() {
                s.remap_retryable_statements(fresh.iter().map(|i| ids[*i]).collect());
            }
            crate::run_handler(handler, &reduced, ctx)
        }
    });
    // The statements that wrote are kept whatever the command answered: a
    // batch that fails part-way (an interrupt between two statements, a
    // spent `maxTimeMS`) leaves the statements before it committed, and a
    // retry must answer for them, not run them again.
    let records: Vec<(i32, StmtRecord)> = noted
        .into_iter()
        .filter_map(|(position, record)| Some((ids[*fresh.get(position)?], record)))
        .collect();
    if !ok(&reply) {
        return (reply, records);
    }
    if direct {
        return (reply, records);
    }
    remap_indices(&mut reply, "writeErrors", &fresh);
    remap_indices(&mut reply, "upserted", &fresh);
    let stopped = ordered && reply.contains_key("writeErrors");
    if !stopped {
        for index in refused {
            let what = if name == "update" {
                "multi=true"
            } else {
                "limit=0"
            };
            push_entry(
                &mut reply,
                "writeErrors",
                doc! {
                    "index": index as i32,
                    "code": 72_i32,
                    "errmsg": format!("Cannot use (or request) retryable writes with {what}"),
                },
            );
        }
    }
    for index in &retried {
        add_count(&mut reply, "n", 1);
        if name != "update" {
            continue;
        }
        // What an update answers for a statement already applied depends on
        // what that statement was: an insert reads as an upsert.
        let upserted = match done.get(ids[*index]) {
            Some(StmtRecord::Insert { id }) => Some(id.unwrap_or(Bson::Null)),
            Some(StmtRecord::Update { upserted }) => upserted,
            _ => None,
        };
        match upserted {
            Some(id) => push_entry(
                &mut reply,
                "upserted",
                doc! { "index": *index as i32, "_id": id },
            ),
            None => add_count(&mut reply, "nModified", 1),
        }
    }
    sort_by_index(&mut reply, "writeErrors");
    sort_by_index(&mut reply, "upserted");
    let retried: Vec<i32> = retried.iter().map(|i| ids[*i]).collect();
    (with_retried(reply, retried), records)
}

/// The oplog entry of statement `stmt_id` of the session's transaction
/// `txn_number`, as a refused `findAndModify` retry quotes it
/// (`request_dump::oplog_entry`).
fn statement_entry(
    storage: &dyn crate::Storage,
    session: &Document,
    txn_number: i64,
    stmt_id: i32,
) -> Option<String> {
    let entries = storage
        .find(
            "local",
            "oplog.rs",
            &doc! {"lsid": session.clone(), "txnNumber": txn_number},
            None,
            None,
        )
        .ok()?;
    entries.iter().find_map(|bytes| {
        let entry = secantus_core::bsondoc::from_bytes(bytes).ok()?;
        let own = entry.get("stmtId").and_then(crate::util::as_i64) == Some(i64::from(stmt_id));
        let grouped = entry.get_str("op") == Ok("c");
        (own || grouped)
            .then(|| crate::request_dump::oplog_entry(&entry, stmt_id))
            .flatten()
    })
}

fn retry_find_and_modify(
    handler: Handler,
    doc: &Document,
    ctx: &mut CommandContext,
    ids: &[i32],
    done: &transactions::Applied,
    (session, txn_number): (&Document, i64),
) -> Ran {
    let id = ids.first().copied().unwrap_or(0);
    let remove = doc.get("remove").is_some_and(crate::util::truthy);
    let new = doc.get("new").is_some_and(crate::util::truthy);
    let upsert = doc.get("upsert").is_some_and(crate::util::truthy);
    if let Some(record) = done.get(id) {
        let refuse = |code: i32, message: &str| {
            (
                CommandError::new(code, format!("Location{code}"), message).into_reply(),
                Vec::new(),
            )
        };
        // mongod quotes the request as it parsed it, then the oplog entry of
        // the write it does not fit (measured 8.2.11, RM-087).
        let request = crate::request_dump::find_and_modify(doc);
        let entry = ctx
            .storage
            .as_ref()
            .and_then(|s| statement_entry(s.as_ref(), session, txn_number, id))
            .map_or(String::new(), |entry| format!(", {entry}"));
        let incompatible = |kind: &str| {
            format!(
                "findAndModify retry request: {request} is not compatible with previous write \
                 in the transaction of type: {kind}{entry}"
            )
        };
        let no_after = format!(
            "findAndModify retry request: {request} wants the document after update returned, \
             but only before update document is stored{entry}"
        );
        let no_before = format!(
            "findAndModify retry request: {request} wants the document before update \
             returned, but only after update document is stored{entry}"
        );
        let no_pre_image =
            format!("No pre-image available for findAndModify retry request:{request}");
        let answer = |last_error: Document, value: Bson| {
            (
                doc! {
                    "lastErrorObject": last_error,
                    "value": value,
                    "retriedStmtId": id,
                    "ok": 1.0,
                },
                Vec::new(),
            )
        };
        // The document an upsert inserted, for a retry that asks for it.
        let inserted = |upserted: &Bson, first: Option<&Bson>| -> Bson {
            if let Some(Bson::Document(d)) = first {
                return Bson::Document(d.clone());
            }
            let coll = doc
                .get_str("findAndModify")
                .or_else(|_| doc.get_str("findandmodify"));
            ctx.storage
                .as_ref()
                .zip(coll.ok())
                .and_then(|(st, coll)| {
                    st.find(
                        &ctx.db_name,
                        coll,
                        &doc! {"_id": upserted.clone()},
                        None,
                        None,
                    )
                    .ok()
                })
                .and_then(|rows| rows.into_iter().next())
                .and_then(|b| secantus_core::bsondoc::from_bytes(&b).ok())
                .map_or(Bson::Null, Bson::Document)
        };
        // What mongod's `validateFindAndModifyRetryability` decides from the
        // write the statement made and the image it kept (mongod 8.2.11): a
        // delete answers only a remove, an insert only an upsert, and an
        // update the document it kept, before or after (40606 / 40608 /
        // 40611 / 40612; 40607 for a delete with no document kept).
        return match record {
            StmtRecord::FindAndModify {
                reply,
                remove: was_remove,
                new: was_new,
            } => {
                let last = reply
                    .get_document("lastErrorObject")
                    .cloned()
                    .unwrap_or_default();
                let value = reply.get("value").cloned().unwrap_or(Bson::Null);
                if was_remove {
                    if !remove {
                        return refuse(40606, &incompatible("d"));
                    }
                    answer(doc! {"n": 1}, value)
                } else if let Some(upserted) = last.get("upserted") {
                    if !upsert {
                        return refuse(40608, &incompatible("i"));
                    }
                    let value = if new {
                        inserted(upserted, was_new.then_some(&value))
                    } else {
                        Bson::Null
                    };
                    answer(
                        doc! {"n": 1, "updatedExisting": false, "upserted": upserted.clone()},
                        value,
                    )
                } else {
                    // mongod keeps a findAndModify's document in its image
                    // collection, and a retry gets that one, before or after
                    // the update as the first request asked, whatever this
                    // one asks (measured 8.2.11).
                    answer(doc! {"n": 1, "updatedExisting": true}, value)
                }
            }
            StmtRecord::Insert { id: inserted_id } => {
                if !upsert {
                    return refuse(40608, &incompatible("i"));
                }
                let upserted = inserted_id.clone().unwrap_or(Bson::Null);
                let value = if new {
                    inserted(&upserted, None)
                } else {
                    Bson::Null
                };
                answer(
                    doc! {"n": 1, "updatedExisting": false, "upserted": upserted},
                    value,
                )
            }
            StmtRecord::Update {
                upserted: Some(upserted),
            } => {
                if !upsert {
                    return refuse(40608, &incompatible("i"));
                }
                let value = if new {
                    inserted(&upserted, None)
                } else {
                    Bson::Null
                };
                answer(
                    doc! {"n": 1, "updatedExisting": false, "upserted": upserted},
                    value,
                )
            }
            // An update statement keeps no image of the document.
            StmtRecord::Update { upserted: None } => refuse(
                if new { 40611 } else { 40612 },
                if new { &no_after } else { &no_before },
            ),
            StmtRecord::Delete if remove => refuse(40607, &no_pre_image),
            StmtRecord::Delete => refuse(40606, &incompatible("d")),
        };
    }
    let (reply, noted) = transactions::collect_statements(|| crate::run_handler(handler, doc, ctx));
    let records = if ok(&reply) && !noted.is_empty() {
        vec![(
            id,
            StmtRecord::FindAndModify {
                reply: reply.clone(),
                remove,
                new,
            },
        )]
    } else {
        Vec::new()
    };
    (reply, records)
}

// ------------------------------------------------------------ session commands

/// The sessions a command lists, each with its id. `endSessions` and
/// `refreshSessions` take a null list as an empty one (`null_is_empty`).
fn listed<'a>(
    doc: &'a Document,
    command: &str,
    owner: &str,
    entry: &str,
    null_is_empty: bool,
) -> Result<Vec<(Vec<u8>, &'a Document)>, CommandError> {
    let list = match doc.get(command) {
        Some(Bson::Array(list)) => list,
        // A null list is no list to the two commands a driver sends at
        // shutdown, and a missing one to `killSessions`.
        Some(Bson::Null) if !null_is_empty => {
            return Err(CommandError::new(
                40414,
                "IDLFailedToParse",
                format!("BSON field '{owner}.{command}' is missing but a required field"),
            ))
        }
        Some(Bson::Null) | None => return Ok(Vec::new()),
        Some(other) => return Err(wrong_type(&format!("{owner}.{command}"), other, "array")),
    };
    list.iter()
        .enumerate()
        .map(|(i, item)| match item {
            Bson::Document(d) => Ok((session_id(d, entry)?, d)),
            other => Err(wrong_type(&format!("{entry}.{i}"), other, "object")),
        })
        .collect()
}

/// The list of an `endSessions` or `refreshSessions`, as it parses.
pub(crate) fn parse_listed(doc: &Document, command: &str) -> Result<(), CommandError> {
    let entry = format!("{command}.{command}FromClient");
    listed(doc, command, command, &entry, true).map(drop)
}

/// Check the list of sessions a session command names, returning their keys.
/// A session of another user's is refused unless the caller may take
/// `action` on the cluster. `owner` and `entry` are how mongod names the command and one element of
/// the list in an error.
pub(crate) fn listed_sessions(
    doc: &Document,
    ctx: &CommandContext,
    action: &str,
    command: &str,
    owner: &str,
    entry: &str,
    strict: bool,
) -> Result<Vec<Vec<u8>>, CommandError> {
    listed(doc, command, owner, entry, strict)?
        .into_iter()
        .map(|(id, lsid)| {
            check_uid(lsid, ctx, action)?;
            Ok(session_key(&id, &owner_digest(lsid, ctx)))
        })
        .collect()
}

/// A transaction statement the storage layer refused around it: after it ran,
/// by the transaction's dirty budget, which stands in for WiredTiger rolling
/// the transaction back under cache pressure, or before (`ran` is `None`),
/// because WiredTiger had rolled the transaction back in the catalog checks
/// ahead of it. mongod meets that rollback at the write that hit it, so an
/// `insert` / `update` / `delete` that would have succeeded reports it as
/// that write's `writeError` (`ok: 1`) -- its last write here, the check
/// following the whole statement, with an insert's `n` short of it as
/// mongod's is; its first when nothing ran -- and any other command, or a
/// conflict (112), as a command error. Measured against mongod 8.2.11,
/// 2026-12-08 (RM-1096).
fn refused_after_statement(
    command: &str,
    doc: &Document,
    ran: Option<Document>,
    err: crate::storage::StorageError,
) -> Document {
    // An insert's documents may come as a document sequence the handler
    // took, so its count is what it wrote: every one, the check following it.
    let ops = match (command, ran.as_ref()) {
        ("insert", Some(reply)) => Some(crate::util::as_i64_field(reply, "n").max(0) as usize),
        ("update", _) => Some(crate::crud::write_statements(doc, "updates").len()),
        ("delete", _) => Some(crate::crud::write_statements(doc, "deletes").len()),
        _ => None,
    };
    let per_write = matches!(err, crate::storage::StorageError::WriteError { .. });
    // Refused before it wrote anything -- by a rollback its transaction met
    // in the checks ahead of it, or before them -- a write answers it at its
    // first statement, as mongod's does when the rollback meets its first
    // write.
    if ran.is_none() && per_write && matches!(command, "insert" | "update" | "delete") {
        let mut reply = Document::new();
        reply.insert("n", 0);
        if command == "update" {
            reply.insert("nModified", 0);
        }
        reply.insert(
            "writeErrors",
            vec![Bson::Document(crate::util::write_error(0, err, command))],
        );
        reply.insert("ok", 1.0);
        return reply;
    }
    match (ops, ran) {
        (Some(ops), Some(mut reply))
            if per_write
                && ops > 0
                && !matches!(reply.ok_number(), Ok(ok) if ok != 1.0)
                && !reply.contains_key("writeErrors") =>
        {
            let index = ops - 1;
            if command == "insert" {
                reply.insert("n", index as i32);
            }
            reply.insert(
                "writeErrors",
                vec![Bson::Document(crate::util::write_error(
                    index, err, command,
                ))],
            );
            reply
        }
        _ => crate::util::command_error_during(err, command).into_reply(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::spec::BinarySubtype;
    use bson::Binary;

    fn uuid() -> Bson {
        Bson::Binary(Binary {
            subtype: BinarySubtype::Uuid,
            bytes: vec![7; 16],
        })
    }

    fn problem(command: Document) -> (i32, String) {
        let name = command.keys().next().unwrap().clone();
        let e = parse(&name, &command).err().expect("refused");
        (e.code, e.errmsg)
    }

    #[test]
    fn a_session_id_must_be_a_uuid() {
        for (lsid, code, message) in [
            (
                Bson::Int32(1),
                14,
                "BSON field 'FindCommandRequest.lsid' is the wrong type 'int', expected type \
                 'object'",
            ),
            (
                Bson::Document(doc! {}),
                40414,
                "BSON field 'FindCommandRequest.lsid.id' is missing but a required field",
            ),
            (
                Bson::Document(doc! {"id": "abc"}),
                14,
                "BSON field 'FindCommandRequest.lsid.id' is the wrong type 'string', expected \
                 type 'binData'",
            ),
            (
                Bson::Document(
                    doc! {"id": Binary { subtype: BinarySubtype::Generic, bytes: vec![0; 16] }},
                ),
                14,
                "BSON field 'FindCommandRequest.lsid.id' is the wrong binData type 'general', \
                 expected type 'UUID'",
            ),
            (
                Bson::Document(
                    doc! {"id": Binary { subtype: BinarySubtype::Uuid, bytes: vec![0; 5] }},
                ),
                207,
                "uuid must be a 16-byte binary field with UUID (4) subtype",
            ),
            (
                Bson::Document(doc! {"id": uuid(), "extra": 1}),
                40415,
                "BSON field 'FindCommandRequest.lsid.extra' is an unknown field.",
            ),
        ] {
            assert_eq!(
                problem(doc! {"find": "c", "lsid": lsid}),
                (code, message.to_string())
            );
        }
    }

    #[test]
    fn the_transaction_fields_are_checked_in_mongods_order() {
        let lsid = doc! {"id": uuid()};
        for (command, code, message) in [
            (
                doc! {"insert": "c", "txnNumber": 1_i64},
                72,
                "Transaction number requires a session ID to also be specified",
            ),
            (
                doc! {"insert": "c", "lsid": lsid.clone(), "txnNumber": 1_i32},
                14,
                "BSON field 'insert.txnNumber' is the wrong type 'int', expected type 'long'",
            ),
            (
                doc! {"insert": "c", "lsid": lsid.clone(), "txnNumber": -1_i64},
                72,
                "Transaction number cannot be negative",
            ),
            (
                doc! {"insert": "c", "lsid": lsid.clone(), "autocommit": false,
                "startTransaction": true},
                72,
                "'autocommit' field requires a transaction number to also be specified",
            ),
            (
                doc! {"insert": "c", "lsid": lsid.clone(), "txnNumber": 1_i64, "autocommit": true},
                72,
                "Specifying autocommit=true is not allowed.",
            ),
            (
                doc! {"insert": "c", "startTransaction": true},
                72,
                "'startTransaction' field requires 'autocommit' field to also be specified",
            ),
            (
                doc! {"insert": "c", "lsid": lsid.clone(), "txnNumber": 1_i64,
                "autocommit": false, "startTransaction": false},
                72,
                "Specifying startTransaction=false is not allowed.",
            ),
            (
                doc! {"insert": "c", "lsid": lsid.clone(), "txnNumber": 1_i64, "autocommit": 0},
                14,
                "BSON field 'insert.autocommit' is the wrong type 'int', expected type 'bool'",
            ),
        ] {
            assert_eq!(problem(command), (code, message.to_string()));
        }
        let env = parse(
            "insert",
            &doc! {"insert": "c", "lsid": lsid, "txnNumber": 0_i64, "autocommit": false,
            "startTransaction": true},
        )
        .unwrap_or_else(|e| panic!("refused: {}", e.errmsg));
        assert!(env.in_txn && env.start && env.txn_number == Some(0));
    }

    /// RM-725: an `update` batch that fails part-way -- a kill
    /// that lands as the next statement takes its locks makes the handler
    /// return `Err` -- leaves the statements before it committed, and their
    /// records must survive the failed reply: a retry answers for them and
    /// runs the rest, where dropping them applied `$inc` a second time.
    #[test]
    fn a_batch_that_fails_part_way_keeps_the_records_of_its_applied_statements() {
        fn two_then_killed(_: &Document, _: &mut CommandContext) -> crate::HandlerResult {
            for index in 0..2 {
                transactions::note_statement(index, StmtRecord::Update { upserted: None });
            }
            Err(CommandError::new(
                11601,
                "Interrupted",
                "operation was interrupted",
            ))
        }
        let command = doc! {
            "update": "c",
            "updates": [
                {"q": {"_id": 0}, "u": {"$inc": {"n": 1}}},
                {"q": {"_id": 1}, "u": {"$inc": {"n": 1}}},
                {"q": {"_id": 2}, "u": {"$inc": {"n": 1}}},
            ],
        };
        let mut ctx = CommandContext::new(7);
        let (reply, records) = retry_batch(
            "update",
            two_then_killed,
            &command,
            &mut ctx,
            &[0, 1, 2],
            &transactions::Applied::default(),
        );
        assert!(!ok(&reply), "{reply}");
        let kept: Vec<i32> = records.iter().map(|(id, _)| *id).collect();
        assert_eq!(kept, vec![0, 1]);
    }

    #[test]
    fn statement_ids_count_up_from_stmt_id() {
        let ids = |d: Document, n| statement_ids("insert", &d, n).map_err(|e| e.code);
        assert_eq!(ids(doc! {}, 3), Ok(vec![0, 1, 2]));
        assert_eq!(ids(doc! {"stmtId": 5}, 2), Ok(vec![5, 6]));
        assert_eq!(ids(doc! {"stmtIds": [7, 6]}, 2), Ok(vec![7, 6]));
        assert_eq!(ids(doc! {"stmtIds": [7, 6]}, 1), Err(16));
        assert_eq!(ids(doc! {"stmtIds": [7], "stmtId": 1}, 1), Err(72));
        assert_eq!(ids(doc! {"stmtId": "x"}, 1), Err(14));
    }

    #[test]
    fn a_stage_a_transaction_refuses_is_named_as_mongod_names_it() {
        let refusal = |stage: &str| {
            stage_refusal(None, "db", "c", &[Bson::Document(doc! {stage: {}})])
                .map(|e| e.errmsg)
                .unwrap_or_default()
        };
        assert_eq!(refusal("$out"), "$out cannot be used in a transaction");
        assert_eq!(
            refusal("$unionWith"),
            "Stage not supported inside of a multi-document transaction: $unionWith"
        );
        assert_eq!(refusal("$match"), "");
    }
}
