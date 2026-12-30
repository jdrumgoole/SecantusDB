//! `applyOps` (RM-219): apply oplog entries as mongod 8.2.11's `applyOps`
//! applies them, which is what `mongorestore --oplogReplay` sends.
//!
//! Each entry is written through the ordinary write paths, so it is logged as
//! a write of its own, and with mongod's oplog-application rules: an insert
//! of an `_id` that exists replaces the document, an update of a document
//! that does not exist fails unless the entry says `b: true`, a delete of one
//! that does not exist succeeds, and a command that is already true (create
//! a collection that exists, drop one that does not) succeeds.
//!
//! Three kinds of failure, measured (2026-10-20, one-member replica set):
//! - a malformed entry list (an entry not an object, `op` not a string, `ns`
//!   missing or not a namespace, a command `applyOps` does not know) refuses
//!   the command before anything is applied;
//! - an entry that raises an error stops there, reporting that error with
//!   `applied` (entries tried) and `results` (one flag per entry tried);
//! - an entry that simply does not apply (an update of a missing document, a
//!   document the validator refuses, a `ui` naming another collection) is
//!   `false` in `results` and the rest go on; the command then fails with 8
//!   "applyOps had one or more errors applying ops".
//!
//! An update's `o` is mongod's own `$v: 2` diff (`u` / `i` / `d` sections,
//! `s<field>` sub-diffs, array diffs with `a` / `l`), applied here by
//! [`apply_diff`].

use std::collections::{HashMap, HashSet};

use bson::{doc, Bson, Document};

use crate::{CommandContext, CommandError, HandlerResult};

/// The fields an oplog entry may carry (mongod's `OplogEntryBase` and the
/// durable replicated-operation fields).
const ENTRY_FIELDS: &[&str] = &[
    "op",
    "ns",
    "ui",
    "o",
    "o2",
    "b",
    "ts",
    "t",
    "v",
    "wall",
    "h",
    "lsid",
    "txnNumber",
    "stmtId",
    "prevOpTime",
    "preImageOpTime",
    "postImageOpTime",
    "needsRetryImage",
    "fromMigrate",
    "_id",
    "tid",
    "recordId",
    "versionContext",
    "multiOpType",
    "checkExistenceForDiffInsert",
    "destinedRecipient",
    "fromTenantMigration",
];

/// The operation types an entry's `op` may name.
const OP_TYPES: &[&str] = &["i", "u", "d", "c", "n", "km", "xi", "xd"];

/// The commands a `c` entry may carry (mongod's `commandString` enum).
const ENTRY_COMMANDS: &[&str] = &[
    "create",
    "createIndexes",
    "startIndexBuild",
    "commitIndexBuild",
    "abortIndexBuild",
    "drop",
    "collMod",
    "dropDatabase",
    "dropIndexes",
    "deleteIndex",
    "deleteIndexes",
    "renameCollection",
    "applyOps",
    "commitTransaction",
    "abortTransaction",
    "importCollection",
    "createDatabaseMetadata",
];

/// The commands this server applies; the others in `ENTRY_COMMANDS` are
/// refused by name.
const APPLIED_COMMANDS: &[&str] = &[
    "create",
    "drop",
    "collMod",
    "dropDatabase",
    "dropIndexes",
    "deleteIndex",
    "deleteIndexes",
    "renameCollection",
    "applyOps",
];

fn type_name(v: &Bson) -> &'static str {
    secantus_core::query::bson_type_name(v)
}

fn error(code: i32, msg: impl Into<String>) -> CommandError {
    CommandError::new(code, crate::util::error_code_name(code), msg)
}

fn render(v: &Bson) -> String {
    crate::argtypes::render_stage_value(v)
}

/// What one entry came to.
enum Outcome {
    Applied,
    /// Did not apply; the rest go on.
    NotApplied,
}

/// `applyOps`.
pub fn apply_ops(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    apply_list(doc, false, ctx)
}

/// The entries of an `applyOps` command, or of an `applyOps` entry in one
/// (`nested`), whose namespaces are read only as each is applied.
fn apply_list(doc: &Document, nested: bool, ctx: &mut CommandContext) -> HandlerResult {
    let entries = match doc.get("applyOps") {
        Some(Bson::Array(a)) => a,
        Some(other) => {
            return Err(error(
                14,
                format!(
                    "Wrong type for 'applyOps'. Expected a array, got a {}.",
                    type_name(other)
                ),
            ))
        }
        None => {
            return Err(error(
                14,
                "Wrong type for 'applyOps'. Expected a array, got a missing.",
            ))
        }
    };
    check_command_options(doc)?;
    // The whole list is read before anything is applied.
    let mut parsed: Vec<&Document> = Vec::with_capacity(entries.len());
    for (i, e) in entries.iter().enumerate() {
        let Bson::Document(entry) = e else {
            return Err(error(
                14,
                format!(
                    "Wrong type for '{i}'. Expected a object, got a {}.",
                    type_name(e)
                ),
            ));
        };
        check_entry_shape(entry, i, nested)?;
        parsed.push(entry);
    }
    let bypass_validation = doc
        .get("bypassDocumentValidation")
        .is_some_and(crate::util::truthy);
    let mut results: Vec<Bson> = Vec::new();
    let mut all_applied = true;
    for entry in parsed {
        if entry.get_str("op") == Ok("n") {
            continue;
        }
        match apply_entry(entry, bypass_validation, ctx) {
            Ok(Outcome::Applied) => results.push(Bson::Boolean(true)),
            Ok(Outcome::NotApplied) => {
                all_applied = false;
                results.push(Bson::Boolean(false));
            }
            Err(e) => {
                results.push(Bson::Boolean(false));
                let mut reply = doc! {
                    "applied": results.len() as i32,
                    "code": e.code,
                    "codeName": e.code_name.clone(),
                    "errmsg": e.errmsg.clone(),
                    "results": results,
                    "ok": 0.0,
                };
                if let Some(extra) = e.extra.clone() {
                    reply.extend(*extra);
                }
                return Ok(reply);
            }
        }
    }
    let applied = results.len() as i32;
    if all_applied {
        Ok(doc! {"applied": applied, "results": results, "ok": 1.0})
    } else {
        Ok(doc! {
            "applied": applied,
            "results": results,
            "ok": 0.0,
            "errmsg": "applyOps had one or more errors applying ops",
            "code": 8,
            "codeName": "UnknownError",
        })
    }
}

/// The command's own options: two that mongod no longer takes, and the
/// application mode.
fn check_command_options(doc: &Document) -> Result<(), CommandError> {
    for (option, code) in [("alwaysUpsert", 6711601), ("preCondition", 6711600)] {
        if doc.contains_key(option) {
            return Err(error(
                code,
                format!(
                    "Failed to parse applyOps command: {} :: caused by :: applyOps command no \
                     longer supports the '{option}' option",
                    render(&Bson::Document(doc.clone()))
                ),
            ));
        }
    }
    if let Some(mode) = doc.get("oplogApplicationMode") {
        let known = matches!(
            mode.as_str(),
            Some("InitialSync" | "Recovering" | "Secondary" | "ApplyOps")
        );
        if !known {
            let shown = match mode {
                Bson::String(s) => s.clone(),
                other => render(other),
            };
            return Err(error(
                9,
                format!(
                    "Could not parse oplogApplicationMode :: caused by :: Invalid oplog \
                     application mode provided: {shown}"
                ),
            ));
        }
    }
    Ok(())
}

/// What mongod reads of each entry before it applies any.
fn check_entry_shape(entry: &Document, i: usize, nested: bool) -> Result<(), CommandError> {
    let op = match entry.get("op") {
        Some(Bson::String(s)) => s.as_str(),
        Some(other) => {
            return Err(error(
                14,
                format!(
                    "Wrong type for 'op'. Expected a string, got a {}.",
                    type_name(other)
                ),
            ))
        }
        // mongod's own text, the empty name included.
        None => {
            return Err(error(
                4,
                "Wrong type for ''. Expected a string, got a missing.",
            ))
        }
    };
    let ns = match entry.get("ns") {
        Some(Bson::String(s)) => s.as_str(),
        Some(_) => return Err(error(20, format!("\"ns\" field is not a string: {i}"))),
        None => {
            return Err(error(
                20,
                format!("op does not contain required \"ns\" field: {i}"),
            ))
        }
    };
    // A NUL in a name reached the storage engine, which panicked.
    if !nested {
        if let Some(e) = crate::nul_in_namespace("collection name", ns) {
            return Err(error(20, e.errmsg));
        }
    }
    if op != "n" && !ns.contains('.') {
        return Err(error(73, format!("invalid ns: {ns}")));
    }
    if op == "c" {
        if let Some(name) = entry.get_document("o").ok().and_then(|o| o.keys().next()) {
            if !ENTRY_COMMANDS.contains(&name.as_str()) {
                return Err(error(
                    2,
                    format!(
                        "Enumeration value '{name}' for field 'commandString' is not a valid \
                         value."
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// The entry as mongod quotes it in a missing-`_id` error: with the `ts` and
/// `wall` it is given when it has none.
fn quoted_entry(entry: &Document) -> String {
    let mut shown = entry.clone();
    if !shown.contains_key("ts") {
        shown.insert(
            "ts",
            bson::Timestamp {
                time: 0,
                increment: 0,
            },
        );
    }
    if !shown.contains_key("wall") {
        shown.insert("wall", bson::DateTime::from_millis(0));
    }
    format!("{{ oplogEntry: {} }}", render(&Bson::Document(shown)))
}

fn split_ns(ns: &str) -> (&str, &str) {
    ns.split_once('.').unwrap_or((ns, ""))
}

/// Apply one entry.
fn apply_entry(
    entry: &Document,
    bypass_validation: bool,
    ctx: &mut CommandContext,
) -> Result<Outcome, CommandError> {
    for k in entry.keys() {
        if !ENTRY_FIELDS.contains(&k.as_str()) {
            return Err(error(
                40415,
                format!("BSON field 'OplogEntryBase.{k}' is an unknown field."),
            ));
        }
    }
    let op = entry.get_str("op").unwrap_or("");
    if !OP_TYPES.contains(&op) {
        return Err(error(
            2,
            format!("Enumeration value '{op}' for field 'OplogEntryBase.op' is not a valid value."),
        ));
    }
    let o = match entry.get("o") {
        Some(Bson::Document(o)) => o,
        Some(other) => {
            return Err(error(
                14,
                format!(
                    "BSON field 'OplogEntryBase.o' is the wrong type '{}', expected type 'object'",
                    type_name(other)
                ),
            ))
        }
        None => {
            return Err(error(
                40414,
                "BSON field 'OplogEntryBase.o' is missing but a required field",
            ))
        }
    };
    let ns = entry.get_str("ns").unwrap_or("");
    if let Some(e) = crate::nul_in_namespace("collection name", ns) {
        return Err(e);
    }
    let (db, coll) = split_ns(ns);
    if op == "c" {
        return apply_command(db, o, ctx);
    }
    if !matches!(op, "i" | "u" | "d") {
        return Err(error(
            115,
            format!("applyOps of an '{op}' entry is not supported"),
        ));
    }
    let storage = ctx
        .storage
        .clone()
        .ok_or_else(|| error(1, "storage backend not configured"))?;
    if crate::views::is_view(storage.as_ref(), db, coll)
        || is_timeseries(storage.as_ref(), db, coll)
    {
        return Err(error(
            166,
            format!("Namespace {ns} is a view, not a collection"),
        ));
    }
    let exists = storage
        .collection_exists(db, coll)
        .map_err(crate::util::command_error)?;
    if let Some(Bson::Binary(ui)) = entry.get("ui") {
        let matches = exists
            && storage
                .collection_uuid(db, coll)
                .is_ok_and(|uuid| uuid == ui.bytes);
        if !matches {
            return Ok(Outcome::NotApplied);
        }
    }
    let missing_ns = || {
        error(
            26,
            format!(
                "cannot apply insert or update operation on a non-existent namespace {ns}: {}",
                render(&Bson::Document(entry.clone()))
            ),
        )
    };
    let validator = if bypass_validation {
        None
    } else {
        collection_validator(storage.as_ref(), db, coll).or_else(|| {
            let lax = crate::ts_buckets::lax(ctx);
            crate::ts_buckets::validator_of(storage.as_ref(), lax, db, coll)
        })
    };
    // The bucket catalog hears of a bucket written by hand.
    if let Some(id) = entry
        .get_document("o2")
        .ok()
        .and_then(|o2| o2.get("_id"))
        .or_else(|| o.get("_id"))
    {
        let written = doc! {"query": {"_id": id.clone()}};
        crate::ts_bucket_ns::note_write(storage.as_ref(), db, coll, "findAndModify", &written);
    }
    match op {
        "i" => {
            if !exists {
                return Err(missing_ns());
            }
            let Some(id) = o.get("_id").cloned() else {
                return Err(error(
                    4,
                    format!(
                        "Failed to apply insert due to missing _id: {}",
                        quoted_entry(entry)
                    ),
                ));
            };
            write_document(
                storage.as_ref(),
                db,
                coll,
                &id,
                o.clone(),
                validator.as_ref(),
                true,
            )
        }
        "u" => {
            let Some(id) = entry
                .get_document("o2")
                .ok()
                .and_then(|o2| o2.get("_id"))
                .cloned()
            else {
                return Err(error(
                    4,
                    format!(
                        "Failed to apply update due to missing _id: {}",
                        quoted_entry(entry)
                    ),
                ));
            };
            if !exists {
                return Err(missing_ns());
            }
            let diff = if o.get("$v").and_then(crate::util::as_i64) == Some(2) {
                Some(
                    o.get_document("diff")
                        .map_err(|_| error(4770501, "Missing 'diff' field in $v:2 update"))?,
                )
            } else if o.contains_key("_id") {
                None
            } else {
                let got = match o.get("$v") {
                    Some(v) => format!("$v: {}", render(v)),
                    None => "EOO".to_string(),
                };
                return Err(error(
                    4772600,
                    format!("Expected _id field or $v:2, but got: {got}"),
                ));
            };
            let current = find_by_id(storage.as_ref(), db, coll, &id)?;
            let exists_doc = current.is_some();
            let upsert = entry.get("b").is_some_and(crate::util::truthy);
            let post = match (diff, current) {
                (Some(diff), Some(pre)) => apply_diff(pre, diff)?,
                (Some(diff), None) if upsert => apply_diff(doc! {"_id": id.clone()}, diff)?,
                // A replacement of a missing document is applied only as an
                // upsert: mongod 8.2.11 leaves it `false` in `results`.
                (None, Some(_)) if o.get("_id") == Some(&id) => o.clone(),
                (None, None) if upsert => {
                    if o.get("_id") != Some(&id) {
                        return Err(error(13596, "in Collection::updateDocument _id mismatch"));
                    }
                    o.clone()
                }
                (None, Some(_)) => {
                    return Err(error(13596, "in Collection::updateDocument _id mismatch"))
                }
                _ => return Ok(Outcome::NotApplied),
            };
            if post.get("_id") != Some(&id) {
                return Err(error(13596, "in Collection::updateDocument _id mismatch"));
            }
            // A diff applied to a stored document is written as the fields it
            // changes, so the write is logged as an update of those fields.
            if let (Some(diff), true) = (diff, exists_doc) {
                if let Some(v) = &validator {
                    if let Some(refusal) = crate::crud::validation_failure(v, &post) {
                        return Err(invalid_update(refusal));
                    }
                }
                let update = diff_as_update(diff, &post);
                if !update.is_empty() {
                    storage
                        .update_matching(db, coll, &doc! {"_id": id}, &update, false, false)
                        .map_err(crate::util::command_error)?;
                }
                return Ok(Outcome::Applied);
            }
            write_document(
                storage.as_ref(),
                db,
                coll,
                &id,
                post,
                validator.as_ref(),
                false,
            )
        }
        _ => {
            let Some(id) = o.get("_id").cloned() else {
                return Err(error(
                    4,
                    format!(
                        "Failed to apply delete due to missing _id: {}",
                        quoted_entry(entry)
                    ),
                ));
            };
            if exists {
                storage
                    .delete_matching(db, coll, &doc! {"_id": id}, 1)
                    .map_err(crate::util::command_error)?;
            }
            Ok(Outcome::Applied)
        }
    }
}

/// The largest document a client may write (mongod's `BSONObjMaxUserSize`).
const BSON_USER_MAX: usize = 16 * 1024 * 1024;

fn is_timeseries(storage: &dyn crate::Storage, db: &str, coll: &str) -> bool {
    storage
        .get_collection_options(db, coll)
        .is_ok_and(|o| o.contains_key("timeseries"))
}

/// An `u` entry whose document fails the validator ends the command, where an
/// `i` entry's is only left unapplied (measured 8.2.12, 2026-12-29).
fn invalid_update((errmsg, info): (String, Document)) -> CommandError {
    let mut e = error(121, errmsg);
    e.extra = Some(Box::new(doc! {"errInfo": info}));
    e
}

/// The collection's validator, when it is enforced on inserts.
fn collection_validator(storage: &dyn crate::Storage, db: &str, coll: &str) -> Option<Document> {
    let opts = storage.get_collection_options(db, coll).ok()?;
    let action = opts.get_str("validationAction").unwrap_or("error");
    let level = opts.get_str("validationLevel").unwrap_or("strict");
    if level == "off" || action == "warn" || action == "off" {
        return None;
    }
    opts.get("validator").and_then(Bson::as_document).cloned()
}

fn find_by_id(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
    id: &Bson,
) -> Result<Option<Document>, CommandError> {
    let rows = storage
        .find(db, coll, &doc! {"_id": id.clone()}, None, None)
        .map_err(crate::util::command_error)?;
    rows.first()
        .map(|raw| crate::bsondoc::from_bytes(raw))
        .transpose()
        .map_err(|e| error(1, e.to_string()))
}

/// Write `doc` as the document with `id`: a replacement when one exists, an
/// insert when none does. An `i` entry's insert takes a document past the
/// 16 MiB a client may write, as mongod's oplog application does; an `u`
/// entry's upsert does not (17420 on mongod 8.2.11).
fn write_document(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
    id: &Bson,
    doc: Document,
    validator: Option<&Document>,
    insert_entry: bool,
) -> Result<Outcome, CommandError> {
    if let Some(v) = validator {
        if let Some(refusal) = crate::crud::validation_failure(v, &doc) {
            if insert_entry {
                return Ok(Outcome::NotApplied);
            }
            return Err(invalid_update(refusal));
        }
    }
    let filter = doc! {"_id": id.clone()};
    let outcome = storage
        .update_matching(db, coll, &filter, &doc, false, false)
        .map_err(|e| {
            // A replacement past 16 MiB is 17419 under oplog application on
            // mongod 8.2.11, with the update path's message.
            let e = crate::util::command_error(e);
            if e.code == 10334 && e.errmsg.starts_with("Resulting document after update") {
                error(17419, e.errmsg)
            } else {
                e
            }
        })?;
    if outcome.matched > 0 {
        return Ok(Outcome::Applied);
    }
    let bytes = crate::bsondoc::to_vec(&doc).map_err(|e| error(1, e.to_string()))?;
    if !insert_entry && bytes.len() > BSON_USER_MAX {
        return Err(error(
            17420,
            format!("Document to upsert is larger than {BSON_USER_MAX}"),
        ));
    }
    let (_, errors) = if insert_entry {
        storage.insert_from_oplog_application(db, coll, vec![bytes], true)
    } else {
        storage.insert(db, coll, vec![bytes], true)
    }
    .map_err(crate::util::command_error)?;
    if let Some(e) = errors.first() {
        let code = e.get_i32("code").unwrap_or(1);
        let mut err = error(code, e.get_str("errmsg").unwrap_or_default().to_string());
        let mut extra = Document::new();
        for k in ["keyPattern", "keyValue"] {
            if let Some(v) = e.get(k) {
                extra.insert(k, v.clone());
            }
        }
        if !extra.is_empty() {
            err = err.with_extra(extra);
        }
        return Err(err);
    }
    Ok(Outcome::Applied)
}

/// Apply a `c` entry through the command it names. A command already true of
/// the catalog (a collection that exists, an index or collection that does
/// not) succeeds, as oplog application does.
fn apply_command(
    db: &str,
    o: &Document,
    ctx: &mut CommandContext,
) -> Result<Outcome, CommandError> {
    let name = o.keys().next().map(String::as_str).unwrap_or("");
    if matches!(
        name,
        "createIndexes" | "startIndexBuild" | "commitIndexBuild" | "abortIndexBuild"
    ) {
        return Err(error(
            115,
            format!("The {name} operation is not supported in applyOps mode"),
        ));
    }
    if matches!(name, "commitTransaction" | "abortTransaction") {
        return Err(error(
            50987,
            format!("{name} is only used internally by secondaries."),
        ));
    }
    if name == "applyOps" {
        let reply = apply_list(o, true, ctx)?;
        if reply.get("ok").and_then(crate::util::as_i64) == Some(1) {
            return Ok(Outcome::Applied);
        }
        let code = reply.get_i32("code").unwrap_or(8);
        return Err(error(
            code,
            reply.get_str("errmsg").unwrap_or_default().to_string(),
        ));
    }
    // mongod 8.2.11 applies a `createDatabaseMetadata` entry as a no-op on a
    // replica set: `true` in `results`, whatever it names, and nothing
    // created or logged (measured 2026-11-29).
    if name == "createDatabaseMetadata" {
        return Ok(Outcome::Applied);
    }
    if name == "importCollection" {
        parse_import_collection(o)?;
        // A well-formed entry imports WiredTiger files this server does not
        // take in (RM-688).
        return Err(error(
            115,
            "applyOps of an 'importCollection' command is not supported",
        ));
    }
    if !APPLIED_COMMANDS.contains(&name) {
        return Err(error(
            115,
            format!("applyOps of a '{name}' command is not supported"),
        ));
    }
    let named = [o.get_str(name), o.get_str("to")];
    if let Some(e) = named
        .into_iter()
        .flatten()
        .find_map(|n| crate::nul_in_namespace("collection name", n))
    {
        return Err(e);
    }
    let (command_db, command) = match name {
        "renameCollection" => ("admin", rename_moving_target_aside(o, ctx)?),
        "deleteIndex" | "deleteIndexes" => {
            let mut c = doc! {"dropIndexes": o.get(name).cloned().unwrap_or(Bson::Null)};
            c.extend(o.iter().skip(1).map(|(k, v)| (k.clone(), v.clone())));
            (db, c)
        }
        _ => (db, o.clone()),
    };
    let Some(handler) = crate::lookup(command.keys().next().map(String::as_str).unwrap_or(""))
    else {
        return Err(error(
            115,
            format!("applyOps of a '{name}' command is not supported"),
        ));
    };
    let saved = std::mem::replace(&mut ctx.db_name, command_db.to_string());
    let result = handler(&command, ctx);
    ctx.db_name = saved;
    match result {
        Ok(reply) if reply.get("ok").and_then(crate::util::as_i64) == Some(0) => {
            let code = reply.get_i32("code").unwrap_or(1);
            already_true(name, code)
                .then_some(Outcome::Applied)
                .ok_or_else(|| {
                    error(
                        code,
                        reply.get_str("errmsg").unwrap_or_default().to_string(),
                    )
                })
        }
        Ok(_) => Ok(Outcome::Applied),
        Err(e) if already_true(name, e.code) => Ok(Outcome::Applied),
        Err(e) => Err(e),
    }
}

/// A rename onto a collection that exists moves that collection aside to a
/// temporary name first, with or without `dropTarget`, as oplog application
/// does (mongod 8.2.11 keeps it as `tmpXXXXX.rename`). Returns the rename to
/// run, without `dropTarget`.
fn rename_moving_target_aside(
    o: &Document,
    ctx: &mut CommandContext,
) -> Result<Document, CommandError> {
    let mut rename = o.clone();
    rename.remove("dropTarget");
    let Ok(to) = o.get_str("to") else {
        return Ok(rename);
    };
    let (to_db, to_coll) = split_ns(to);
    let storage = ctx.storage()?;
    if !storage.collection_exists(to_db, to_coll).unwrap_or(false) {
        return Ok(rename);
    }
    let suffix: String = bson::oid::ObjectId::new()
        .to_hex()
        .chars()
        .rev()
        .take(5)
        .collect();
    let aside = doc! {
        "renameCollection": to,
        "to": format!("{to_db}.tmp{suffix}.rename"),
    };
    let handler = crate::lookup("renameCollection")
        .ok_or_else(|| error(115, "renameCollection is not a command here"))?;
    let saved = std::mem::replace(&mut ctx.db_name, "admin".to_string());
    let result = handler(&aside, ctx);
    ctx.db_name = saved;
    match result {
        Ok(reply) if reply.get("ok").and_then(crate::util::as_i64) == Some(0) => Err(error(
            reply.get_i32("code").unwrap_or(1),
            reply.get_str("errmsg").unwrap_or_default().to_string(),
        )),
        Ok(_) => Ok(rename),
        Err(e) => Err(e),
    }
}

/// Whether a command's error means its effect already holds.
fn already_true(name: &str, code: i32) -> bool {
    match name {
        "create" => code == 48,
        "drop" | "collMod" => code == 26,
        "dropIndexes" | "deleteIndex" | "deleteIndexes" => matches!(code, 26 | 27),
        _ => false,
    }
}

/// A document diff's top-level changes as update operators: `$set` for an
/// updated, inserted or sub-diffed field (its value in `post`), `$unset` for
/// a deleted one.
fn diff_as_update(diff: &Document, post: &Document) -> Document {
    let mut set = Document::new();
    let mut unset = Document::new();
    for (section, body) in diff {
        let Bson::Document(fields) = body else {
            continue;
        };
        match section.chars().next() {
            Some('d') => {
                for k in fields.keys() {
                    unset.insert(k.clone(), "");
                }
            }
            Some('u' | 'i') => {
                for (k, v) in fields {
                    set.insert(k.clone(), v.clone());
                }
            }
            Some('s') => {
                if let Some(v) = post.get(&section[1..]) {
                    set.insert(&section[1..], v.clone());
                }
            }
            _ => {}
        }
    }
    let mut update = Document::new();
    if !set.is_empty() {
        update.insert("$set", set);
    }
    if !unset.is_empty() {
        update.insert("$unset", unset);
    }
    update
}

/// A `$v: 2` document diff, read: the deletes, updates and inserts, in that
/// order, then the sub-diffs. A section is named by its first character;
/// after an `s` comes the field it is a diff of.
struct DocumentDiff<'a> {
    deletes: HashSet<&'a str>,
    updates: Vec<(&'a str, &'a Bson)>,
    inserts: Vec<(&'a str, &'a Bson)>,
    /// The sections from the first sub-diff on.
    rest: Vec<(&'a str, &'a Bson)>,
}

impl<'a> DocumentDiff<'a> {
    /// Read `diff` as far as its first sub-diff. What follows that one is
    /// checked only by [`Self::subdiffs`]: mongod reads the diff of a field
    /// the document lacks no further than this (measured 8.2.12, 2026-12-30).
    fn read(diff: &'a Document) -> Result<Self, CommandError> {
        if diff.is_empty() {
            return Err(error(4770500, "Expected diff to be non-empty"));
        }
        let mut out = DocumentDiff {
            deletes: HashSet::new(),
            updates: Vec::new(),
            inserts: Vec::new(),
            rest: Vec::new(),
        };
        let mut sections = diff.iter().peekable();
        for kind in ['d', 'u', 'i'] {
            let Some((_, body)) = sections.next_if(|(k, _)| k.starts_with(kind)) else {
                continue;
            };
            let fields = section_fields(kind, body)?.iter();
            match kind {
                'd' => out.deletes = fields.map(|(k, _)| k.as_str()).collect(),
                'u' => out.updates = fields.map(|(k, v)| (k.as_str(), v)).collect(),
                _ => out.inserts = fields.map(|(k, v)| (k.as_str(), v)).collect(),
            }
        }
        if let Some((name, body)) = sections.peek() {
            match name.chars().next() {
                Some('s') => section_fields('s', body)?,
                Some(c) => {
                    return Err(error(
                        4770503,
                        format!("Unexpected section: {c} in document diff"),
                    ))
                }
                None => {
                    return Err(error(
                        4770505,
                        "Expected sections field names in diff to be non-empty ",
                    ))
                }
            };
        }
        out.rest = sections.map(|(k, v)| (k.as_str(), v)).collect();
        Ok(out)
    }

    /// Each sub-diff and its field.
    fn subdiffs(&self) -> Result<Vec<(&'a str, SubDiff<'a>)>, CommandError> {
        self.rest
            .iter()
            .map(|(name, body)| {
                let field = name.strip_prefix('s').ok_or_else(|| {
                    error(
                        4770514,
                        format!("Did not expect more sections in diff but found one: {name}"),
                    )
                })?;
                Ok((field, SubDiff::read(section_fields('s', body)?)?))
            })
            .collect()
    }
}

/// The document a section of a diff has to be.
fn section_fields(kind: char, body: &Bson) -> Result<&Document, CommandError> {
    body.as_document().ok_or_else(|| {
        error(
            4770507,
            format!("Expected {kind} section to be type object"),
        )
    })
}

/// The diff of one field: of an array when it opens with `a: true`, else of
/// a document.
enum SubDiff<'a> {
    Document(DocumentDiff<'a>),
    /// The array's new length, if it is resized, and the entries.
    Array(Option<usize>, Vec<(&'a str, &'a Bson)>),
}

impl<'a> SubDiff<'a> {
    fn read(diff: &'a Document) -> Result<Self, CommandError> {
        let mut entries = diff.iter().peekable();
        let Some((_, header)) = entries.next_if(|(k, _)| k.as_str() == "a") else {
            return Ok(SubDiff::Document(DocumentDiff::read(diff)?));
        };
        match header {
            Bson::Boolean(true) => {}
            Bson::Boolean(false) => {
                return Err(error(
                    4770520,
                    "Expected array header to be value true but got a: false",
                ))
            }
            other => {
                return Err(error(
                    4770519,
                    format!(
                        "Expected array header to be bool but got a: {}",
                        render(other)
                    ),
                ))
            }
        }
        let length = match entries.next_if(|(k, _)| k.as_str() == "l") {
            // A negative length is read as the unsigned number of its bits.
            Some((_, Bson::Int32(len))) => Some(*len as u32 as usize),
            Some(_) => return Err(error(4770507, "Expected l section to be type int")),
            None => None,
        };
        let entries = entries.map(|(k, v)| (k.as_str(), v)).collect();
        Ok(SubDiff::Array(length, entries))
    }

    /// Apply to `value`. One of the other kind becomes null, the diff
    /// checked but nothing of it applied: a later entry is about to write
    /// the field (measured 8.2.12, 2026-12-30).
    fn apply(&self, value: Bson) -> Result<Bson, CommandError> {
        match (self, value) {
            (SubDiff::Document(diff), Bson::Document(d)) => {
                Ok(Bson::Document(apply_document_diff(d, diff)?))
            }
            (SubDiff::Array(length, entries), Bson::Array(items)) => {
                Ok(Bson::Array(apply_array_diff(items, *length, entries)?))
            }
            _ => {
                self.check()?;
                Ok(Bson::Null)
            }
        }
    }

    /// Check all of the diff, without a value to apply it to.
    fn check(&self) -> Result<(), CommandError> {
        match self {
            SubDiff::Document(diff) => {
                for (_, sub) in diff.subdiffs()? {
                    sub.check()?;
                }
            }
            SubDiff::Array(_, entries) => {
                for (k, v) in entries {
                    if let (_, ArrayEntry::Diff(sub)) = array_entry(k, v)? {
                        sub.check()?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Apply mongod's `$v: 2` document diff to `doc`.
pub(crate) fn apply_diff(doc: Document, diff: &Document) -> Result<Document, CommandError> {
    apply_document_diff(doc, &DocumentDiff::read(diff)?)
}

fn apply_document_diff(doc: Document, diff: &DocumentDiff<'_>) -> Result<Document, CommandError> {
    let updates: HashMap<&str, &Bson> = diff.updates.iter().copied().collect();
    let inserts: HashSet<&str> = diff.inserts.iter().map(|(k, _)| *k).collect();
    let subdiffs: HashMap<&str, SubDiff<'_>> = diff.subdiffs()?.into_iter().collect();
    let mut out = Document::new();
    for (k, v) in doc {
        if diff.deletes.contains(k.as_str()) || inserts.contains(k.as_str()) {
            continue;
        }
        let v = match (updates.get(k.as_str()), subdiffs.get(k.as_str())) {
            (Some(new), _) => (*new).clone(),
            (None, Some(sub)) => sub.apply(v)?,
            (None, None) => v,
        };
        out.insert(k, v);
    }
    for (k, v) in diff.updates.iter().chain(&diff.inserts) {
        if !out.contains_key(*k) {
            out.insert(*k, (*v).clone());
        }
    }
    Ok(out)
}

/// What an array diff does to one element.
enum ArrayEntry<'a> {
    Value(&'a Bson),
    Diff(SubDiff<'a>),
}

/// Read an array diff's entry, `u<index>` or `s<index>` (mongod 8.2.11's
/// rules and codes).
fn array_entry<'a>(k: &str, v: &'a Bson) -> Result<(usize, ArrayEntry<'a>), CommandError> {
    if k.len() < 2 {
        return Err(error(
            4770521,
            format!("expected field name to be at least two characters long, but found: {k}"),
        ));
    }
    // The index is what follows the first BYTE. mongod's message for a
    // key that starts with a longer character quotes the rest of it,
    // which is not UTF-8; a reply here is, so that part reads U+FFFD.
    let (kind, rest) = (k.as_bytes()[0], &k.as_bytes()[1..]);
    let idx = array_index(rest).ok_or_else(|| {
        error(
            4770512,
            format!("Expected integer but got {}", String::from_utf8_lossy(rest)),
        )
    })?;
    if !matches!(kind, b'u' | b's') {
        return Err(error(
            4770502,
            format!(
                "Expected either 'u' (update) or 's' (sub diff) at index {idx} but got {k}: {}",
                render(v)
            ),
        ));
    }
    let entry = match (kind, v) {
        (b'u', _) => ArrayEntry::Value(v),
        (_, Bson::Document(d)) => ArrayEntry::Diff(SubDiff::read(d)?),
        _ => {
            return Err(error(
                4770501,
                format!(
                    "expected sub diff at index {idx} but got {k}: {}",
                    render(v)
                ),
            ))
        }
    };
    Ok((idx, entry))
}

/// Apply an array diff's entries, after its new length.
fn apply_array_diff(
    mut items: Vec<Bson>,
    length: Option<usize>,
    entries: &[(&str, &Bson)],
) -> Result<Vec<Bson>, CommandError> {
    if let Some(len) = length {
        items.truncate(len);
        pad_with_nulls(&mut items, len)?;
    }
    for (k, v) in entries {
        let (idx, entry) = array_entry(k, v)?;
        if length.is_some_and(|len| idx >= len) {
            return Err(error(
                12495901,
                "array diff update index exceeds resize value",
            ));
        }
        pad_with_nulls(&mut items, idx + 1)?;
        items[idx] = match entry {
            ArrayEntry::Value(new) => new.clone(),
            ArrayEntry::Diff(sub) => sub.apply(std::mem::replace(&mut items[idx], Bson::Null))?,
        };
    }
    Ok(items)
}

/// The index in an array diff's key: decimal digits that make a 32-bit
/// unsigned number (measured 8.2.12, 2026-12-30: 4294967295 is one,
/// 4294967296 is not, and neither are `+1` and ` 1`).
fn array_index(digits: &[u8]) -> Option<usize> {
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let n: u32 = std::str::from_utf8(digits).ok()?.parse().ok()?;
    Some(n as usize)
}

/// Grow `items` to `len` with nulls, as an array diff that writes past the
/// end does -- unless the nulls alone would make a document past 16 MB,
/// which is refused before any is made: nine bytes of diff ask for up to
/// 4,294,967,295 of them. mongod builds the array first, and fails on its
/// size, or on its 125 MB buffer (measured 8.2.12, 2026-12-30).
fn pad_with_nulls(items: &mut Vec<Bson>, len: usize) -> Result<(), CommandError> {
    const MAX_DOCUMENT: usize = 16 * 1024 * 1024;
    const MAX_BUFFER: usize = 125 * 1024 * 1024;
    if len <= items.len() {
        return Ok(());
    }
    // A null is its type, its index in decimal and a NUL.
    let (mut bytes, mut from, mut digits) = (0usize, 0usize, 1usize);
    while from < len {
        let to = len.min(10usize.pow(digits as u32));
        bytes += (to - from.max(items.len()).min(to)) * (digits + 2);
        (from, digits) = (to, digits + 1);
    }
    if bytes > MAX_BUFFER {
        return Err(error(
            13548,
            format!(
                "BufBuilder attempted to grow() to {} bytes, past the 125MB limit.",
                MAX_BUFFER + 1
            ),
        ));
    }
    if bytes > MAX_DOCUMENT {
        return Err(error(
            10334,
            format!("Resulting document after update is larger than {MAX_DOCUMENT}"),
        ));
    }
    items.resize(len, Bson::Null);
    Ok(())
}

/// `importCollectionOplogEntry`'s IDL parse, as mongod 8.2.11 reports it
/// (measured 2026-11-29): each field's type in the entry's order, then the
/// first missing required field in name order.
fn parse_import_collection(o: &Document) -> Result<(), CommandError> {
    const FIELDS: &[(&str, &str)] = &[
        ("catalogEntry", "object"),
        ("dataSize", "long"),
        ("dryRun", "bool"),
        ("importCollection", "string"),
        ("importUUID", "uuid"),
        ("numRecords", "long"),
        ("storageMetadata", "object"),
    ];
    for (k, v) in o {
        let Some((_, want)) = FIELDS.iter().find(|(f, _)| f == k) else {
            continue;
        };
        if *want == "uuid" {
            if let Bson::Binary(b) = v {
                if b.subtype != bson::spec::BinarySubtype::Uuid {
                    let sub = match b.subtype {
                        bson::spec::BinarySubtype::Generic => "general".to_string(),
                        bson::spec::BinarySubtype::Function => "function".to_string(),
                        bson::spec::BinarySubtype::BinaryOld => "binary (old)".to_string(),
                        bson::spec::BinarySubtype::UuidOld => "uuid (old)".to_string(),
                        bson::spec::BinarySubtype::Md5 => "MD5".to_string(),
                        other => format!("{}", u8::from(other)),
                    };
                    return Err(error(
                        14,
                        format!(
                            "BSON field 'importCollectionOplogEntry.{k}' is the wrong binData \
                             type '{sub}', expected type 'UUID'"
                        ),
                    ));
                }
                if b.bytes.len() != 16 {
                    return Err(error(
                        207,
                        "uuid must be a 16-byte binary field with UUID (4) subtype",
                    ));
                }
                continue;
            }
        }
        let ok = match *want {
            "object" => matches!(v, Bson::Document(_)),
            "long" => matches!(v, Bson::Int64(_)),
            "bool" => matches!(v, Bson::Boolean(_)),
            _ => matches!(v, Bson::String(_)),
        };
        if !ok {
            let want = if *want == "uuid" { "binData" } else { want };
            return Err(error(
                14,
                format!(
                    "BSON field 'importCollectionOplogEntry.{k}' is the wrong type '{}', \
                     expected type '{want}'",
                    type_name(v)
                ),
            ));
        }
    }
    if let Some((f, _)) = FIELDS.iter().find(|(f, _)| !o.contains_key(*f)) {
        return Err(error(
            40414,
            format!("BSON field 'importCollectionOplogEntry.{f}' is missing but a required field"),
        ));
    }
    Ok(())
}
