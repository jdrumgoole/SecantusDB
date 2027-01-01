//! The CRUD write/count command family: `insert`, `update`, `delete`, `count`.
//!
//! Faithful ports of `commands.py::_insert` / `_update` / `_delete` / `_count`,
//! scoped to the paths that map onto the current `secantus-storage` signatures.
//! (`find` lives in the sibling `find` module.)
//!
//! `insert` enforces a collection `validator` (code 121) unless
//! `bypassDocumentValidation` / `validationAction: warn|off`. Pipeline-form `u`
//! applies via `Storage::update_matching_pipeline`; positional operators (`$` /
//! `$[]` / `$[ident]`) + `arrayFilters` via `Storage::update_matching_array_filters`;
//! `let` + `collation` thread through update / delete / count (collation forces a
//! COLLSCAN; non-ASCII / numericOrdering collation → `BadValue`).
//!
//! `writeConcern` validation (malformed `w` / `j` / `wtimeout`) runs in `dispatch`
//! before the handler (`validate_write_concern`), and `writeConcernError`
//! attachment for a satisfiable-but-too-wide `w > 1` is added after
//! (`attach_write_concern_error`). `validator` enforcement runs on `insert` (here)
//! and on `update` / replace (the validator is read here and threaded into the
//! storage update to check the post-apply doc).
//!
//! A direct write to `local.oplog.rs` is refused in `dispatch` as mongod
//! refuses it (`oplog_write_refusal`, code 73), and one to
//! `admin.system.users` with code 13 (`reject_synthetic_view_write`); reads on a user view (`find` / `aggregate` / `count`) resolve the
//! view's `viewOn` + pipeline in the aggregate/find command layer
//! (`aggregate::resolve_view`).

use bson::{doc, Bson, Document};
use secantus_core::vars::Vars;

/// The `errInfo` body for a failed document validation: `failingDocumentId`
/// (when the doc has an `_id`) plus mongod's explanation of every rule it broke
/// (`validation_errors`). Shared with `findandmodify`.
pub(crate) fn validation_error_info(validator: &Document, doc: &Document) -> Document {
    // A validator is evaluated where no interrupt reaches it (RM-313).
    let _opaque = secantus_core::deadline::opaque();
    let mut info = Document::new();
    if let Some(id) = doc.get("_id") {
        info.insert("failingDocumentId", id.clone());
    }
    let explained = match unexplained_clause(validator) {
        Some(clause) => Err(format!(
            "Cannot generate validation error details: no annotation found for expression {}",
            crate::request_dump::value(&Bson::Document(clause))
        )),
        None => crate::validation_errors::explain(&as_explained(validator), doc)
            .map(|details| as_specified(details, validator)),
    };
    match explained {
        Ok(details) => {
            info.insert("details", details);
        }
        // mongod still refuses the write, and says why it cannot explain.
        Err(errmsg) => {
            info.insert("note", "failed to generate document validation error");
            info.insert(
                "details",
                doc! {"code": 4994600, "codeName": "Location4994600", "errmsg": errmsg},
            );
        }
    }
    info
}

/// `validator` with each reference a field is given (`{owner: DBRef(...)}`)
/// written as the equality it is, and a `$sampleRate`, which a validator only
/// has at 0 or 1, as the constant it is.
fn as_explained(validator: &Document) -> Document {
    validator
        .iter()
        .map(|(key, value)| {
            if key == "$sampleRate" && !validator.contains_key("$expr") {
                return ("$expr".to_string(), sampled(value));
            }
            let value = match value {
                Bson::Document(d) if !key.starts_with('$') && secantus_core::query::is_dbref(d) => {
                    Bson::Document(doc! {"$eq": value.clone()})
                }
                Bson::Array(clauses) if matches!(key.as_str(), "$and" | "$or" | "$nor") => {
                    Bson::Array(
                        clauses
                            .iter()
                            .map(|clause| match clause {
                                Bson::Document(d) => Bson::Document(as_explained(d)),
                                other => other.clone(),
                            })
                            .collect(),
                    )
                }
                other => other.clone(),
            };
            (key.clone(), value)
        })
        .collect()
}

/// The constant a `$sampleRate` of 0 or 1 is, as an expression that holds it.
fn sampled(rate: &Bson) -> Bson {
    Bson::Document(doc! {"$ne": [{"$literal": rate.clone()}, {"$literal": 0}]})
}

/// The rate of a `$sampleRate` that [`sampled`] wrote, from the `specifiedAs`
/// of its `$expr`.
fn rate_of(specified: &Bson) -> Option<Bson> {
    let expr = specified.as_document()?.get("$expr")?;
    let rate = expr.as_document()?.get_array("$ne").ok()?.first()?;
    let rate = rate.as_document()?.get("$literal")?;
    (*expr == sampled(rate)).then(|| rate.clone())
}

/// `details` with each `specifiedAs` that [`as_explained`] rewrote back as
/// `validator` has it.
fn as_specified(details: Document, validator: &Document) -> Document {
    fn holds(validator: &Document, path: &str, reference: &Bson) -> bool {
        validator.iter().any(|(key, value)| match value {
            Bson::Array(clauses) if key.starts_with('$') => clauses
                .iter()
                .filter_map(Bson::as_document)
                .any(|clause| holds(clause, path, reference)),
            _ => key == path && value == reference,
        })
    }
    fn restore(value: Bson, validator: &Document) -> Bson {
        match value {
            Bson::Document(d) => Bson::Document(as_specified(d, validator)),
            Bson::Array(items) => {
                Bson::Array(items.into_iter().map(|v| restore(v, validator)).collect())
            }
            other => other,
        }
    }
    let rate = details.get("specifiedAs").and_then(rate_of);
    details
        .into_iter()
        .map(|(key, value)| {
            if let Some(rate) = &rate {
                match key.as_str() {
                    "operatorName" => return (key, "$sampleRate".into()),
                    "specifiedAs" => return (key, doc! {"$sampleRate": rate.clone()}.into()),
                    _ => {}
                }
            }
            if key == "specifiedAs" {
                let bare = value.as_document().and_then(|spec| {
                    let (path, test) = spec.iter().next().filter(|_| spec.len() == 1)?;
                    let reference = test.as_document()?.get("$eq")?;
                    holds(validator, path, reference)
                        .then(|| Bson::Document(doc! {path: reference.clone()}))
                });
                return (key, bare.unwrap_or(value));
            }
            let value = match key.as_str() {
                "consideredValue" | "consideredValues" | "failingDocumentId" => value,
                _ => restore(value, validator),
            };
            (key, value)
        })
        .collect()
}

/// The first test of a DBRef's field in `validator`, as mongod parses it: it
/// refuses the document and cannot explain why (measured 8.2.11, 2026-12-30).
fn unexplained_clause(validator: &Document) -> Option<Document> {
    validator.iter().find_map(|(key, value)| match value {
        _ if secantus_core::query::is_reference_field(key) => Some(secantus_core::on_path(
            key,
            doc! {"$eq": value.clone()}.into(),
        )),
        Bson::Array(clauses) if matches!(key.as_str(), "$and" | "$or" | "$nor") => clauses
            .iter()
            .filter_map(Bson::as_document)
            .find_map(unexplained_clause),
        _ => None,
    })
}

/// The refusal of a document that fails `validator`: its message and its
/// `errInfo`. A bucket's own check says what is wrong and shows the bucket.
pub(crate) fn validation_report(validator: &Document, doc: &Document) -> (String, Document) {
    match secantus_core::buckets::strict_verdict(validator, doc, &crate::request_dump::value) {
        Some(Some(why)) => (why, doc.clone()),
        _ => (
            "Document failed validation".to_string(),
            validation_error_info(validator, doc),
        ),
    }
}

/// [`validation_report`] when `doc` does fail `validator`.
pub(crate) fn validation_failure(
    validator: &Document,
    doc: &Document,
) -> Option<(String, Document)> {
    // A validator no interrupt reaches (RM-313).
    let _opaque = secantus_core::deadline::opaque();
    match secantus_core::buckets::strict_verdict(validator, doc, &crate::request_dump::value) {
        Some(verdict) => verdict.map(|why| (why, doc.clone())),
        None if secantus_core::query::matches(doc, validator, &Vars::new(), None)
            .unwrap_or(true) =>
        {
            None
        }
        None => Some(validation_report(validator, doc)),
    }
}

/// How mongod opens the failure of a whole time-series insert.
pub(crate) const TS_INSERT_FAILED: &str = "time-series insert failed: ";

/// What an insert holds its documents to.
struct InsertChecks {
    validator: Option<Document>,
    /// The time field, for an insert into a time-series collection's buckets.
    bucket_time: Option<String>,
    /// Whether a bucket is looked at only for the time it is stored under.
    key_only: bool,
}

impl InsertChecks {
    fn any(&self) -> bool {
        self.validator.is_some() || self.bucket_time.is_some()
    }

    /// Tell the bucket catalog of a bucket whose time an ObjectId cannot
    /// hold: mongod reads the collection's dates otherwise from then on.
    fn note_date(&self, raw: &[u8], db: &str, coll: &str, storage: &dyn crate::Storage) {
        let Some(time) = &self.bucket_time else {
            return;
        };
        let start = bson::RawDocument::from_bytes(raw)
            .ok()
            .and_then(|d| d.get_document("control").ok()?.get_document("min").ok())
            .and_then(|min| min.get_datetime(time).ok())
            .map(|t| t.timestamp_millis().div_euclid(1000));
        // A bucket with no such date, stored unvalidated, says nothing.
        if start.is_some_and(|s| !(0..=0x7FFF_FFFF).contains(&s)) {
            if let (Some(catalog), Ok(uuid)) =
                (storage.open_buckets(), storage.collection_uuid(db, coll))
            {
                catalog.set_extended(&uuid);
            }
        }
    }

    /// The write error `d` earns, if it may not be stored.
    fn refusal(&self, d: &Document, index: usize) -> Option<Document> {
        let index = index as i32;
        if let Some((code, why)) = self
            .bucket_time
            .as_ref()
            .filter(|_| self.key_only)
            .and_then(|t| secantus_core::buckets::key_problem(d, t))
        {
            return Some(doc! {"index": index, "code": code, "errmsg": why});
        }
        let validator = self.validator.as_ref()?;
        // A bucket is checked by its `_id`, which an insert gives a document
        // without one first.
        let with_id = (secantus_core::buckets::is_strict(validator) && !d.contains_key("_id"))
            .then(|| {
                let mut out = doc! {"_id": bson::oid::ObjectId::new()};
                out.extend(d.clone());
                out
            });
        let (errmsg, info) = validation_failure(validator, with_id.as_ref().unwrap_or(d))?;
        Some(doc! {"index": index, "code": 121, "errmsg": errmsg, "errInfo": info})
    }
}

use crate::argtypes;
use crate::run_counts;
use crate::util::{as_i64, bool_field, coll_arg, command_error, doc_field, write_error};
use crate::{CommandContext, CommandError, HandlerResult, StorageError, UpdateOutcome};

/// `$read`'s result, unless it failed as its plan was chosen or run: that is
/// the statement's write error, and nothing is written (RM-937). The write's
/// own read may not fail in its turn: it runs an `$expr` after the filter's
/// other clauses, and so on fewer documents than the plan does. Used in the
/// loop over a command's statements.
macro_rules! unless_read_fails {
    ($read:expr, $index:expr, $command:expr, $errors:expr, $ordered:expr $(,)?) => {
        match $read {
            Err(
                e @ (StorageError::Planner { .. } | StorageError::WriteError { exec: true, .. }),
            ) => {
                $errors.push(Bson::Document(write_error($index, e, $command)));
                if $ordered {
                    break;
                }
                continue;
            }
            other => other,
        }
    };
}

/// The locks the `n` pre-images a statement's write stored took, when
/// `db.coll` records them; a transaction's are its own (RM-976).
fn pre_image_rounds(storage: &dyn crate::Storage, db: &str, coll: &str, n: usize) {
    if n == 0 || crate::lock_manager::in_transaction_command() {
        return;
    }
    if storage.records_pre_images(db, coll).unwrap_or(false) {
        // The write has stored them; a deadline spent here is the
        // statement's to report at its next interrupt point.
        let _ = crate::lock_manager::pre_image_rounds(n, crate::session::in_retryable_statement());
    }
}

/// The lock rounds mongod's `insertBatchAndHandleErrors` takes after a
/// batch of several documents failed as one: it inserts them again a
/// document at a time, in a round that holds its locks while documents
/// succeed and ends at the one that fails; an unordered batch opens a new
/// round for the documents after it (measured 8.2.11, 2026-11-27: two rounds
/// for `[a, dup, b]` ordered, three unordered, two for `[a, b, dup]`
/// either way). The batch's first attempt is the command's own round. Each
/// round takes a flow control ticket, as any write round. A retryable
/// write's documents each write the session's row in their own unit of
/// work, under the round's locks; the command writes the last one itself.
fn retry_rounds(
    db: &str,
    coll: &str,
    batch: usize,
    (inserted, errors): (usize, &[Document]),
    ordered: bool,
) {
    let rounds = insert_retry_rounds(batch, errors, ordered);
    if rounds == 0 {
        return;
    }
    drop(crate::lock_manager::write_rounds(db, coll, rounds));
    for _ in 1..inserted {
        // Nothing outside a retryable write; a spent deadline shows on the
        // command's own round, which takes the same locks.
        if crate::lock_manager::held_write_round("config", "transactions").is_err() {
            break;
        }
    }
}

/// How many one-document-at-a-time rounds [`retry_rounds`] takes for a
/// storage batch of `batch` documents that failed at `errors`' indices.
fn insert_retry_rounds(batch: usize, errors: &[Document], ordered: bool) -> usize {
    if batch < 2 || errors.is_empty() {
        return 0;
    }
    if ordered {
        return 1;
    }
    // A failure before the batch's last document starts another round.
    let last = (batch - 1) as i64;
    1 + errors
        .iter()
        .filter(|e| e.get("index").and_then(as_i64).is_some_and(|i| i < last))
        .count()
}

/// Build the `insert` reply from storage's outcome: remap storage's
/// surviving-subset indices back to their original `documents` positions and
/// prepend the command-layer pre-check errors. Shared by the decoded and the
/// raw-BSON write paths.
fn insert_reply(
    inserted: usize,
    errors: Vec<Document>,
    pre_errors: Vec<Document>,
    survivor_to_orig: &[usize],
    ordered: bool,
) -> HandlerResult {
    let mut reply = doc! { "n": inserted as i32, "ok": 1.0 };
    // In an ordered batch a storage error (a duplicate key, say) stopped the
    // batch before the pre-check failure further on was ever reached.
    let pre_errors = if ordered && !errors.is_empty() {
        Vec::new()
    } else {
        pre_errors
    };
    if !pre_errors.is_empty() || !errors.is_empty() {
        let mut write_errors: Vec<Bson> = pre_errors.into_iter().map(Bson::Document).collect();
        for mut err in errors {
            if let Some(local) = err.get("index").and_then(as_i64) {
                let orig = survivor_to_orig
                    .get(local as usize)
                    .copied()
                    .unwrap_or(local as usize);
                err.insert("index", orig as i32);
            }
            write_errors.push(Bson::Document(err));
        }
        // By position in the batch, whichever check caught each.
        write_errors.sort_by_key(|e| {
            e.as_document()
                .and_then(|d| d.get("index"))
                .and_then(as_i64)
                .unwrap_or(0)
        });
        reply.insert("writeErrors", write_errors);
    }
    Ok(reply)
}

/// An `_id` of a type mongod cannot hold: 53 `InvalidIdField`, measured
/// 8.2.11 (2026-10-10) for an array and a regex. Both were stored.
fn id_type_error(index: usize, type_name: &str) -> Document {
    doc! {
        "index": index as i32,
        "code": 53,
        "errmsg": format!("The '_id' value cannot be of type {type_name}"),
    }
}

/// The first `$`-prefixed field name inside an `_id` document, at any depth
/// and through arrays, in document order. A DBRef's `$ref` / `$id` / `$db`
/// are allowed where the document has both `$ref` and `$id`. Measured 8.2.11
/// (2026-10-12): `{_id: {a: {$b: 1}}}` is refused for `$b`, and
/// `{_id: {x: 1, $y: 2}}` for `$y`. Only the top level was looked at, and the
/// name reported was the document's first key.
fn id_dollar_field(id: &Document) -> Option<String> {
    fn within(value: &Bson) -> Option<String> {
        match value {
            Bson::Document(d) => id_dollar_field(d),
            Bson::Array(items) => items.iter().find_map(within),
            _ => None,
        }
    }
    let dbref = id.contains_key("$ref") && id.contains_key("$id");
    for (key, value) in id {
        let reference = dbref && matches!(key.as_str(), "$ref" | "$id" | "$db");
        if key.starts_with('$') && !reference {
            return Some(key.clone());
        }
        if let Some(found) = within(value) {
            return Some(found);
        }
    }
    None
}

fn id_dollar_error(index: usize, field: &str) -> Document {
    doc! {
        "index": index as i32,
        "code": 52,
        "errmsg": format!(
            "_id fields may not contain '$'-prefixed fields: {field} is not valid for storage."
        ),
    }
}

/// The deepest a stored document may nest, the document itself counting as
/// one. mongod refuses an insert past it with 15 (measured 8.2.11,
/// 2026-10-12); these were stored.
const MAX_NESTING_DEPTH: usize = secantus_core::depth::MAX_STORED;

/// A document nested to the limit holds at least this many bytes: eight for
/// each level. A shorter one is not walked.
const DEEP_DOCUMENT_BYTES: usize = MAX_NESTING_DEPTH * 8;

fn raw_too_deep(value: bson::RawBsonRef<'_>, above: usize) -> bool {
    match value {
        bson::RawBsonRef::Document(d) => {
            // An empty one takes no level (`secantus_core::depth`).
            (above >= MAX_NESTING_DEPTH && d.iter().next().is_some())
                || d.iter().flatten().any(|(_, v)| raw_too_deep(v, above + 1))
        }
        bson::RawBsonRef::Array(a) => {
            (above >= MAX_NESTING_DEPTH && a.into_iter().next().is_some())
                || a.into_iter().flatten().any(|v| raw_too_deep(v, above + 1))
        }
        _ => false,
    }
}

/// What `insert` refuses about a document before it reaches storage: an
/// `_id` of a type mongod cannot hold, a `$`-prefixed field inside an `_id`
/// document, nesting past the limit. For the stages that insert (`$out`,
/// `$merge`), which do not go through the command.
pub(crate) fn insert_document_error(d: &Document) -> Option<(i32, String)> {
    let text = |e: Document| {
        (
            e.get_i32("code").unwrap_or(2),
            e.get_str("errmsg").unwrap_or_default().to_string(),
        )
    };
    match d.get("_id") {
        Some(Bson::Array(_)) => return Some(text(id_type_error(0, "array"))),
        Some(Bson::RegularExpression(_)) => return Some(text(id_type_error(0, "regex"))),
        Some(Bson::Document(id)) => {
            if let Some(field) = id_dollar_field(id) {
                return Some(text(id_dollar_error(0, &field)));
            }
        }
        _ => {}
    }
    secantus_core::depth::exceeds_stored(d).then(|| text(too_deep_error(0)))
}

fn too_deep_error(index: usize) -> Document {
    doc! {
        "index": index as i32,
        "code": 15,
        "errmsg": format!(
            "cannot insert document because it exceeds {MAX_NESTING_DEPTH} levels of nesting"
        ),
    }
}

/// The `_id` and nesting pre-checks run over raw BSON (no full decode): an
/// `_id` mongod cannot hold, a `$`-prefixed field inside an `_id` document,
/// a document nested past the limit.
fn raw_document_error(raw: &[u8], index: usize) -> Option<Document> {
    let rd = bson::RawDocument::from_bytes(raw).ok()?;
    match rd.get("_id") {
        Ok(Some(bson::RawBsonRef::Document(idd))) => {
            if let Some(field) = Document::try_from(idd)
                .ok()
                .and_then(|id| id_dollar_field(&id))
            {
                return Some(id_dollar_error(index, &field));
            }
        }
        Ok(Some(bson::RawBsonRef::Array(_))) => return Some(id_type_error(index, "array")),
        Ok(Some(bson::RawBsonRef::RegularExpression(_))) => {
            return Some(id_type_error(index, "regex"))
        }
        _ => {}
    }
    if raw.len() >= DEEP_DOCUMENT_BYTES && raw_too_deep(bson::RawBsonRef::Document(rd), 0) {
        return Some(too_deep_error(index));
    }
    None
}

/// A double as C's `%g` writes it: six significant digits, trailing zeros
/// dropped, an exponent below 1e-4 and from 1e+6. mongod prints a `limit` it
/// refuses this way: `2.14748e+09`, `1e+06`, `0.1`.
pub(crate) fn fmt_g(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return (if x > 0.0 { "inf" } else { "-inf" }).to_string();
    }
    if x == 0.0 {
        return "0".to_string();
    }
    let trim = |s: &str| {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s.to_string()
        }
    };
    let rounded = format!("{x:.5e}");
    let (mantissa, exp) = rounded.split_once('e').unwrap_or((&rounded, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if (-4..6).contains(&exp) {
        trim(&format!("{x:.*}", (5 - exp) as usize))
    } else {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exp.abs())
    }
}

/// A delete statement's `limit`: 0 removes every match and 1 the first.
/// Any other number is refused, written as `%g` writes it; a value that is
/// not a number reads as before.
fn delete_limit(value: Option<&Bson>) -> Result<usize, CommandError> {
    let number = match value {
        Some(Bson::Int32(n)) => f64::from(*n),
        Some(Bson::Int64(n)) => *n as f64,
        Some(Bson::Double(n)) => *n,
        Some(Bson::Decimal128(n)) => n.to_string().parse().unwrap_or(f64::NAN),
        other => other.and_then(as_i64).unwrap_or(0) as f64,
    };
    if number == 0.0 {
        Ok(0)
    } else if number == 1.0 {
        Ok(1)
    } else {
        Err(CommandError::new(
            9,
            "FailedToParse",
            format!(
                "The limit field in delete objects must be 0 or 1. Got {}",
                fmt_g(number)
            ),
        ))
    }
}

/// What mongod refuses about an `insert` or `delete` command's own fields
/// before it runs anything, reading the fields in the order the command has
/// them: an unknown field, a wrong type, a statement that is not a document
/// or lacks `q` or `limit`, a `limit` that is not 0 or 1. Measured 8.2.11,
/// 2026-10-12. Each was accepted before, and for `delete` that meant a
/// statement with no `limit` removed every matching document, and the
/// statements ahead of a bad one were applied.
///
/// `in_sequence` says the statements arrived in a document sequence of the
/// message and are not in the command body.
fn write_command_problem(doc: &Document, command: &str, in_sequence: bool) -> Option<CommandError> {
    const INSERT_FIELDS: &[&str] = &[
        "documents",
        "ordered",
        "bypassDocumentValidation",
        "stmtIds",
        "encryptionInformation",
        "bypassEmptyTsReplacement",
        "collectionUUID",
        "rawData",
    ];
    const DELETE_FIELDS: &[&str] = &[
        "deletes",
        "ordered",
        "bypassDocumentValidation",
        "let",
        "stmtIds",
        "encryptionInformation",
        "bypassEmptyTsReplacement",
        "runtimeConstants",
        "legacyRuntimeConstants",
        "collectionUUID",
        "rawData",
    ];
    const DELETE_STATEMENT_FIELDS: &[&str] = &["q", "limit", "collation", "hint", "sampleId"];
    let (array, known) = if command == "insert" {
        ("documents", INSERT_FIELDS)
    } else {
        ("deletes", DELETE_FIELDS)
    };
    let wrong_type = |path: String, value: &Bson, expected: &str| {
        CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field '{path}' is the wrong type '{}', expected type '{expected}'",
                secantus_core::query::bson_type_name(value)
            ),
        )
    };
    let missing = |path: String| {
        CommandError::new(
            40414,
            "IDLFailedToParse",
            format!("BSON field '{path}' is missing but a required field"),
        )
    };
    let unknown = |path: String| {
        CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field '{path}' is an unknown field."),
        )
    };
    let statement_problem = |statement: &Document| -> Option<CommandError> {
        for (key, value) in statement {
            match key.as_str() {
                "q" if !matches!(value, Bson::Null | Bson::Document(_)) => {
                    return Some(wrong_type("delete.deletes.q".to_string(), value, "object"))
                }
                "collation" if !matches!(value, Bson::Null | Bson::Document(_)) => {
                    return Some(wrong_type(
                        "delete.deletes.collation".to_string(),
                        value,
                        "object",
                    ))
                }
                "hint" if !matches!(value, Bson::String(_) | Bson::Document(_)) => {
                    return Some(CommandError::new(
                        9,
                        "FailedToParse",
                        "Hint must be a string or an object",
                    ))
                }
                "sampleId" if !matches!(value, Bson::Null | Bson::Binary(_)) => {
                    return Some(wrong_type(
                        "delete.deletes.sampleId".to_string(),
                        value,
                        "binData",
                    ))
                }
                name if !name.starts_with('$') && !DELETE_STATEMENT_FIELDS.contains(&name) => {
                    return Some(unknown(format!("delete.deletes.{name}")))
                }
                _ => {}
            }
        }
        if !statement.contains_key("limit") {
            return Some(missing("delete.deletes.limit".to_string()));
        }
        if matches!(statement.get("q"), None | Some(Bson::Null)) {
            return Some(missing("delete.deletes.q".to_string()));
        }
        delete_limit(statement.get("limit")).err()
    };
    let mut given = in_sequence;
    for (key, value) in doc {
        match key.as_str() {
            name if name == command || name.starts_with('$') => {}
            name if name == array => match value {
                Bson::Null => {}
                Bson::Array(items) => {
                    given = true;
                    for (index, item) in items.iter().enumerate() {
                        match item {
                            // A null among them is no statement at all.
                            Bson::Null => {}
                            Bson::Document(statement) => {
                                if command == "delete" {
                                    if let Some(problem) = statement_problem(statement) {
                                        return Some(problem);
                                    }
                                }
                            }
                            other => {
                                return Some(wrong_type(
                                    format!("{command}.{array}.{index}"),
                                    other,
                                    "object",
                                ))
                            }
                        }
                    }
                }
                other => return Some(wrong_type(format!("{command}.{array}"), other, "array")),
            },
            "ordered" => {
                if let Err(e) =
                    argtypes::require_bool_field(doc, "ordered", &format!("{command}.ordered"))
                {
                    return Some(e);
                }
            }
            "bypassDocumentValidation" => {
                if let Err(e) = argtypes::require_bool_or_number(
                    doc,
                    "bypassDocumentValidation",
                    &format!("{command}.bypassDocumentValidation"),
                ) {
                    return Some(e);
                }
            }
            "bypassEmptyTsReplacement" => {
                if let Some(e) = empty_ts_flag_problem(doc) {
                    return Some(e);
                }
            }
            "stmtId" | "stmtIds" => {
                if let Some(e) = statement_id_type_problem(command, key, value) {
                    return Some(e);
                }
            }
            "let" if command == "delete" => {
                if !matches!(value, Bson::Null | Bson::Document(_)) {
                    return Some(wrong_type("delete.let".to_string(), value, "object"));
                }
            }
            "isTimeseriesNamespace" => {
                if matches!(value, Bson::Boolean(true)) {
                    return Some(CommandError::new(
                        5916400,
                        "Location5916400",
                        "'isTimeseriesNamespace' parameter can only be set when the request is \
                         sent on system.buckets namespace",
                    ));
                }
            }
            "encryptionInformation" => {
                if matches!(value, Bson::Document(e) if !e.contains_key("schema")) {
                    return Some(missing(format!("{command}.encryptionInformation.schema")));
                }
            }
            name => {
                if !known.contains(&name) && !argtypes::is_generic_field(name) {
                    return Some(unknown(format!("{command}.{name}")));
                }
            }
        }
    }
    if !given {
        return Some(missing(format!("{command}.{array}")));
    }
    None
}

/// The IDL types of a write's statement ids: `stmtId` is an int and
/// `stmtIds` an array of ints, a null being no value (mongod 8.2.11 names
/// an `Int64` or a double `'long'` / `'double'`, expected `'int'`).
fn statement_id_type_problem(command: &str, key: &str, value: &Bson) -> Option<CommandError> {
    let wrong = |path: String, v: &Bson, expected: &str| {
        Some(CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field '{path}' is the wrong type '{}', expected type '{expected}'",
                secantus_core::query::bson_type_name(v)
            ),
        ))
    };
    match (key, value) {
        (_, Bson::Null) | ("stmtId", Bson::Int32(_)) => None,
        ("stmtId", other) => wrong(format!("{command}.stmtId"), other, "int"),
        ("stmtIds", Bson::Array(ids)) => ids.iter().enumerate().find_map(|(i, id)| match id {
            Bson::Null | Bson::Int32(_) => None,
            other => wrong(format!("{command}.stmtIds.{i}"), other, "int"),
        }),
        (_, other) => wrong(format!("{command}.stmtIds"), other, "array"),
    }
}

/// mongod's `checkOpCountForCommand` on the statement ids of an `insert`,
/// `update` or `delete` that parsed: `stmtIds` must name one id per
/// statement (16), and may not come with `stmtId` (72), checked in that
/// order. Both messages go on to quote the ids and the whole command as
/// mongod serialises it (`request_dump`). mongod checks this on every
/// write, in a session or not; this server checked it only on a retryable
/// write, and in the first sentence (RM-087, measured 8.2.11 2026-11-09).
/// `statements` gives the statements, nulls dropped, for the message only.
fn statement_id_problem(
    command: &str,
    doc: &Document,
    count: usize,
    statements: impl FnOnce() -> Vec<Bson>,
) -> Option<CommandError> {
    let ids = crate::request_dump::statement_id_list(doc)?;
    let dump =
        |statements: Vec<Bson>| crate::request_dump::write_command(command, doc, &statements);
    if ids.len() != count {
        return Some(CommandError::new(
            16,
            "InvalidLength",
            format!(
                "Number of statement ids must match the number of batch entries. Got {} \
                 statement ids but {count} operations. Statement ids: {}. Write command: {}",
                ids.len(),
                crate::request_dump::object(&doc! { "stmtIds": ids }),
                dump(statements()),
            ),
        ));
    }
    let first = doc.get("stmtId").filter(|v| !matches!(v, Bson::Null))?;
    Some(CommandError::new(
        72,
        "InvalidOptions",
        format!(
            "May not specify both stmtId and stmtIds in write command. Got {}. Write command: {}",
            crate::request_dump::object(&doc! { "stmtId": first.clone(), "stmtIds": ids }),
            dump(statements()),
        ),
    ))
}

/// What mongod refuses when it parses an `insert`, `update` or `delete`,
/// before anything runs: the command's own fields (`write_command_problem`,
/// `update_command_problem`), an empty batch, then its statement ids.
/// `sequence` holds the documents of an insert that arrived as a document
/// sequence. The session layer asks the same question of a retryable write
/// whose statement ids it cannot use, so the two answer alike.
pub(crate) fn write_parse_problem(
    command: &str,
    doc: &Document,
    sequence: Option<&[Vec<u8>]>,
) -> Option<CommandError> {
    let (array, problem) = match command {
        "insert" => (
            "documents",
            write_command_problem(doc, "insert", sequence.is_some()),
        ),
        "update" => (
            "updates",
            argtypes::require_object(doc, "let", "update.let")
                .and_then(|()| argtypes::require_bool_field(doc, "ordered", "update.ordered"))
                .err()
                .or_else(|| update_command_problem(doc)),
        ),
        _ => ("deletes", write_command_problem(doc, "delete", false)),
    };
    if problem.is_some() {
        return problem;
    }
    let count = match sequence {
        Some(raw) if command == "insert" => raw.len(),
        _ => write_statements(doc, array).len(),
    };
    if let Some(e) = batch_size_problem(count) {
        return Some(e);
    }
    statement_id_problem(command, doc, count, || match sequence {
        Some(raw) if command == "insert" => raw
            .iter()
            .filter_map(|b| secantus_core::bsondoc::from_bytes(b).ok())
            .map(Bson::Document)
            .collect(),
        _ => write_statements(doc, array).into_iter().cloned().collect(),
    })
}

/// `bypassEmptyTsReplacement` is a bool on every write command that takes it.
fn empty_ts_flag_problem(doc: &Document) -> Option<CommandError> {
    match doc.get("bypassEmptyTsReplacement") {
        None | Some(Bson::Null) | Some(Bson::Boolean(_)) => None,
        Some(other) => Some(CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "Field 'bypassEmptyTsReplacement' should be a boolean value, but found: {}",
                secantus_core::query::bson_type_name(other)
            ),
        )),
    }
}

/// The documents or statements of a write, without the nulls mongod drops.
pub(crate) fn write_statements<'a>(doc: &'a Document, field: &str) -> Vec<&'a Bson> {
    match doc.get(field) {
        Some(Bson::Array(items)) => items.iter().filter(|v| !matches!(v, Bson::Null)).collect(),
        _ => Vec::new(),
    }
}

/// The most statements one write command may hold.
pub(crate) const MAX_WRITE_BATCH: usize = 100_000;

/// Why a write command of `count` statements is refused, if it is.
pub(crate) fn batch_size_problem(count: usize) -> Option<CommandError> {
    (count == 0 || count > MAX_WRITE_BATCH).then(|| {
        CommandError::new(
            16,
            "InvalidLength",
            format!(
                "Write batch sizes must be between 1 and {MAX_WRITE_BATCH}. Got {count} \
                 operations."
            ),
        )
    })
}

/// Raw-BSON write path: store the client's insert documents verbatim (the byte
/// slices the server handed in un-decoded) without the merge-decode → re-encode
/// → storage-decode round-trip. Only the `_id` `$`-key pre-check runs over every
/// document; a collection `validator` is the one case that forces a per-doc
/// decode-and-match before the bytes go to storage.
/// `doc` with every top-level `Timestamp(0, 0)` replaced by the current one,
/// or `None` when it holds none.
///
/// mongod fills an empty timestamp in a document it is given whole -- an
/// insert, a replacement, an upsert of a replacement -- and only at the top
/// level, and never the `_id`. A `$set` of `Timestamp(0, 0)` stores it as
/// written (measured 8.2.11, 2026-10-12). This server stored it in every case.
pub(crate) fn fill_empty_timestamps(
    doc: &Document,
    storage: &dyn crate::Storage,
) -> Option<Document> {
    let empty = |v: &Bson| matches!(v, Bson::Timestamp(t) if t.time == 0 && t.increment == 0);
    if !doc.iter().any(|(k, v)| k != "_id" && empty(v)) {
        return None;
    }
    let now = Bson::Timestamp(storage.current_cluster_time());
    let mut filled = Document::new();
    for (k, v) in doc {
        let value = if k != "_id" && empty(v) {
            now.clone()
        } else {
            v.clone()
        };
        filled.insert(k.clone(), value);
    }
    Some(filled)
}

/// Does this encoded document hold a top-level `Timestamp(0, 0)` to fill?
fn raw_has_empty_timestamp(raw: &[u8]) -> bool {
    let Ok(doc) = bson::RawDocument::from_bytes(raw) else {
        return false;
    };
    doc.iter().flatten().any(|(k, v)| {
        k != "_id" && matches!(v, bson::RawBsonRef::Timestamp(t) if t.time == 0 && t.increment == 0)
    })
}

fn insert_raw_path(
    db: &str,
    coll: &str,
    raw_docs: Vec<Vec<u8>>,
    ordered: bool,
    checks: &InsertChecks,
    fill_timestamps: bool,
    storage: &dyn crate::Storage,
) -> HandlerResult {
    if let Some(e) = batch_size_problem(raw_docs.len()) {
        return Ok(e.into_reply());
    }
    let mut pre_errors: Vec<Document> = Vec::new();
    let mut surviving: Vec<Vec<u8>> = Vec::new();
    let mut survivor_to_orig: Vec<usize> = Vec::new();
    for (index, raw) in raw_docs.into_iter().enumerate() {
        if let Some(err) = raw_document_error(&raw, index) {
            pre_errors.push(err);
            if ordered {
                break;
            }
            continue;
        }
        if checks.any() {
            // The one case the raw path must decode: match against the validator.
            // Wire-validated BSON always decodes; if it somehow doesn't, fall through
            // and let storage surface the error rather than dropping the doc.
            if let Some(refusal) = secantus_core::bsondoc::from_bytes(&raw[..])
                .ok()
                .and_then(|d| checks.refusal(&d, index))
            {
                pre_errors.push(refusal);
                if ordered {
                    break;
                }
                continue;
            }
        }
        checks.note_date(&raw, db, coll, storage);
        let raw = if fill_timestamps && raw_has_empty_timestamp(&raw) {
            match secantus_core::bsondoc::from_bytes(&raw[..])
                .ok()
                .and_then(|d| fill_empty_timestamps(&d, storage))
            {
                Some(filled) => encode_doc(&filled)?,
                None => raw,
            }
        } else {
            raw
        };
        surviving.push(raw);
        survivor_to_orig.push(index);
    }

    // An ordered batch stops AT the document that failed a pre-check: the
    // documents before it are inserted (mongod 8.2.11 answers `n: 1` for a
    // three-document batch whose second fails its validator). They used to
    // be dropped with it.
    if surviving.is_empty() {
        return Ok(doc! { "n": 0_i32, "ok": 1.0, "writeErrors": bson_array(pre_errors) });
    }
    // A retryable write's inserts name their statements (RM-224).
    storage.set_insert_positions(Some(survivor_to_orig.clone()));
    let batch = surviving.len();
    let inserted = storage.insert(db, coll, surviving, ordered);
    storage.set_insert_positions(None);
    let (inserted, errors) = insert_outcome(storage, (db, coll), batch, ordered, inserted)?;
    retry_rounds(db, coll, batch, (inserted, &errors), ordered);
    insert_reply(inserted, errors, pre_errors, &survivor_to_orig, ordered)
}

/// The filter as mongod's parser meets it up to its first `$text`, and that
/// `$text`'s argument: the parser stops there, with the `$text`'s own fault
/// or its 27, so a fault after it is never reached (RM-1016, measured
/// 8.2.11). `$and` / `$or` / `$nor` keep the entries ahead of the one that
/// holds it. `None` without a `$text`.
pub(crate) fn text_cut(filter: &Document) -> Option<(Document, Bson)> {
    let mut prefix = Document::new();
    for (key, value) in filter {
        match (key.as_str(), value) {
            ("$text", arg) => return Some((prefix, arg.clone())),
            ("$and" | "$or" | "$nor", Bson::Array(entries)) => {
                for (i, entry) in entries.iter().enumerate() {
                    let Bson::Document(d) = entry else { continue };
                    if let Some((inner, arg)) = text_cut(d) {
                        let mut kept: Vec<Bson> = entries[..i].to_vec();
                        if !inner.is_empty() {
                            kept.push(Bson::Document(inner));
                        }
                        if !kept.is_empty() {
                            prefix.insert(key.clone(), Bson::Array(kept));
                        }
                        return Some((prefix, arg));
                    }
                }
                prefix.insert(key.clone(), value.clone());
            }
            _ => {
                prefix.insert(key.clone(), value.clone());
            }
        }
    }
    None
}

/// mongod's parse of a `$text`'s argument, ahead of its search for a text
/// index: `$search` first, then each option's type, then a field it does
/// not know (`TextMatchExpressionBase` parsing; measured 8.2.11,
/// 2026-12-06).
pub(crate) fn text_arg_problem(arg: &Bson) -> Option<(i32, String)> {
    let Bson::Document(arg) = arg else {
        return Some((2, "$text expects an object".into()));
    };
    if crate::text::is_bound(arg) {
        return None;
    }
    let wrong = |field: &str, expected: &str, v: &Bson| {
        Some((
            14,
            format!(
                "\"{field}\" had the wrong type. Expected {expected}, found {}",
                secantus_core::query::bson_type_name(v)
            ),
        ))
    };
    match arg.get("$search") {
        None => return Some((4, "Missing expected field \"$search\"".into())),
        Some(Bson::String(_)) => {}
        Some(v) => return wrong("$search", "string", v),
    }
    if let Some(v) = arg.get("$language") {
        if !matches!(v, Bson::String(_)) {
            return wrong("$language", "string", v);
        }
    }
    for field in ["$caseSensitive", "$diacriticSensitive"] {
        if let Some(v) = arg.get(field) {
            if !matches!(v, Bson::Boolean(_)) {
                return wrong(field, "bool", v);
            }
        }
    }
    let known = [
        "$search",
        "$language",
        "$caseSensitive",
        "$diacriticSensitive",
    ];
    arg.keys()
        .any(|k| !known.contains(&k.as_str()))
        .then(|| (2, "extra fields in $text".into()))
}

/// The fault mongod's parser meets first in a filter that holds a `$text`:
/// one ahead of it, or the `$text`'s own argument's. `None` when neither,
/// and when there is no `$text`.
pub(crate) fn text_parse_problem(filter: &Document) -> Option<(i32, String)> {
    let (prefix, arg) = text_cut(filter)?;
    secantus_core::query::parse_refusal(&prefix).or_else(|| text_arg_problem(&arg))
}

/// [`text_query_problem`] for a `find` or a `distinct`, which mongod parses
/// against the namespace it names, before it resolves a view or a
/// time-series collection: neither is a collection there, so each is named
/// as missing (measured 8.2.11, 2026-12-01).
pub(crate) fn parsed_text_problem(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
    filter: &Document,
) -> Option<(i32, String)> {
    let resolved = storage
        .get_collection_options(db, coll)
        .is_ok_and(|o| o.contains_key("viewOn") || o.contains_key("timeseries"));
    if let Some(problem) = text_parse_problem(filter) {
        return Some(problem);
    }
    if resolved && crate::aggregate::filter_has_text(filter) {
        return Some((
            27,
            format!("text index required for $text query (no such collection '{db}.{coll}')"),
        ));
    }
    text_query_problem(storage, db, coll, filter)
}

/// [`text_query_problem`] for a `count`: of a view or a time-series
/// collection it is the aggregation's, and of a collection that does not
/// exist it is none (the count is 0). A `$text` that parses is refused
/// with 2 when the count has a `hint` (not an empty one) over one of those,
/// but for the explain of a view or a time-series collection, which
/// explains its aggregation (RM-1016, measured 8.2.11, 2026-12-06).
pub(crate) fn count_text_problem(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    hinted: bool,
    explain: bool,
) -> Result<Option<(i32, String)>, CommandError> {
    if let Some(problem) = text_parse_problem(filter) {
        return Ok(Some(problem));
    }
    let resolved = storage
        .get_collection_options(db, coll)
        .is_ok_and(|o| o.contains_key("viewOn") || o.contains_key("timeseries"));
    let exists = storage.collection_exists(db, coll).unwrap_or(false);
    if hinted && (!exists || (resolved && !explain)) && crate::aggregate::filter_has_text(filter) {
        return Ok(Some((2, "text and hint not allowed in same query".into())));
    }
    if resolved {
        let pipeline = [Bson::Document(doc! { "$match": filter.clone() })];
        return crate::aggregate::text_match_problem(storage, db, coll, &pipeline);
    }
    if !exists {
        // No index is looked for, nor the language in it.
        return Ok(crate::text::holds(filter)
            .then(|| {
                crate::text::placed_problem(filter)
                    .or_else(|| crate::text::read_problem(filter, None, None, false))
            })
            .flatten());
    }
    Ok(text_query_problem(storage, db, coll, filter))
}

/// [`text_query_problem`], and what a write does not take beside a `$text`
/// (measured 8.2.11, 2026-12-29). An upsert makes the collection it does not
/// find ahead of parsing its query, so a `$text` finds one with no text index.
pub(crate) fn text_write_problem(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    hint: Option<&Bson>,
    sort: Option<&Document>,
    upsert: bool,
) -> Option<(i32, String)> {
    if let Some(problem) = sort.and_then(|s| crate::text::sort_problem(s, filter)) {
        return Some(problem);
    }
    text_query_problem(storage, db, coll, filter)
        .map(
            |(code, message)| match message.split_once(" (no such collection") {
                Some((made, _)) if upsert && code == 27 => (code, made.to_string()),
                _ => (code, message),
            },
        )
        .or_else(|| crate::text::read_problem(filter, hint, sort, false))
}

/// What mongod's parser refuses in a filter with a `$text`: its argument, a
/// collection with no text index to search (27; measured 8.2.11,
/// 2026-10-12), a language there is none of, and where it stands.
pub(crate) fn text_query_problem(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
    filter: &Document,
) -> Option<(i32, String)> {
    if !crate::aggregate::filter_has_text(filter) {
        return None;
    }
    if let Some(problem) = text_cut(filter).and_then(|(_, arg)| text_arg_problem(&arg)) {
        return Some(problem);
    }
    // Only a write names a time-series collection here: mongod splits its
    // filter over the buckets, where `$text` is not allowed (measured
    // 8.2.11, 2026-12-01).
    if storage
        .get_collection_options(db, coll)
        .is_ok_and(|o| o.contains_key("timeseries"))
    {
        return Some((2, "$text is not allowed in this context".to_string()));
    }
    if !crate::text::is_dry(coll) && !storage.collection_exists(db, coll).unwrap_or(false) {
        return Some((
            27,
            format!("text index required for $text query (no such collection '{db}.{coll}')"),
        ));
    }
    if crate::text::indexes(storage, db, coll).is_ok_and(|found| found.is_empty()) {
        return Some((27, "text index required for $text query".to_string()));
    }
    crate::text::argument(filter)
        .and_then(crate::text::language_problem)
        .or_else(|| crate::text::placed_problem(filter))
}

/// The fields `count` and `distinct` share with every sampled or mirrored
/// read: a bool `mirrored` and `rawData`, a binData `sampleId`, and an
/// `encryptionInformation` that has a `schema`. `path` is the name mongod
/// reports the command's fields under. Measured 8.2.11, 2026-10-12.
pub(crate) fn read_option_problem(doc: &Document, path: &str) -> Option<CommandError> {
    for (key, value) in doc {
        match key.as_str() {
            "mirrored" | "rawData" if !matches!(value, Bson::Null | Bson::Boolean(_)) => {
                return Some(CommandError::new(
                    14,
                    "TypeMismatch",
                    format!(
                        "Field '{key}' should be a boolean value, but found: {}",
                        secantus_core::query::bson_type_name(value)
                    ),
                ))
            }
            "sampleId" if !matches!(value, Bson::Null | Bson::Binary(_)) => {
                return Some(CommandError::new(
                    14,
                    "TypeMismatch",
                    format!(
                        "BSON field '{path}.sampleId' is the wrong type '{}', expected type \
                         'binData'",
                        secantus_core::query::bson_type_name(value)
                    ),
                ))
            }
            "encryptionInformation" => {
                if matches!(value, Bson::Document(e) if !e.contains_key("schema")) {
                    return Some(CommandError::new(
                        40414,
                        "IDLFailedToParse",
                        format!(
                            "BSON field '{path}.encryptionInformation.schema' is missing but a \
                             required field"
                        ),
                    ));
                }
            }
            _ => {}
        }
    }
    None
}

/// `count`'s `limit` as mongod reads it: a whole number that fits 64 bits,
/// and not the smallest one (its size, which a negative limit means, does
/// not fit). Measured 8.2.11, 2026-10-12.
fn count_limit(value: Option<&Bson>) -> Result<i64, CommandError> {
    let unfit = |shown: String| {
        CommandError::new(
            9,
            "FailedToParse",
            format!("Cannot represent as a 64-bit integer: limit: {shown}"),
        )
    };
    let whole = |x: f64| x.fract() == 0.0 && (-(2f64.powi(63))..2f64.powi(63)).contains(&x);
    let limit = match value {
        Some(Bson::Int32(n)) => i64::from(*n),
        Some(Bson::Int64(n)) => *n,
        Some(Bson::Double(x)) => {
            if x.is_nan() {
                return Err(CommandError::new(
                    9,
                    "FailedToParse",
                    "Expected an integer, but found NaN in: limit: nan",
                ));
            }
            if x.is_finite() && x.fract() != 0.0 {
                return Err(CommandError::new(
                    9,
                    "FailedToParse",
                    format!("Expected an integer: limit: {x}"),
                ));
            }
            if !whole(*x) {
                return Err(unfit(secantus_core::query::fmt_double_parse(*x)));
            }
            *x as i64
        }
        Some(Bson::Decimal128(d)) => {
            let x: f64 = d.to_string().parse().unwrap_or(f64::NAN);
            if !whole(x) {
                return Err(unfit(d.to_string()));
            }
            x as i64
        }
        _ => 0,
    };
    if limit == i64::MIN {
        return Err(CommandError::new(
            2,
            "BadValue",
            "limit value for count cannot be min long",
        ));
    }
    Ok(limit)
}

/// `count`'s `skip` as mongod reads it: a double is cut to its whole part, a
/// decimal is rounded to the nearest whole number (a half to the even one),
/// NaN is 0, and a number past 64 bits is the largest that fits.
fn count_skip(value: Option<&Bson>) -> i64 {
    match value {
        Some(Bson::Int32(n)) => i64::from(*n),
        Some(Bson::Int64(n)) => *n,
        Some(Bson::Double(x)) => *x as i64,
        Some(Bson::Decimal128(d)) => d
            .to_string()
            .parse::<f64>()
            .map_or(0, |x| x.round_ties_even() as i64),
        _ => 0,
    }
}

/// A write command as mongod's IDL parses it, before it runs: its fields,
/// their types, its statements' shape and the batch's size. A command
/// refused here never ran -- no `Slow query` line, no profile entry, not a
/// connection's first command (RM-386, measured 8.2.11). `sequence` is an
/// insert's documents as the wire sent them, when it sent them apart.
pub(crate) fn write_parse(
    command: &str,
    doc: &Document,
    sequence: Option<&[Vec<u8>]>,
) -> Result<(), CommandError> {
    if command == "insert" {
        coll_arg(doc, "insert")?;
        argtypes::require_object(doc, "writeConcern", "insert.writeConcern")?;
    }
    match write_parse_problem(command, doc, sequence) {
        Some(problem) => Err(problem),
        None => Ok(()),
    }
}

pub fn insert(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    match insert_batch(doc, ctx) {
        // A transaction the storage engine refused as too large for its cache
        // before the batch wrote a document -- in a catalog read ahead of the
        // writes -- is the first document's write error: mongod's
        // `performInserts` catches whatever the batch throws and reports a
        // non-transient error as the write error of the document it was on.
        // (Its catalog reads are in memory; these meet WiredTiger.)
        Err(e) if e.code == 388 => Ok(doc! {
            "n": 0_i32,
            "writeErrors": [{"index": 0_i32, "code": e.code, "errmsg": e.errmsg}],
            "ok": 1.0,
        }),
        other => other,
    }
}

fn insert_batch(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    write_parse("insert", doc, ctx.raw_insert_documents.as_deref())?;
    let coll = coll_arg(doc, "insert")?;
    if let Some(e) = crate::admin::invalid_write_namespace(&ctx.db_name, &coll) {
        return Ok(e.into_reply());
    }
    // Take the raw-BSON write side-channel first, releasing the `&mut` borrow
    // before the immutable `storage()` / `db_name` borrows below.
    let raw_docs = ctx.raw_insert_documents.take();
    let db = ctx.db_name.clone();
    let storage = ctx.storage()?;
    let ordered = bool_field(doc, "ordered", true);
    // `bypassEmptyTsReplacement: true` stores a `Timestamp(0, 0)` as given.
    let fill_timestamps = !matches!(
        doc.get("bypassEmptyTsReplacement"),
        Some(Bson::Boolean(true))
    );
    // The buckets of a time-series collection that does not exist: mongod
    // will not create them from an insert (20, per document).
    if coll.starts_with("system.buckets.") && !storage.collection_exists(&db, &coll).unwrap_or(true)
    {
        let count = match &raw_docs {
            Some(raw) => raw.len(),
            None => write_statements(doc, "documents").len(),
        };
        if let Some(e) = batch_size_problem(count) {
            return Err(e);
        }
        let refused: Vec<Bson> = (0..if ordered { 1 } else { count })
            .map(|index| {
                Bson::Document(doc! {
                    "index": index as i32,
                    "code": 20,
                    "errmsg": "Creation of a timeseries bucket collection without timeseries \
                               options is not allowed",
                })
            })
            .collect();
        return Ok(doc! { "n": 0_i32, "writeErrors": refused, "ok": 1.0 });
    }
    // A validator compares under the collection's default collation.
    let default_collation = crate::util::default_collation(storage, &ctx.db_name, &coll);
    let _active = secantus_core::collation::activate(default_collation.as_ref());

    // Document validation: a collection `validator` rejects non-matching inserts
    // with code 121 unless `validationAction` is "warn"/"off" or
    // `bypassDocumentValidation` is set. A validator the query engine can't
    // evaluate is treated as passing (lenient) rather than wrongly rejecting.
    let bypass = bool_field(doc, "bypassDocumentValidation", false);
    let validator = if bypass {
        None
    } else {
        let opts = storage
            .get_collection_options(&db, &coll)
            .map_err(command_error)?;
        let action = opts.get_str("validationAction").unwrap_or("error");
        // `validationLevel: "off"` disables validation entirely, whatever the
        // action says — mongod checks the level first. The level was stored by
        // `create` / `collMod` and then never consulted, so a collection
        // explicitly opted OUT of validation still had it enforced.
        let level_off = opts.get_str("validationLevel").unwrap_or("strict") == "off";
        if level_off || action == "warn" || action == "off" {
            None
        } else {
            opts.get("validator").and_then(Bson::as_document).cloned()
        }
    };
    // The buckets of a time-series collection carry a validator of their own.
    let bucketed = crate::ts_buckets::bucketed(storage, &db, &coll);
    let checks = InsertChecks {
        validator: match &bucketed {
            Some(_) if !bypass => {
                crate::ts_buckets::validator_of(storage, crate::ts_buckets::lax(ctx), &db, &coll)
            }
            _ => validator,
        },
        // mongod looks for a bucket's time only until the collection is known
        // to hold dates outside an ObjectId's range (measured 8.2.12,
        // 2026-12-29).
        key_only: match &bucketed {
            Some((base, _)) => bypass && !crate::ts_store::extended_range(storage, &db, base)?,
            None => false,
        },
        bucket_time: bucketed
            .and_then(|(_, o)| crate::ts_buckets::Layout::of(&o))
            .map(|layout| layout.time),
    };

    // A time-series collection checks every measurement's time field, so its
    // documents take the decoded path however they arrived.
    let ts_fields = storage
        .get_collection_options(&db, &coll)
        .ok()
        .and_then(|o| crate::timeseries::Fields::of(&o));
    // mongod's `getTunedMaxBatchSize` reads the collection's index count, in
    // a read round of its own, for a command of more documents than a tenth
    // of `internalInsertMaxBatchSize` (500), once, outside a transaction
    // (measured 8.2.11, 2026-11-28: 50 documents take no such round, 51 do,
    // and 11 do with the parameter at 10). Time-series inserts take
    // mongod's time-series write path, which does not tune.
    if ts_fields.is_none() && !doc.contains_key("autocommit") {
        let count = match &raw_docs {
            Some(raw) => raw.len(),
            None => write_statements(doc, "documents").len(),
        };
        let max_batch = ctx
            .server_params
            .as_ref()
            .map_or(500, |p| p.number("internalInsertMaxBatchSize", 500));
        if count as i64 > (max_batch / 10).max(1) {
            crate::lock_manager::read_round(&db, &coll)?;
        }
    }
    let _access = crate::topstats::access(&db, &coll, crate::topstats::INSERT);
    // Raw-BSON write fast path: documents arrived as an un-decoded kind-1 sequence.
    let from_sequence: Option<Vec<Bson>> = match raw_docs {
        Some(raw_docs) if ts_fields.is_none() => {
            return insert_raw_path(
                &db,
                &coll,
                raw_docs,
                ordered,
                &checks,
                fill_timestamps,
                storage,
            );
        }
        Some(raw_docs) => Some(
            raw_docs
                .iter()
                .map(|b| secantus_core::bsondoc::from_bytes(&b[..]).map(Bson::Document))
                .collect::<Result<_, _>>()
                .map_err(|e| CommandError::new(22, "InvalidBSON", e.to_string()))?,
        ),
        None => None,
    };

    // Decoded path: documents inline in the command body, without the nulls
    // mongod drops (`[{_id: 1}, null]` inserts one document).
    let documents: Vec<&Bson> = match &from_sequence {
        Some(a) => a.iter().collect(),
        None => write_statements(doc, "documents"),
    };
    // mongod rejects an empty `documents` array with InvalidLength, which is
    // code **16** — this said 4 (NoSuchKey) under a comment asserting drivers
    // gate on "this exact code/codeName combo". They gate on the codeName; the
    // code was simply wrong, and `bulkWrite` in this same crate already
    // answered 16. Probed on mongod 8.2.11.
    if let Some(e) = batch_size_problem(documents.len()) {
        return Ok(e.into_reply());
    }

    // Per-doc pre-checks (no storage): an `_id` may not carry top-level
    // `$`-prefixed keys. A failure is a per-doc writeError keyed by the doc's
    // position in the original `documents` array.
    let mut pre_errors: Vec<Document> = Vec::new();
    let mut surviving: Vec<Vec<u8>> = Vec::new();
    let mut survivor_to_orig: Vec<usize> = Vec::new();
    // Each surviving measurement's time, for a time-series collection.
    let mut times: Vec<i64> = Vec::new();
    for (index, entry) in documents.iter().copied().enumerate() {
        let Bson::Document(d) = entry else {
            // Non-document batch entries are malformed input; mongod rejects
            // them. Surface a per-doc BadValue rather than choking the batch.
            pre_errors.push(doc! {
                "index": index as i32,
                "code": 2,
                "errmsg": "insert document must be an object",
            });
            if ordered {
                break;
            }
            continue;
        };
        let id_type = match d.get("_id") {
            Some(Bson::Array(_)) => Some("array"),
            Some(Bson::RegularExpression(_)) => Some("regex"),
            _ => None,
        };
        // A time-series collection keys nothing by `_id`, and takes any.
        if let Some(type_name) = id_type.filter(|_| ts_fields.is_none()) {
            pre_errors.push(id_type_error(index, type_name));
            if ordered {
                break;
            }
            continue;
        }
        let id_field = match d.get("_id") {
            Some(Bson::Document(id_value)) => id_dollar_field(id_value),
            _ => None,
        };
        if let Some(field) = id_field {
            pre_errors.push(id_dollar_error(index, &field));
            if ordered {
                break;
            }
            continue;
        }
        if secantus_core::depth::exceeds_stored(d) {
            pre_errors.push(too_deep_error(index));
            if ordered {
                break;
            }
            continue;
        }
        if let Some(problem) = ts_fields
            .as_ref()
            .and_then(|f| crate::timeseries::measurement_problem(d, f))
        {
            pre_errors.push(doc! { "index": index as i32, "code": 2, "errmsg": problem });
            if ordered {
                break;
            }
            continue;
        }
        if ts_fields
            .as_ref()
            .is_some_and(|f| crate::timeseries::holds_bson_column(d, f))
        {
            pre_errors.push(doc! {
                "index": index as i32,
                "code": 12506300,
                "errmsg": format!(
                    "time-series insert failed: {db}.{coll} :: caused by :: Timeseries \
                     collections cannot store BSONColumn data"
                ),
            });
            if ordered {
                break;
            }
            continue;
        }
        // Collection validator (code 121, DocumentValidationFailure). mongod
        // attaches an `errInfo` (failingDocumentId + per-operator details) that
        // drivers' errorResponse tests read; mirror it.
        if let Some(refusal) = checks.refusal(d, index) {
            pre_errors.push(refusal);
            if ordered {
                break;
            }
            continue;
        }
        let filled = if fill_timestamps {
            fill_empty_timestamps(d, storage)
        } else {
            None
        };
        surviving.push(match filled {
            Some(filled) => encode_doc(&filled)?,
            None => encode_doc(d)?,
        });
        if let Some(raw) = surviving.last() {
            checks.note_date(raw, &db, &coll, storage);
        }
        survivor_to_orig.push(index);
        if let Some(f) = &ts_fields {
            times.push(match d.get(&f.time) {
                Some(Bson::DateTime(t)) => t.timestamp_millis(),
                _ => 0,
            });
        }
    }

    // An ordered batch stops AT the pre-check failure; the documents before
    // it are inserted (see `insert_raw_path`).
    if surviving.is_empty() {
        return Ok(doc! { "n": 0_i32, "ok": 1.0, "writeErrors": bson_array(pre_errors) });
    }

    // A time-series collection's measurements go into its buckets, through
    // `ts_insert`, which splits the batch by meta value and sorts each part by
    // time (mongod 8.2.11). An ordered batch that stopped at a
    // bad measurement is placed one measurement at a time, as written
    // (measured): mongod retries such a batch one by one.
    if ts_fields.is_some() {
        let mut measurements = Vec::with_capacity(surviving.len());
        for (index, raw) in surviving.iter().enumerate() {
            let doc = secantus_core::bsondoc::from_bytes(&raw[..])
                .map_err(|e| CommandError::new(8, "UnknownError", e.to_string()))?;
            measurements.push((index, doc));
        }
        // Code with scope has no place in a column, and mongod fails the whole
        // command over one: an ordered insert stores nothing, an unordered
        // one what it had already placed (measured 8.2.12, 2026-12-29).
        let meta = ts_fields.as_ref().and_then(|f| f.meta.as_deref());
        let unstorable = measurements
            .iter()
            .position(|(_, m)| crate::ts_insert::has_code_with_scope(m, meta));
        if let Some(at) = unstorable {
            measurements.truncate(if ordered { 0 } else { at });
        }
        let manner = crate::ts_insert::Manner {
            ordered,
            one_by_one: ordered && !pre_errors.is_empty(),
        };
        // The idle bucket expiry's parameters, as the server holds them now.
        let expiry = {
            let held = |name: &str, default: i64| {
                ctx.server_params
                    .as_ref()
                    .map_or(default, |p| p.number(name, default))
            };
            crate::ts_insert::Expiry {
                threshold: held("timeseriesIdleBucketExpiryMemoryUsageThreshold", 5),
                max_count: held("timeseriesIdleBucketExpiryMaxCountPerAttempt", 3),
            }
        };
        let lax = crate::ts_buckets::lax(ctx);
        let refused = crate::ts_store::insert(
            storage,
            &db,
            &coll,
            measurements,
            &survivor_to_orig,
            manner,
            expiry,
            lax,
        )?;
        if unstorable.is_some() {
            return Err(CommandError::new(
                364,
                "InvalidBSONColumn",
                format!(
                    "{TS_INSERT_FAILED}{db}.{coll} :: caused by :: {}",
                    crate::ts_insert::NO_CODE_WITH_SCOPE
                ),
            ));
        }
        // An ordered insert ends at its first error.
        let inserted = match refused.first() {
            Some(first) if ordered => first.index,
            _ => surviving.len() - refused.len(),
        };
        let errors = refused
            .into_iter()
            .map(|e| doc! { "index": e.index as i32, "code": e.code, "errmsg": e.message })
            .collect();
        return insert_reply(inserted, errors, pre_errors, &survivor_to_orig, ordered);
    }
    // A retryable write's inserts name their statements (RM-224).
    storage.set_insert_positions(Some(survivor_to_orig.clone()));
    let batch = surviving.len();
    let inserted = storage.insert(&db, &coll, surviving, ordered);
    storage.set_insert_positions(None);
    let (inserted, errors) = insert_outcome(storage, (&db, &coll), batch, ordered, inserted)?;
    retry_rounds(&db, &coll, batch, (inserted, &errors), ordered);
    insert_reply(inserted, errors, pre_errors, &survivor_to_orig, ordered)
}

/// What a batch of `batch` documents' `storage.insert` came to: its count and
/// write errors. A transaction the storage engine refused as too large for its
/// cache (388) is, as on mongod, the write error of the document it reached:
/// mongod's insert loop meets the rollback at that document. The documents
/// before it were written, so many as its index. Any other failure is the
/// command's.
fn insert_outcome(
    storage: &dyn crate::storage::Storage,
    (db, coll): (&str, &str),
    batch: usize,
    ordered: bool,
    inserted: Result<(usize, Vec<Document>), StorageError>,
) -> Result<(usize, Vec<Document>), CommandError> {
    match inserted {
        Ok(done) => Ok(done),
        // Another client made a time-series collection of this name since the
        // insert looked: each document meets a view (measured 8.2.11,
        // 2026-12-30).
        Err(_) if crate::ts_store::layout_of(storage, db, coll).is_some() => {
            let problem = |index: usize| {
                doc! {
                    "index": index as i32,
                    "code": 166,
                    "errmsg": format!("Namespace {db}.{coll} is a view, not a collection"),
                }
            };
            let failed = if ordered { batch.min(1) } else { batch };
            Ok((0, (0..failed).map(problem).collect()))
        }
        Err(e @ StorageError::WriteError { code: 388, .. }) => {
            let at = storage
                .insert_reached()
                .unwrap_or(0)
                .min(batch.saturating_sub(1));
            Ok((at, vec![crate::util::write_error(at, e, "insert")]))
        }
        Err(e) => Err(command_error(e)),
    }
}

/// `delete` — batch delete, one entry per `{q, limit}` spec.
pub fn delete(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    write_parse("delete", doc, None)?;
    let coll = coll_arg(doc, "delete")?;
    if let Some(e) = crate::admin::invalid_write_namespace(&ctx.db_name, &coll) {
        return Ok(e.into_reply());
    }
    let deletes = write_statements(doc, "deletes");
    let storage = ctx.storage()?;
    // NOTE: an unresolvable `hint` is a PER-STATEMENT writeError, not a
    // command-level failure. mongod answers `ok: 1` with
    // `writeErrors: [{index, code: 2}]` and applies the other statements in the
    // batch; returning `Err` here failed the whole command and reported no
    // `n`. Probed 8.2.11 (2026-08-31) against a bogus index name on both
    // `delete` and `update`. Validation therefore lives in the loop below,
    // beside the other per-statement checks, and not in a pre-pass.
    let ordered = bool_field(doc, "ordered", true);

    let mut n = 0_i32;
    let mut write_errors: Vec<Bson> = Vec::new();
    // Command-level `let` → vars visible to `$expr` in each spec's `q` filter.
    let let_vars = crate::util::command_let_vars(doc.get("let"), ctx);
    // mongod substitutes them before it plans a write's query too.
    let _constant_vars = secantus_core::expr_rewrite::constant_vars(&let_vars);
    // A `let` mongod refuses is reported for each statement it reaches.
    let let_problem = match doc.get("let") {
        Some(Bson::Document(vars)) => argtypes::let_problem(vars),
        _ => None,
    };
    // Each statement that runs is profiled on its own.
    let mut statements = crate::profiler::Statements::start(Some(storage), doc);
    for (index, spec) in deletes.iter().copied().enumerate() {
        statements.close(n, 0, 0, &write_errors);
        if index > 0 {
            crate::lock_manager::next_statement()?;
        }
        crate::lastop::starting_op(storage, index);
        let _access = crate::topstats::access(&ctx.db_name, &coll, crate::topstats::REMOVE);
        let Bson::Document(spec) = spec else { continue };
        // The statement runs under a CurOp of its own, as mongod's
        // `performSingleDeleteOp` pushes one: listed as op `remove`, the
        // statement as its command (RM-216).
        secantus_core::deadline::begin_write_statement(
            spec.get("limit").and_then(crate::util::as_i64) == Some(1)
                && express_write(spec.get_document("q").ok()),
        );
        let _listed = crate::ops::list_statement_of(
            "remove",
            "remove",
            format!("{}.{coll}", ctx.db_name),
            crate::ops::listed_delete_statement(spec),
        );
        let mut refused: Option<(i32, String)> = let_problem.clone();
        if refused.is_none() {
            // `{$natural: 2}`, or `$natural` beside another field.
            refused = argtypes::require_natural_hint(spec.get("hint"))
                .err()
                .map(|e| (e.code, e.errmsg));
        }
        if refused.is_none() {
            if let Some(Bson::Document(q)) = spec.get("q") {
                refused = text_write_problem(
                    storage,
                    &ctx.db_name,
                    &coll,
                    q,
                    argtypes::given_hint(spec),
                    None,
                    false,
                );
            }
        }
        if let Some((code, errmsg)) = refused {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32,
                "code": code,
                "errmsg": errmsg,
            }));
            if ordered {
                break;
            }
            continue;
        }
        // As in `update`: an undefined `$$variable` in the filter is a
        // per-statement writeError carrying mongod's 17276.
        {
            let bound: Vec<String> = match doc.get("let") {
                Some(Bson::Document(d)) => d.keys().cloned().collect(),
                _ => Vec::new(),
            };
            if let Some(Bson::Document(q)) = spec.get("q") {
                if let Some((code, msg)) =
                    argtypes::expression_problem_in_filter_with(q, &bound, &let_vars)
                {
                    write_errors.push(Bson::Document(doc! {
                        "index": index as i32,
                        "code": code,
                        "errmsg": msg,
                    }));
                    if ordered {
                        break;
                    }
                    continue;
                }
            }
        }
        // An unresolvable `hint` fails THIS statement, not the batch (see the
        // note above the loop).
        if let Err(e) = crate::util::validate_hint(
            storage,
            &ctx.db_name,
            &coll,
            spec.get("hint"),
            &crate::explain::CanonicalQuery::plain(&ctx.db_name, &coll, &doc_field(spec, "q")),
        ) {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32,
                "code": e.code,
                "errmsg": e.errmsg.clone(),
            }));
            if ordered {
                break;
            }
            continue;
        }
        let filter = crate::text::bind(storage, &ctx.db_name, &coll, &doc_field(spec, "q"), false)
            .map_err(command_error)?;
        // `collation` is per-delete-statement (inside each `deletes[]` entry).
        let collation = match crate::util::effective_collation(storage, &ctx.db_name, &coll, spec) {
            Ok(c) => c,
            Err(e) => {
                write_errors.push(Bson::Document(doc! {
                    "index": index as i32,
                    "code": e.code,
                    "errmsg": e.errmsg.clone(),
                }));
                if ordered {
                    break;
                }
                continue;
            }
        };
        let _active = secantus_core::collation::activate(collation.as_ref());
        // `limit: 0` ⇒ delete all matches, `1` ⇒ at most one. mongod defines
        // nothing else and refuses the whole command before any statement
        // runs (`write_command_problem`).
        let limit = delete_limit(spec.get("limit"))?;
        crate::operator_counters::write(&filter, None, is_plain(spec));
        statements.delete(&ctx.db_name, &coll, spec, n, write_errors.len());
        if let Err(e) = crate::notablescan::check(
            ctx,
            &crate::notablescan::Read {
                coll: &coll,
                filter: &filter,
                sort: None,
                hint: argtypes::given_hint(spec),
                collation: collation.as_ref(),
                shown: Default::default(),
            },
        ) {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32,
                "code": e.code,
                "errmsg": e.errmsg,
            }));
            if ordered {
                break;
            }
            continue;
        }
        if let Some(e) = near_refusal(storage, &ctx.db_name, &coll, &filter, index, "delete") {
            write_errors.push(Bson::Document(e));
            if ordered {
                break;
            }
            continue;
        }
        let statement_started = std::time::Instant::now();
        // A retryable write's entries name this statement (RM-224).
        storage.set_statement_position(Some(index));
        // The statement's read of its documents, run as mongod's plan for
        // it runs, counting what it examines (RM-023).
        let select = || {
            crate::explain::order::write_selection(
                storage,
                &crate::explain::order::Ask {
                    db: &ctx.db_name,
                    coll: &coll,
                    filter: &filter,
                    sort: None,
                    hint: argtypes::given_hint(spec),
                    collation: collation.as_ref(),
                    vars: &let_vars,
                    limit: 0,
                    asked: Default::default(),
                },
                crate::explain::order::Planned::Write {
                    delete: true,
                    multi: limit != 1,
                    upsert: false,
                    returns: false,
                },
            )
        };
        let selection =
            unless_read_fails!(select(), index, "delete", write_errors, ordered).unwrap_or(None);
        if let Some(sel) = selection.as_ref().filter(|s| s.pending.is_none()) {
            crate::profiler::note_statement_exec(crate::profiler::StatementExec {
                summary: Some(sel.summary.clone()),
                keys_examined: sel.keys_examined,
                docs_examined: sel.docs_examined,
                run: sel.run.clone(),
            });
        }
        // A delete of ONE document removes the first its query matches in
        // the order mongod reads them.
        use crate::explain::order::Pin;
        let first = if selection.is_some() {
            Pin::Store(Vec::new())
        } else if limit == 1 {
            Pin::rows(
                unless_read_fails!(
                    crate::explain::order::write_candidates(
                        storage,
                        &crate::explain::order::Ask {
                            db: &ctx.db_name,
                            coll: &coll,
                            filter: &filter,
                            sort: None,
                            hint: argtypes::given_hint(spec),
                            collation: collation.as_ref(),
                            vars: &let_vars,
                            limit: 0,
                            asked: crate::near::Asked {
                                cached: true,
                                ..Default::default()
                            },
                        },
                    ),
                    index,
                    "delete",
                    write_errors,
                    ordered
                )
                .unwrap_or(None),
            )
        } else if ctx.replica_set_name.is_some() {
            // Every match, in the order mongod's plan reads them, for the
            // batches it deletes them in. Only the oplog shows that order, so
            // a standalone does not pay for the extra read.
            Pin::rows(
                unless_read_fails!(
                    crate::explain::order::delete_order(
                        storage,
                        &crate::explain::order::Ask {
                            db: &ctx.db_name,
                            coll: &coll,
                            filter: &filter,
                            sort: None,
                            hint: argtypes::given_hint(spec),
                            collation: collation.as_ref(),
                            vars: &let_vars,
                            limit: 0,
                            asked: crate::near::Asked {
                                cached: true,
                                ..Default::default()
                            },
                        },
                    ),
                    index,
                    "delete",
                    write_errors,
                    ordered
                )
                .unwrap_or(None),
            )
        } else {
            // A standalone reads the matches in no order of its own, and
            // mongod still plans the delete through its plan cache.
            let planned = crate::explain::order::through_cache(
                storage,
                &crate::explain::order::Ask {
                    db: &ctx.db_name,
                    coll: &coll,
                    filter: &filter,
                    sort: None,
                    hint: argtypes::given_hint(spec),
                    collation: collation.as_ref(),
                    vars: &let_vars,
                    limit: 0,
                    asked: crate::near::Asked {
                        cached: true,
                        ..Default::default()
                    },
                },
            );
            if let Err(e) = unless_read_fails!(planned, index, "delete", write_errors, ordered) {
                log::warn!("planning a delete of many documents: {e:?}");
            }
            Pin::Store(Vec::new())
        };
        // The statement's interrupt point before it writes: a kill between
        // statements, or one the reads above took for an answer (RM-313).
        if let Some(e) = interrupted_statement(index, "delete") {
            write_errors.push(Bson::Document(e));
            break;
        }
        // A time-series collection's measurements are deleted from its
        // buckets.
        let deleted = if crate::ts_store::layout_of(storage, &ctx.db_name, &coll).is_some() {
            crate::ts_store::delete(
                storage,
                &ctx.db_name,
                &coll,
                &filter,
                limit == 1,
                &let_vars,
                collation.as_ref(),
            )
            .map(|gone| gone.len())
            .map_err(|e| StorageError::WriteError {
                code: e.code,
                errmsg: e.errmsg,
                exec: false,
            })
        } else {
            let delete = || {
                storage.delete_matching_hinted(
                    &ctx.db_name,
                    &coll,
                    &filter,
                    limit,
                    &let_vars,
                    collation.as_ref(),
                    argtypes::given_hint(spec),
                )
            };
            crate::explain::order::in_delete_batches(storage, || match selection {
                Some(selection) => crate::explain::order::write_selected(
                    storage,
                    selection,
                    &filter,
                    false,
                    false,
                    select,
                    |deleted| *deleted,
                    |_| delete(),
                ),
                None => crate::explain::order::pinned(storage, first, delete),
            })
        };
        if deleted.is_ok() {
            crate::explain::order::count_index_use(
                storage,
                &crate::explain::order::Ask {
                    db: &ctx.db_name,
                    coll: &coll,
                    filter: &filter,
                    sort: None,
                    hint: argtypes::given_hint(spec),
                    collation: collation.as_ref(),
                    vars: &let_vars,
                    limit: 0,
                    asked: Default::default(),
                },
                crate::explain::order::Uses::Write {
                    delete: true,
                    multi: limit != 1,
                    upsert: false,
                    returns: false,
                },
            );
        }
        match deleted {
            Ok(deleted) => {
                n += deleted as i32;
                pre_image_rounds(storage, &ctx.db_name, &coll, deleted);
                if let (0, Some(stats)) = (limit, &ctx.top_stats) {
                    stats
                        .status
                        .many_statement(false, deleted as u64, statement_started.elapsed());
                }
                if deleted > 0 {
                    crate::transactions::note_statement(
                        index,
                        crate::transactions::StmtRecord::Delete,
                    );
                }
            }
            Err(StorageError::Internal(msg)) => {
                return Ok(CommandError::new(1, "InternalError", msg).into_reply())
            }
            // A write conflict fails the whole statement command-level (mongod
            // semantics), so the dispatch txn envelope attaches the transient
            // label and drivers retry the transaction.
            Err(e @ StorageError::WriteConflict) => {
                let reply = command_error(e).into_reply();
                // The statement's own line says how it failed too.
                write_errors.push(Bson::Document(doc! {
                    "index": index as i32,
                    "code": reply.get_i32("code").unwrap_or(0),
                    "errmsg": reply.get_str("errmsg").unwrap_or_default(),
                }));
                statements.close(n, 0, 0, &write_errors);
                return Ok(reply);
            }
            Err(e) => {
                // An interrupt ends the batch, ordered or not (RM-313).
                let stop = ordered || is_interruption(&e);
                let we = interrupted_in_plan(write_error(index, e, "delete"), "delete");
                write_errors.push(Bson::Document(we));
                if stop {
                    break;
                }
            }
        }
    }

    statements.close(n, 0, 0, &write_errors);
    let mut reply = doc! { "n": n, "ok": 1.0 };
    if !write_errors.is_empty() {
        reply.insert("writeErrors", write_errors);
    }
    Ok(reply)
}

/// `count` as mongod's IDL parses it, before the command runs: its fields,
/// their types, `limit` and `skip`, and a namespace mongod refuses as it
/// parses. A command refused here never ran (RM-386, measured 8.2.11); the
/// hint and the query are read as it runs.
pub(crate) fn count_parse(doc: &Document) -> Result<(), CommandError> {
    let coll = coll_arg(doc, "count")?;
    argtypes::require_object(doc, "query", "count.query")?;
    argtypes::require_object(doc, "collation", "count.collation")?;
    // Two adjacent numeric slots, two families: `limit` answers BadValue with
    // its own wording and rejects null, `skip` answers the ordinary numeric
    // type error and accepts one. Probed on 8.2.11.
    argtypes::require_count_limit(doc, "limit")?;
    argtypes::require_number(doc, "skip", "count.skip")?;
    argtypes::require_hint(doc, "hint")?;
    const FIELDS: &[&str] = &[
        "count",
        "query",
        "limit",
        "skip",
        "hint",
        "collation",
        "fields",
        "encryptionInformation",
        "mirrored",
        "sampleId",
        "rawData",
        "includeQueryStatsMetrics",
    ];
    if let Some(key) = argtypes::unknown_field(doc, FIELDS) {
        return Err(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'count.{key}' is an unknown field."),
        ));
    }
    if let Some(problem) = read_option_problem(doc, "count") {
        return Err(problem);
    }
    if coll.starts_with('.') {
        return Err(CommandError::new(
            73,
            "InvalidNamespace",
            format!("Collection names cannot start with '.': {coll}"),
        ));
    }
    count_limit(doc.get("limit"))?;
    let skip = count_skip(doc.get("skip"));
    if skip < 0 {
        return Err(CommandError::new(
            2,
            "BadValue",
            format!("BSON field 'skip' value must be >= 0, actual value '{skip}'"),
        ));
    }
    Ok(())
}

/// `count` — count matching documents, honouring `skip` / `limit` clamping the
/// way mongod's `count` command (and the legacy `cursor.count()`) does.
pub fn count(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    count_parse(doc)?;
    let coll = coll_arg(doc, "count")?;
    let limit = count_limit(doc.get("limit"))?;
    let skip = count_skip(doc.get("skip"));
    argtypes::require_natural_hint(argtypes::given_hint(doc))?;
    // An undefined `$$variable` is a PARSE error (17276), not the storage
    // layer's generic "unsupported construct" BadValue.
    {
        let bound: Vec<String> = match doc.get("let") {
            Some(Bson::Document(d)) => d.keys().cloned().collect(),
            _ => Vec::new(),
        };
        if let Some(Bson::Document(f)) = doc.get("query") {
            if let Some((code, msg)) = argtypes::expression_problem_in_filter(f, &bound) {
                return Err(CommandError::new(
                    code,
                    crate::util::error_code_name(code),
                    msg,
                ));
            }
        }
    }
    let storage = ctx.storage()?;
    let mut filter = doc_field(doc, "query");
    let exists = crate::stats_admin::has_stats(storage, &ctx.db_name, &coll);
    // A collection that is not there is counted by mongod's EOF plan,
    // which plans nothing (RM-360).
    if !exists {
        crate::explain::plans_nothing();
    }
    let hinted = argtypes::given_hint(doc).is_some_and(|h| !matches!(h, Bson::Null));
    if let Some((code, msg)) =
        count_text_problem(storage, &ctx.db_name, &coll, &filter, hinted, false)?.or_else(|| {
            let hint = argtypes::given_hint(doc);
            exists
                .then(|| crate::text::read_problem(&filter, hint, None, false))
                .flatten()
        })
    {
        return Err(CommandError::new(
            code,
            crate::util::error_code_name(code),
            msg,
        ));
    }
    // A search of no documents, which there is no index to plan.
    if !exists && crate::text::holds(&filter) {
        filter = Document::new();
    }
    let collation = crate::util::effective_collation(storage, &ctx.db_name, &coll, doc)?;
    let _active = secantus_core::collation::activate(collation.as_ref());

    crate::timeseries::check_hint(
        storage,
        &ctx.db_name,
        &coll,
        &filter,
        argtypes::given_hint(doc),
    )?;
    // View support: a collection created with `viewOn` is a read-only view; its
    // count runs the view's pipeline (plus the count's query as a trailing
    // `$match`) through the aggregation engine. estimatedDocumentCount (the
    // drivers' "estimatedDocumentCount works correctly on views" tests) leans on
    // this. Mirrors `commands.py::_count`.
    crate::opdebug::note_resolved_views(storage, &ctx.db_name, Some(&coll), &[]);
    let view_on = storage
        .get_collection_options(&ctx.db_name, &coll)
        .ok()
        .and_then(|o| o.get_str("viewOn").ok().map(String::from));
    // What the count's plan examined, as it read (RM-023), and whether its
    // read took the skip and limit itself.
    if view_on.is_none() {
        crate::operator_counters::count_of_time_series(storage, &ctx.db_name, &coll, &filter);
    }
    let mut examined: Option<(i64, i64)> = None;
    let mut paged = false;
    let mut planned = false;
    // Its stages (`execStats`, RM-359), and whether it read the record count.
    let mut stages: Option<Document> = None;
    // The plan a stream ran, which a trial may have chosen (RM-939).
    let mut summary: Option<String> = None;
    let mut fast_count = false;
    // A time-series collection counts the measurements its buckets unpack to.
    let time_series = crate::ts_store::layout_of(storage, &ctx.db_name, &coll).is_some();
    let mut n = if time_series && view_on.is_none() {
        crate::ts_store::measurements(
            storage,
            &ctx.db_name,
            &coll,
            &filter,
            &Vars::new(),
            collation.as_ref(),
            false,
        )?
        .len() as i64
    } else if view_on.is_some() {
        // Run on the VIEW: the aggregation resolves it, through any views
        // beneath it, and a view may hold a stage only a view may hold.
        let view_on = coll.clone();
        let mut pipeline: Vec<Bson> = Vec::new();
        if !filter.is_empty() {
            pipeline.push(Bson::Document(doc! { "$match": filter.clone() }));
        }
        pipeline.push(Bson::Document(doc! { "$count": "n" }));
        // Under the VIEW's collation, said outright so the base collection's
        // default does not stand in for it.
        let view_collation = match &collation {
            Some(c) => c.spec().clone(),
            None => doc! { "locale": "simple" },
        };
        let mut agg = doc! {
            "aggregate": view_on,
            "pipeline": pipeline,
            "cursor": {},
            "collation": view_collation,
        };
        // A hint names an index of the collection beneath the view (mongod
        // refuses one that names none, 2).
        if let Some(hint) = argtypes::given_hint(doc) {
            agg.insert("hint", hint.clone());
        }
        let reply = crate::aggregate::aggregate_inline(&agg, ctx)?;
        reply
            .get_document("cursor")
            .ok()
            .and_then(|c| c.get_array("firstBatch").ok())
            .and_then(|b| b.first())
            .and_then(Bson::as_document)
            .and_then(|d| d.get("n").and_then(as_i64))
            .unwrap_or(0)
    } else if let Some(hint) = argtypes::given_hint(doc) {
        // `count` prints its collation as given, never its paging.
        let read = crate::notablescan::Read {
            coll: &coll,
            filter: &filter,
            sort: None,
            hint: Some(hint),
            collation: collation.as_ref(),
            shown: crate::notablescan::Shown {
                collation: doc.get_document("collation").ok().cloned(),
                ..Default::default()
            },
        };
        read.check_hint(storage, &ctx.db_name)?;
        crate::notablescan::check(ctx, &read)?;
        // A `hint` forces a specific index; for an empty filter this still walks
        // that index, so hinting a sparse index counts only the docs present in
        // it (php-lib Count `testHintOption`).
        let no_vars = Vars::new();
        let ask = crate::explain::order::Ask {
            db: &ctx.db_name,
            coll: &coll,
            filter: &filter,
            sort: None,
            hint: Some(hint),
            collation: collation.as_ref(),
            vars: &no_vars,
            limit: 0,
            asked: Default::default(),
        };
        let counted = count_read(storage, &ask, skip, limit.abs(), &mut planned).map_err(|e| {
            crate::util::read_error_on_namespace(e, "count", &format!("{}.{coll}", ctx.db_name))
        })?;
        if let Some((counted, keys, docs, run, plan)) = counted {
            examined = Some((keys, docs));
            stages = run;
            summary = plan;
            paged = true;
            counted
        } else {
            storage
                .find_collated(
                    &ctx.db_name,
                    &coll,
                    &filter,
                    None,
                    Some(hint),
                    collation.as_ref(),
                    &no_vars,
                )
                .map_err(|e| {
                    crate::util::read_error_on_namespace(
                        e,
                        "count",
                        &format!("{}.{coll}", ctx.db_name),
                    )
                })?
                .len() as i64
        }
    } else {
        // A `$near` needs its index whether or not the order matters.
        if let Some(near) = crate::near::find_near(&filter).map_err(command_error)? {
            near.check_index(
                storage,
                &ctx.db_name,
                &coll,
                Default::default(),
                false,
                collation.as_ref(),
            )
            .map_err(|e| match e {
                StorageError::WriteError {
                    code,
                    errmsg,
                    exec: true,
                } => CommandError::new(
                    code,
                    crate::util::error_code_name(code),
                    format!(
                        "Executor error during count command on namespace: {}.{coll} :: \
                             caused by :: {errmsg}",
                        ctx.db_name
                    ),
                ),
                other => command_error(other),
            })?;
        }
        crate::notablescan::check(
            ctx,
            &crate::notablescan::Read {
                coll: &coll,
                filter: &filter,
                sort: None,
                hint: None,
                collation: collation.as_ref(),
                shown: crate::notablescan::Shown {
                    collation: doc.get_document("collation").ok().cloned(),
                    ..Default::default()
                },
            },
        )?;
        filter = crate::text::bind(storage, &ctx.db_name, &coll, &filter, false)
            .map_err(command_error)?;
        let text = crate::text::holds(&filter);
        let counted = if filter.is_empty() || text {
            None
        } else {
            count_read(
                storage,
                &crate::explain::order::Ask {
                    db: &ctx.db_name,
                    coll: &coll,
                    filter: &filter,
                    sort: None,
                    hint: None,
                    collation: collation.as_ref(),
                    vars: &Vars::new(),
                    limit: 0,
                    asked: Default::default(),
                },
                skip,
                limit.abs(),
                &mut planned,
            )
            .map_err(|e| {
                crate::util::read_error_on_namespace(e, "count", &format!("{}.{coll}", ctx.db_name))
            })?
        };
        if let Some((counted, keys, docs, run, plan)) = counted {
            examined = Some((keys, docs));
            stages = run;
            summary = plan;
            paged = true;
            counted
        } else if text {
            planned = true;
            crate::explain::text::counted(
                storage,
                &crate::explain::order::Ask {
                    db: &ctx.db_name,
                    coll: &coll,
                    filter: &filter,
                    sort: None,
                    hint: None,
                    collation: collation.as_ref(),
                    vars: &Vars::new(),
                    limit: 0,
                    asked: Default::default(),
                },
                skip,
                limit.abs(),
            )
            .map_err(|e| {
                crate::util::read_error_on_namespace(e, "count", &format!("{}.{coll}", ctx.db_name))
            })?
        } else if filter.is_empty() {
            // No query and no hint: mongod answers from the collection's
            // record count (`RECORD_STORE_FAST_COUNT`), read without reading
            // a document -- and so counting another transaction's
            // uncommitted insert, as mongod 8.2.11 does (RM-191, RM-087).
            {
                // The plan: the record count, which this server settles here.
                let _planning = crate::explain::planned_apart();
                examined = Some((0, 0));
                fast_count = true;
            }
            storage
                .collection_sizes(&ctx.db_name, &coll)
                .map_err(|e| {
                    crate::util::read_error_on_namespace(
                        e,
                        "count",
                        &format!("{}.{coll}", ctx.db_name),
                    )
                })?
                .records
        } else {
            storage
                .count_collated(&ctx.db_name, &coll, &filter, collation.as_ref())
                .map_err(|e| {
                    crate::util::read_error_on_namespace(
                        e,
                        "count",
                        &format!("{}.{coll}", ctx.db_name),
                    )
                })? as i64
        }
    };
    if view_on.is_none() {
        // mongod plans the count's query once, through its plan cache: a
        // second time would make the first's entry active.
        if !planned {
            crate::explain::order::through_cache(
                ctx.storage()?,
                &crate::explain::order::Ask {
                    db: &ctx.db_name,
                    coll: &coll,
                    filter: &filter,
                    sort: None,
                    hint: argtypes::given_hint(doc),
                    collation: collation.as_ref(),
                    vars: &Vars::new(),
                    limit: 0,
                    asked: crate::near::Asked {
                        skip,
                        limit: limit.abs(),
                        cached: true,
                        no_fields: true,
                        ..Default::default()
                    },
                },
            )
            .map_err(|e| {
                crate::util::read_error_on_namespace(e, "count", &format!("{}.{coll}", ctx.db_name))
            })?;
        }
        crate::explain::order::count_index_use(
            ctx.storage()?,
            &crate::explain::order::Ask {
                db: &ctx.db_name,
                coll: &coll,
                filter: &filter,
                sort: None,
                hint: argtypes::given_hint(doc),
                collation: collation.as_ref(),
                vars: &Vars::new(),
                limit: 0,
                asked: Default::default(),
            },
            crate::explain::order::Uses::Count,
        );
    }
    if skip > 0 && !paged {
        n = n.saturating_sub(skip).max(0);
    }
    // A negative limit counts as its size (mongod reads it as the legacy
    // "single batch" spelling of a limit).
    let limit = limit.abs();
    if limit > 0 && !paged {
        n = n.min(limit);
    }
    if fast_count && crate::profiler::profiled() {
        // One work, which reads the count (measured 8.2.11).
        stages = Some(crate::explain::stream::fast_count_stats(n, skip.max(0)));
    }
    if let Some((keys_examined, docs_examined)) = examined {
        ctx.exec_stats = Some(crate::ExecStats {
            keys_examined,
            docs_examined,
            exec_stages: stages,
            plan_summary: summary,
            ..Default::default()
        });
    }
    Ok(doc! { "n": n as i32, "ok": 1.0 })
}

/// A `count` run as mongod's plan for it runs, when a stream can run it
/// (RM-023): how many documents it counts after `skip`, up to `limit`, the
/// keys and documents it examined, its stages (`execStats`, RM-359) and the
/// plan's summary. `None`: count as before. `planned` is set once the query
/// is planned, through the plan cache when its plans are contested.
#[allow(clippy::type_complexity)]
fn count_read(
    storage: &dyn crate::Storage,
    ask: &crate::explain::order::Ask,
    skip: i64,
    limit: i64,
    planned: &mut bool,
) -> Result<Option<(i64, i64, i64, Option<Document>, Option<String>)>, StorageError> {
    let asked = crate::explain::order::Planned::Count { skip, limit };
    let Some(plan) = crate::explain::order::counted_plan(storage, ask, asked)? else {
        return Ok(None);
    };
    *planned = true;
    let input = match &plan {
        crate::explain::Node::Count(input) => input.as_ref(),
        _ => return Ok(None),
    };
    let opts = crate::explain::stream::Options {
        collation: ask.collation,
        ..Default::default()
    };
    let Some(mut stream) = crate::explain::stream::Stream::of_count(
        input, ask.db, ask.coll, ask.filter, ask.vars, &opts,
    )?
    else {
        return Ok(None);
    };
    let (n, keys, docs) = stream.count(storage, skip, limit)?;
    let stages = crate::profiler::profiled()
        .then(|| stream.count_stats(&plan, n))
        .flatten();
    let summary = crate::explain::summary::summary_of_plan(&plan, storage, ask.db, ask.coll);
    Ok(Some((n, keys, docs, stages, summary)))
}

/// Stages allowed in a pipeline-form (`u: [...]`) update
/// (`update.py::_PIPELINE_UPDATE_STAGES`).
const PIPELINE_UPDATE_STAGES: [&str; 6] = [
    "$set",
    "$addFields",
    "$unset",
    "$project",
    "$replaceRoot",
    "$replaceWith",
];

/// Make the collection an upsert names when there is none: mongod acquires it
/// as one it may create before it reads the statement, so a statement it then
/// refuses leaves an empty collection, and a hint is judged against it
/// (measured 8.2.11).
pub(crate) fn create_for_upsert(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
) -> Result<(), CommandError> {
    if !storage.collection_exists(db, coll).map_err(command_error)? {
        storage.create_collection(db, coll).map_err(command_error)?;
    }
    Ok(())
}

/// Parse-time check of an operator-form update document, mirroring
/// `secantus.update.validate_update_doc`: `Some((code, errmsg))` for an unknown
/// modifier (9), an empty update path (56), or a path conflict (40), else `None`
/// (a pure replacement or a valid operator update).
///
/// This used to check ONLY the operator names, from a private copy of the
/// modifier list, and the caller hard-coded code 9. mongod interleaves all three
/// checks in one document-order walk and the first offender wins -- so a spec
/// with both an unknown modifier and an empty path answers whichever comes
/// first. `secantus_core::update::update_spec_error` is that walk, shared with
/// the engine so the two cannot drift.
pub(crate) fn update_spec_error(u: &Document) -> Option<(i32, String)> {
    secantus_core::update::update_spec_error(u)
}

/// The parse error mongod reports for a statement that matched no document:
/// an operand it checks before reading any (RM-065). An operator-form `u`
/// only; a pipeline is checked up front.
fn unmatched_parse_error(spec: &Document) -> Option<(i32, String)> {
    let Some(Bson::Document(u)) = spec.get("u") else {
        return None;
    };
    let filters: Vec<Document> = spec
        .get("arrayFilters")
        .and_then(Bson::as_array)
        .map(|a| a.iter().filter_map(|b| b.as_document().cloned()).collect())
        .unwrap_or_default();
    secantus_core::update::update_parse_error(u, &filters)
}

/// `update` — batch update, one entry per `{q, u, multi?, upsert?}` spec. Ports
/// `commands.py::_update`. Document-, replacement-, and pipeline-form `u` all
/// apply (pipeline via `Storage::update_matching_pipeline`, diff-style oplog so
/// change streams see `operationType: "update"`). A malformed pipeline still
/// returns the faithful command-level `FailedToParse` (9) / `InvalidPipelineOperator`
/// (168).
///
/// Positional update operators (`$` / `$[]` / `$[ident]`) + `arrayFilters` apply
/// via `Storage::update_matching_array_filters` (`$` resolved from the query
/// filter, `$[ident]` from the per-statement `arrayFilters`); `let` + `collation`
/// thread through (collation forces a COLLSCAN match).
///
/// The collection `validator` is enforced on the post-apply document (read once
/// here, threaded into `Storage::update_matching`); malformed `writeConcern` is
/// rejected in `dispatch` before this handler. **Deferred:**
/// `_reject_oplog_rs_write` (writes to `local.oplog.rs`).
/// What mongod refuses about the `update` command's own fields before it runs
/// any statement: an unknown field, `updates` that is not an array of
/// documents, an unknown field of a statement. Measured 8.2.11, 2026-10-12;
/// each of these was accepted, and the field ignored.
fn update_command_problem(doc: &Document) -> Option<CommandError> {
    const FIELDS: &[&str] = &[
        "update",
        "updates",
        "ordered",
        "bypassDocumentValidation",
        "let",
        "stmtIds",
        "encryptionInformation",
        "bypassEmptyTsReplacement",
        "runtimeConstants",
        "legacyRuntimeConstants",
        "collectionUUID",
        "rawData",
    ];
    const STATEMENT_FIELDS: &[&str] = &[
        "q",
        "u",
        "c",
        "multi",
        "upsert",
        "upsertSupplied",
        "collation",
        "arrayFilters",
        "hint",
        "sort",
        "sampleId",
    ];
    let wrong_type = |path: String, value: &Bson, expected: &str| {
        CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field '{path}' is the wrong type '{}', expected type '{expected}'",
                secantus_core::query::bson_type_name(value)
            ),
        )
    };
    let missing = |path: &str| {
        CommandError::new(
            40414,
            "IDLFailedToParse",
            format!("BSON field '{path}' is missing but a required field"),
        )
    };
    let unknown = |path: String| {
        CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field '{path}' is an unknown field."),
        )
    };
    if let Some(key) = argtypes::unknown_field(doc, FIELDS) {
        return Some(unknown(format!("update.{key}")));
    }
    if let Some(problem) = doc
        .iter()
        .filter(|(k, _)| matches!(k.as_str(), "stmtId" | "stmtIds"))
        .find_map(|(k, v)| statement_id_type_problem("update", k, v))
    {
        return Some(problem);
    }
    if let Some(problem) = empty_ts_flag_problem(doc) {
        return Some(problem);
    }
    if let Err(e) = argtypes::require_bool_or_number(
        doc,
        "bypassDocumentValidation",
        "update.bypassDocumentValidation",
    ) {
        return Some(e);
    }
    if matches!(doc.get("isTimeseriesNamespace"), Some(Bson::Boolean(true))) {
        return Some(CommandError::new(
            5916400,
            "Location5916400",
            "'isTimeseriesNamespace' parameter can only be set when the request is sent on \
             system.buckets namespace",
        ));
    }
    if matches!(doc.get("encryptionInformation"), Some(Bson::Document(e)) if !e.contains_key("schema"))
    {
        return Some(missing("update.encryptionInformation.schema"));
    }
    let statements = match doc.get("updates") {
        None | Some(Bson::Null) => return Some(missing("update.updates")),
        Some(Bson::Array(statements)) => statements,
        Some(other) => return Some(wrong_type("update.updates".to_string(), other, "array")),
    };
    for (index, statement) in statements.iter().enumerate() {
        let Bson::Document(statement) = statement else {
            return Some(wrong_type(
                format!("update.updates.{index}"),
                statement,
                "object",
            ));
        };
        if let Some(key) = statement
            .keys()
            .find(|k| !k.starts_with('$') && !STATEMENT_FIELDS.contains(&k.as_str()))
        {
            return Some(unknown(format!("update.updates.{key}")));
        }
        // A statement's own types are parsed with it, so a mistyped one
        // fails the command before any statement runs: the statements ahead
        // of it were applied before the command failed (RM-461).
        //
        // `multi` and `upsert` are strict bools, unlike findAndModify's
        // `upsert`, which takes a bool OR any number. Adjacent slots,
        // different rules -- probed, not inferred.
        let typed = argtypes::require_write_statement(statement, "update")
            .and_then(|()| argtypes::require_bool_field(statement, "multi", "update.updates.multi"))
            .and_then(|()| {
                argtypes::require_bool_field(statement, "upsert", "update.updates.upsert")
            })
            .and_then(|()| {
                argtypes::require_object(statement, "collation", "update.updates.collation")
            })
            .and_then(|()| {
                argtypes::require_array_of_objects(
                    statement,
                    "arrayFilters",
                    "update.updates.arrayFilters",
                )
            })
            .and_then(|()| argtypes::require_hint(statement, "hint"))
            .and_then(|()| argtypes::require_object(statement, "c", "update.updates.c"));
        if let Err(problem) = typed {
            return Some(problem);
        }
    }
    None
}

pub fn update(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let notablescan = crate::notablescan::enabled(ctx);
    let cluster_time = crate::util::operation_cluster_time(ctx);
    update_in(
        doc,
        &ctx.db_name,
        ctx.storage()?,
        notablescan,
        crate::ts_buckets::lax(ctx),
        ctx.top_stats.as_deref(),
        cluster_time.ok_or(ctx.replica_set_name.is_none()),
    )
}

/// [`update`] against a named database: `$merge` writes its documents with
/// it, as mongod writes them with the update command. `notablescan`: the
/// server parameter is set, so a statement mongod would answer with a
/// collection scan is refused (`$merge` passes false: its `on` fields have
/// a unique index, so it never plans one). `status_counters` is the
/// server's, when the statements are an `update` command's own.
/// `cluster_time`: what `$$CLUSTER_TIME` reads, on a replica-set member;
/// else whether the server is a standalone, where reading it is refused.
/// A write statement with neither a hint nor a collation.
fn is_plain(statement: &Document) -> bool {
    !statement.contains_key("hint") && !statement.contains_key("collation")
}

pub(crate) fn update_in(
    doc: &Document,
    db_name: &str,
    storage: &dyn crate::Storage,
    notablescan: bool,
    lax_buckets: bool,
    status_counters: Option<&crate::topstats::TopStats>,
    cluster_time: Result<bson::Timestamp, bool>,
) -> HandlerResult {
    if let Some(problem) = write_parse_problem("update", doc, None) {
        return Err(problem);
    }
    let coll = coll_arg(doc, "update")?;
    if let Some(e) = crate::admin::invalid_write_namespace(db_name, &coll) {
        return Ok(e.into_reply());
    }
    let updates = array_field(doc, "updates");
    crate::operator_counters::update_stages(updates);
    // NOTE: an unresolvable `hint` is a PER-STATEMENT writeError, not a
    // command-level failure. mongod answers `ok: 1` with
    // `writeErrors: [{index, code: 2}]` and applies the other statements in the
    // batch; returning `Err` here failed the whole command and reported no
    // `n`. Probed 8.2.11 (2026-08-31) against a bogus index name on both
    // `delete` and `update`. Validation therefore lives in the loop below,
    // beside the other per-statement checks, and not in a pre-pass.
    let ordered = bool_field(doc, "ordered", true);

    let mut n = 0_i32;
    let mut n_modified = 0_i32;
    let mut upserted: Vec<Bson> = Vec::new();
    let mut write_errors: Vec<Bson> = Vec::new();

    // Command-level `let` → vars visible to `$expr` in each spec's `q` filter
    // (and to pipeline-form `u` expressions). Resolved once for the batch.
    let let_vars = crate::util::resolve_let_vars_at(doc.get("let"), cluster_time.ok());
    // mongod substitutes them before it plans a write's query too.
    let _constant_vars = secantus_core::expr_rewrite::constant_vars(&let_vars);
    let standalone = cluster_time == Err(true);

    // Collection validator on the POST-APPLY document (code 121) unless
    // `bypassDocumentValidation` or `validationAction: warn|off`. The validator
    // is read once here (no storage lock held) and threaded into the storage
    // update so it can check the rewritten doc before writing.
    let opts = storage
        .get_collection_options(db_name, &coll)
        .map_err(command_error)?;
    let validator = if bool_field(doc, "bypassDocumentValidation", false) {
        None
    } else {
        let action = opts.get_str("validationAction").unwrap_or("error");
        // `validationLevel: "off"` disables validation entirely, whatever the
        // action says — mongod checks the level first. The level was stored by
        // `create` / `collMod` and then never consulted, so a collection
        // explicitly opted OUT of validation still had it enforced.
        let level_off = opts.get_str("validationLevel").unwrap_or("strict") == "off";
        if level_off || action == "warn" || action == "off" {
            None
        } else {
            opts.get("validator").and_then(Bson::as_document).cloned()
        }
    };
    // The buckets of a time-series collection carry a validator of their own.
    let validator = if bool_field(doc, "bypassDocumentValidation", false) {
        validator
    } else {
        validator.or_else(|| crate::ts_buckets::validator_of(storage, lax_buckets, db_name, &coll))
    };
    // `validationLevel: "moderate"` applies the validator to inserts and to
    // updates of documents that ALREADY satisfy it, but exempts documents that
    // were already invalid when the validator was introduced — the level exists
    // so a validator can be added to a collection with legacy rows without
    // freezing them.
    let validator_moderate = opts.get_str("validationLevel").unwrap_or("strict") == "moderate";

    // `Some` for a time-series collection, whose updates are restricted.
    let ts_fields = crate::timeseries::Fields::of(&opts);

    // What is wrong with `let`, if anything. mongod reports it against each
    // statement, not the command.
    let let_problem = match doc.get("let") {
        Some(Bson::Document(vars)) => argtypes::let_problem(vars),
        _ => None,
    };

    // Each statement that runs is profiled on its own.
    let mut statements = crate::profiler::Statements::start(Some(storage), doc);
    for (index, spec) in updates.iter().enumerate() {
        statements.close(n, n_modified, upserted.len(), &write_errors);
        if index > 0 {
            crate::lock_manager::next_statement()?;
        }
        crate::lastop::starting_op(storage, index);
        let _access = crate::topstats::access(db_name, &coll, crate::topstats::UPDATE);
        let Bson::Document(spec) = spec else { continue };
        // The statement runs under a CurOp of its own, as mongod's
        // `performSingleUpdateOp` pushes one: listed as op `update`, the
        // statement as its command (RM-216).
        secantus_core::deadline::begin_write_statement(
            !spec.get_bool("multi").unwrap_or(false) && express_write(spec.get_document("q").ok()),
        );
        let _listed = crate::ops::list_statement_of(
            "update",
            "update",
            format!("{db_name}.{coll}"),
            crate::ops::listed_update_statement(spec),
        );

        if let Some((code, errmsg)) = &let_problem {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32, "code": *code, "errmsg": errmsg.clone(),
            }));
            if ordered {
                break;
            }
            continue;
        }
        // A time-series collection takes a multi update of its meta field
        // and no other; mongod says which rule a statement breaks before it
        // looks at the hint.
        if ts_fields.is_some() && spec.get("multi").is_some_and(crate::util::truthy) {
            run_counts::time_series(run_counts::TimeSeries::MetaUpdate);
        }
        if let Some(problem) = ts_fields
            .as_ref()
            .and_then(|f| crate::timeseries::update_problem(spec, f))
        {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32,
                "code": 72,
                "errmsg": problem,
            }));
            if ordered {
                break;
            }
            continue;
        }
        // An update with a sort reads one document (mongod 8.2.11 prints
        // `limit=1` and the sort).
        let q_spec = doc_field(spec, "q");
        let sort_given = (spec.get_document("sort").ok())
            .filter(|s| !s.is_empty() && !crate::text::sort_unread(s, &q_spec));
        let mut query = crate::explain::CanonicalQuery::plain(db_name, &coll, &q_spec);
        query.sort = sort_given;
        query.limit = sort_given.map(|_| 1);
        // mongod parses a `$text` and what stands beside it before it looks
        // for the hint's index (measured 8.2.11, 2026-12-29).
        if let Some((code, errmsg)) = text_write_problem(
            storage,
            db_name,
            &coll,
            &q_spec,
            argtypes::given_hint(spec),
            sort_given,
            spec.get_bool("upsert").unwrap_or(false),
        ) {
            // The collection an upsert makes first is left behind.
            if bool_field(spec, "upsert", false) {
                create_for_upsert(storage, db_name, &coll)?;
            }
            write_errors.push(Bson::Document(doc! {
                "index": index as i32, "code": code, "errmsg": errmsg,
            }));
            if ordered {
                break;
            }
            continue;
        }
        let hint_problem = || {
            argtypes::require_natural_hint(spec.get("hint"))
                .and_then(|()| {
                    crate::util::validate_hint(storage, db_name, &coll, spec.get("hint"), &query)
                })
                .err()
        };
        // A time-series collection's one update, of the meta field, is an
        // update of its buckets.
        if let Some(e) = ts_fields.as_ref().and_then(|_| hint_problem()) {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32,
                "code": e.code,
                "errmsg": e.errmsg.clone(),
            }));
            if ordered {
                break;
            }
            continue;
        }
        if ts_fields.is_some() {
            // The statement runs, and is profiled and logged as one.
            statements.update(
                db_name,
                &coll,
                spec,
                n,
                n_modified,
                upserted.len(),
                write_errors.len(),
            );
            let collation = crate::util::effective_collation(storage, db_name, &coll, spec)
                .ok()
                .flatten();
            match crate::ts_store::update_meta(
                storage,
                db_name,
                &coll,
                spec,
                &let_vars,
                collation.as_ref(),
            ) {
                Ok((matched, modified)) => {
                    n += matched;
                    n_modified += modified;
                }
                Err(e) => {
                    write_errors.push(Bson::Document(doc! {
                        "index": index as i32,
                        "code": e.code,
                        "errmsg": e.errmsg.clone(),
                    }));
                    if ordered {
                        break;
                    }
                }
            }
            continue;
        }
        // The statement is read with the collection held, which an upsert
        // makes first: one refused below leaves it behind.
        let upsert = bool_field(spec, "upsert", false);
        if upsert {
            create_for_upsert(storage, db_name, &coll)?;
        }
        // An upsert whose query holds `$expr` is refused for that before the
        // query is parsed, once the update is.
        let expr_upsert =
            upsert && secantus_core::update::upsert_query_has_expr(&doc_field(spec, "q"));
        // Per-statement constants (`c`): more variables, for a PIPELINE update
        // only. They were accepted and ignored, so `$$k` was an undefined
        // variable (measured 8.2.11, 2026-10-10).
        let constants = spec.get("c").and_then(Bson::as_document);
        if constants.is_some() && !matches!(spec.get("u"), Some(Bson::Array(_))) {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32,
                "code": 51198,
                "errmsg": "Constant values may only be specified for pipeline updates",
            }));
            if ordered {
                break;
            }
            continue;
        }
        let stmt_vars: std::borrow::Cow<Vars> = match constants {
            Some(c) => {
                let mut vars = let_vars.clone();
                for (name, value) in c {
                    vars.insert(name.clone(), value.clone());
                }
                std::borrow::Cow::Owned(vars)
            }
            None => std::borrow::Cow::Borrowed(&let_vars),
        };
        // `upsertSupplied`: when nothing matches, insert `c.new` as it stands
        // instead of running the pipeline over the filter's fields.
        let supplied: Option<Document> =
            if bool_field(spec, "upsert", false) && bool_field(spec, "upsertSupplied", false) {
                constants.and_then(|c| c.get_document("new").ok()).cloned()
            } else {
                None
            };

        // MongoDB 8.0's per-spec `sort`: match in sort order and update the
        // FIRST one. Probed on 8.2.11 -- `multi: true` is rejected, and an
        // upsert whose filter matches nothing still upserts. This used to
        // reject `sort` outright because we advertised 7.0; the driver `*-sort`
        // tests assert BOTH directions (`maxServerVersion: "7.99"` for the
        // rejection, `minServerVersion: "8.0"` for the support), so it moved
        // with the advertised version. Mirrors `_update` in
        // `src/secantus/commands.py`.
        let sort_spec = match spec.get("sort") {
            Some(Bson::Document(d)) if crate::text::sort_unread(d, &q_spec) => None,
            Some(Bson::Document(d)) => Some(d.clone()),
            None => None,
            Some(_) => {
                return Ok(CommandError::new(
                    2,
                    "BadValue",
                    "BSON field 'update.updates.sort' is the wrong type",
                )
                .into_reply());
            }
        };
        if sort_spec.is_some() && bool_field(spec, "multi", false) {
            return Ok(CommandError::new(
                9,
                "FailedToParse",
                "Cannot specify sort with multi=true",
            )
            .into_reply());
        }

        // `collation` is per-update-statement (inside each `updates[]` entry),
        // not a command-level field — collation-aware filter matching (COLLSCAN).
        let collation = match crate::util::effective_collation(storage, db_name, &coll, spec) {
            Ok(c) => c,
            Err(e) => {
                write_errors.push(Bson::Document(doc! {
                    "index": index as i32,
                    "code": e.code,
                    "errmsg": e.errmsg.clone(),
                }));
                if ordered {
                    break;
                }
                continue;
            }
        };
        let _active = secantus_core::collation::activate(collation.as_ref());
        let mut q = crate::text::bind(
            storage,
            db_name,
            &coll,
            &doc_field(spec, "q"),
            sort_spec
                .as_ref()
                .is_some_and(|s| crate::text::sort_by_score(s).1),
        )
        .map_err(command_error)?;
        if notablescan {
            if let Err(e) = crate::notablescan::check_in(
                storage,
                db_name,
                &crate::notablescan::Read {
                    coll: &coll,
                    filter: &q,
                    sort: sort_spec.as_ref(),
                    hint: argtypes::given_hint(spec),
                    collation: collation.as_ref(),
                    shown: Default::default(),
                },
            ) {
                write_errors.push(Bson::Document(doc! {
                    "index": index as i32,
                    "code": e.code,
                    "errmsg": e.errmsg,
                }));
                if ordered {
                    break;
                }
                continue;
            }
        }
        let multi = bool_field(spec, "multi", false);
        // A replacement document cannot apply to many documents. mongod refuses
        // the statement (measured 8.2.11, 2026-10-01); this applied it.
        let is_replacement_doc = matches!(spec.get("u"),
            Some(Bson::Document(u)) if !u.keys().any(|k| k.starts_with('$')));
        if multi && is_replacement_doc {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32,
                "code": 9,
                "errmsg": "multi update is not supported for replacement-style update",
            }));
            if ordered {
                break;
            }
            continue;
        }

        // An undefined `$$variable` in the filter or in a PIPELINE-form `u` is a
        // per-statement writeError with mongod's 17276, not the storage layer's
        // generic BadValue — and it is per statement, so an earlier one in the
        // batch still applies (probed: `n: 1` with the error at `index: 1`).
        {
            let mut bound: Vec<String> = match doc.get("let") {
                Some(Bson::Document(d)) => d.keys().cloned().collect(),
                _ => Vec::new(),
            };
            if let Some(c) = constants {
                bound.extend(c.keys().cloned());
            }
            let found = match spec.get("q") {
                Some(Bson::Document(q)) if !expr_upsert => {
                    { argtypes::expression_problem_in_filter_with(q, &bound, &stmt_vars) }
                        .map(|(c, m)| (c, m, String::new()))
                }
                _ => None,
            }
            .or_else(|| {
                spec.get("u")
                    .and_then(|u| argtypes::expression_problem_in_update(u, &bound))
            });
            if let Some((code, msg, stage)) = found {
                write_errors.push(Bson::Document(doc! {
                    "index": index as i32,
                    "code": code,
                    "errmsg": argtypes::wrap_expression_problem(&msg, &stage),
                }));
                if ordered {
                    break;
                }
                continue;
            }
        }

        // Parse-time validation of an operator-form `u`: an unknown modifier (or
        // mixing operators with replacement fields) is rejected at parse time —
        // mongod errors even against an empty / no-match collection, where the
        // apply-time engine would never run. Pipeline-form `u` is validated below.
        if !matches!(spec.get("u"), Some(Bson::Array(_))) {
            if let Some((code, errmsg)) = update_spec_error(&doc_field(spec, "u")) {
                let error = doc! {
                    "index": index as i32, "code": code, "errmsg": errmsg,
                };
                // mongod parses the update once it holds the collection, and
                // writes the refused statement's `Slow query` line (no plan,
                // no counts, `ok: 0`) before the command's (measured 8.2.11,
                // RM-608). Its acquisition is already counted on this
                // command's locks.
                crate::profiler::refused_statement(
                    db_name, &coll, "update", spec, &error, doc, false,
                );
                write_errors.push(Bson::Document(error));
                if ordered {
                    break;
                }
                continue;
            }
        }

        // An update that cannot insert leaves a collection that does not exist
        // alone. It used to create it (measured 8.2.11, 2026-10-12: the
        // collection was then listed).
        // The statement is still read first: a malformed one is refused.
        let absent = !upsert && !storage.collection_exists(db_name, &coll).unwrap_or(true);
        // `$text` needs a text index, which this server cannot search:
        // mongod's 27, missing collection included (measured 8.2.11). And a
        // standalone has no cluster time for `$$CLUSTER_TIME` to read.
        if let Some((code, errmsg)) =
            text_query_problem(storage, db_name, &coll, &doc_field(spec, "q")).or_else(|| {
                spec.get("u")
                    .and_then(|u| {
                        crate::util::cluster_time_unavailable(standalone, std::slice::from_ref(u))
                    })
                    .map(|e| (e.code, e.errmsg))
            })
        {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32, "code": code, "errmsg": errmsg,
            }));
            if ordered {
                break;
            }
            continue;
        }
        // arrayFilters (`$[ident]`) is per-update-statement. The `$` / `$[]`
        // positional operators resolve in storage regardless; `$[ident]`
        // needs these filter docs. A bad one is the statement's error
        // (`writeErrors` with `ok: 1`), so an unordered batch's others apply.
        let array_filters: Vec<Document> = spec
            .get("arrayFilters")
            .and_then(Bson::as_array)
            .map(|a| a.iter().filter_map(|b| b.as_document().cloned()).collect())
            .unwrap_or_default();
        if let Some(e) = spec
            .get("u")
            .and_then(Bson::as_document)
            .and_then(|u| argtypes::array_filters_refusal(u, &array_filters))
        {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32,
                "code": e.code,
                "errmsg": e.errmsg.clone(),
            }));
            if ordered {
                break;
            }
            continue;
        }
        if let Some(Bson::Array(stages)) = spec.get("u") {
            // Validate the shape up-front — real mongod returns a command-level
            // error for a malformed/unknown stage, not a per-op writeError.
            // A stage mongod does not know, or one with no name or two, fails
            // the command. A stage it knows but does not run in an update
            // fails the statement (measured 8.2.11, 2026-10-12).
            let mut refused: Option<(i32, String)> = None;
            for stage in stages {
                match stage {
                    Bson::Document(s) if s.len() == 1 => {
                        let name = s.keys().next().map(String::as_str).unwrap_or("");
                        if !crate::aggregate::recognized_stage(name) {
                            return Ok(CommandError::new(
                                40324,
                                "Location40324",
                                format!("Unrecognized pipeline stage name: '{name}'"),
                            )
                            .into_reply());
                        }
                        if !PIPELINE_UPDATE_STAGES.contains(&name) && refused.is_none() {
                            refused = Some((
                                72,
                                format!("{name} is not allowed to be used within an update"),
                            ));
                        }
                    }
                    _ => {
                        return Ok(CommandError::new(
                            40323,
                            "Location40323",
                            "A pipeline stage specification object must contain exactly one \
                             field.",
                        )
                        .into_reply())
                    }
                }
            }
            // What a stage holds is checked as `aggregate` checks it, and
            // reported against the statement.
            if refused.is_none() {
                refused = crate::pipeline_limits::check(stages)
                    .err()
                    .map(|e| (e.code, e.errmsg.clone()));
            }
            if refused.is_none() {
                refused = argtypes::stage_spec_error(stages).or_else(|| {
                    crate::aggregate::validate_parse(stages)
                        .and_then(|()| crate::aggregate::validate_unknown_exprs(stages))
                        .err()
                        .map(|e| (e.code, e.errmsg.clone()))
                });
            }
            if refused.is_none() && spec.get("arrayFilters").is_some_and(|f| f != &Bson::Null) {
                refused = Some((
                    9,
                    "arrayFilters may not be specified for pipeline-style updates".to_string(),
                ));
            }
            if let Some((code, errmsg)) = refused {
                write_errors.push(Bson::Document(doc! {
                    "index": index as i32, "code": code, "errmsg": errmsg,
                }));
                if ordered {
                    break;
                }
                continue;
            }
        }
        // Refused as mongod parses the statement, before any document is read.
        if expr_upsert {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32,
                "code": 224,
                "errmsg": "$expr is not allowed in the query predicate for an upsert",
            }));
            if ordered {
                break;
            }
            continue;
        }
        if index == 0 {
            crate::operator_counters::write(&q, spec.get("u"), is_plain(spec));
        }
        if let Some((code, errmsg)) = sort_spec.as_ref().and_then(argtypes::sort_spec_problem) {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32, "code": code, "errmsg": errmsg,
            }));
            if ordered {
                break;
            }
            continue;
        }
        // An unresolvable `hint` fails THIS statement, not the batch (see the
        // note above the loop), once the statement is parsed.
        if let Some(e) = hint_problem() {
            write_errors.push(Bson::Document(doc! {
                "index": index as i32,
                "code": e.code,
                "errmsg": e.errmsg.clone(),
            }));
            if ordered {
                break;
            }
            continue;
        }
        if let Some(e) = near_refusal(
            storage,
            db_name,
            &coll,
            &doc_field(spec, "q"),
            index,
            "update",
        ) {
            write_errors.push(Bson::Document(e));
            if ordered {
                break;
            }
            continue;
        }

        let statement_started = std::time::Instant::now();
        // A retryable write's entries name this statement (RM-224).
        storage.set_statement_position(Some(index));
        // Pipeline-form `u` (`[...]`) vs operator/replacement-form (`{...}`).
        // The statement's read of its documents, run as mongod's plan for
        // it runs, counting what it examines (RM-023): every match for an
        // update of many, up to the first for an update of one, under its
        // sort when it has one.
        let asked = q.clone();
        let select = || {
            crate::explain::order::write_selection(
                storage,
                &crate::explain::order::Ask {
                    db: db_name,
                    coll: &coll,
                    filter: &asked,
                    sort: sort_spec.as_ref(),
                    hint: argtypes::given_hint(spec),
                    collation: collation.as_ref(),
                    vars: &stmt_vars,
                    limit: 0,
                    asked: Default::default(),
                },
                crate::explain::order::Planned::Write {
                    delete: false,
                    multi,
                    upsert,
                    returns: false,
                },
            )
        };
        let selection = if absent {
            None
        } else {
            unless_read_fails!(select(), index, "update", write_errors, ordered)
                // Any other error fails the update's own read too.
                .unwrap_or(None)
        };
        // An update under a sort (8.0) takes the document that sorts first,
        // which the statement's read above found as mongod's plan for it
        // (UPDATE over a SORT, or over a read in the sort's order) reads it
        // (RM-376), and the write is pinned to it. A read no stream runs is
        // made here, and the filter then names what it found; nothing
        // matched -> the filter stays, so an upsert still upserts.
        if let (Some(sort), None, false) = (&sort_spec, &selection, absent) {
            let sorted = crate::explain::order::find(
                storage,
                &crate::explain::order::Ask {
                    db: db_name,
                    coll: &coll,
                    filter: &q,
                    sort: Some(sort),
                    hint: None,
                    collation: collation.as_ref(),
                    vars: &Vars::new(),
                    limit: 1,
                    // An update of one document under a sort: mongod's
                    // query has a limit of one.
                    asked: crate::near::Asked {
                        limit: 1,
                        sort: Some(sort),
                        cached: true,
                        ..Default::default()
                    },
                },
            );
            // A document the sort cannot be built for (parallel arrays, an
            // ambiguous index component) is the statement's writeError under
            // the update executor's wrapper, as on mongod 8.2.1 (RM-332); this
            // used to drop the error and update an unsorted match.
            let rows = match sorted {
                Ok(rows) => rows,
                Err(e) => {
                    write_errors.push(Bson::Document(crate::util::write_error(index, e, "update")));
                    if ordered {
                        break;
                    }
                    continue;
                }
            };
            if let Some(first) = rows.first() {
                if let Ok(d) = secantus_core::bsondoc::from_bytes(first.as_slice()) {
                    if let Some(id) = d.get("_id") {
                        q = doc! { "_id": id.clone() };
                    }
                }
            }
        }
        if let Some(sel) = selection.as_ref().filter(|s| s.pending.is_none()) {
            crate::profiler::note_statement_exec(crate::profiler::StatementExec {
                summary: Some(sel.summary.clone()),
                keys_examined: sel.keys_examined,
                docs_examined: sel.docs_examined,
                run: sel.run.clone(),
            });
        }
        // An update of ONE document changes the first its query matches in
        // the order mongod reads them.
        use crate::explain::order::Pin;
        let first = if multi || absent || selection.is_some() {
            if !absent && selection.is_none() {
                // An update of many documents reads them in no order of its
                // own, and mongod still plans it through its plan cache. A
                // read that fails here fails the update's own read too.
                let planned = crate::explain::order::through_cache(
                    storage,
                    &crate::explain::order::Ask {
                        db: db_name,
                        coll: &coll,
                        filter: &q,
                        sort: None,
                        hint: argtypes::given_hint(spec),
                        collation: collation.as_ref(),
                        vars: &stmt_vars,
                        limit: 0,
                        asked: crate::near::Asked {
                            cached: true,
                            ..Default::default()
                        },
                    },
                );
                if let Err(e) = unless_read_fails!(planned, index, "update", write_errors, ordered)
                {
                    log::warn!("planning an update of many documents: {e:?}");
                }
            }
            Pin::Store(Vec::new())
        } else {
            Pin::rows(
                unless_read_fails!(
                    crate::explain::order::write_candidates(
                        storage,
                        &crate::explain::order::Ask {
                            db: db_name,
                            coll: &coll,
                            filter: &q,
                            sort: None,
                            hint: argtypes::given_hint(spec),
                            collation: collation.as_ref(),
                            vars: &stmt_vars,
                            limit: 0,
                            asked: crate::near::Asked {
                                cached: true,
                                ..Default::default()
                            },
                        },
                    ),
                    index,
                    "update",
                    write_errors,
                    ordered
                )
                .unwrap_or(None),
            )
        };
        // The statement's interrupt point before it writes: a kill between
        // statements, or one the reads above took for an answer (RM-313).
        if let Some(e) = interrupted_statement(index, "update") {
            write_errors.push(Bson::Document(e));
            break;
        }
        // The write, over the documents the statement's read names.
        let run =
            |selection: Option<crate::explain::order::Selection>,
             first: Pin,
             q: &Document,
             write: &mut dyn FnMut(bool) -> Result<UpdateOutcome, StorageError>| {
                match selection {
                    Some(selection) => crate::explain::order::write_selected(
                        storage,
                        selection,
                        q,
                        upsert,
                        sort_spec.is_some(),
                        select,
                        |outcome: &UpdateOutcome| outcome.matched,
                        write,
                    ),
                    None => crate::explain::order::pinned(storage, first, || write(upsert)),
                }
            };
        let outcome = if let Some(Bson::Array(stages)) = spec.get("u") {
            statements.update(
                db_name,
                &coll,
                spec,
                n,
                n_modified,
                upserted.len(),
                write_errors.len(),
            );
            if absent {
                continue;
            }
            run(selection, first, &q, &mut |upsert| {
                storage.update_matching_pipeline_supplied(
                    db_name,
                    &coll,
                    &q,
                    stages,
                    multi,
                    upsert,
                    supplied.as_ref(),
                    &stmt_vars,
                    collation.as_ref(),
                    validator.as_ref(),
                    validator_moderate,
                    false,
                )
            })
        } else {
            let mut u = doc_field(spec, "u");
            if is_replacement_doc {
                if let Some(filled) = fill_empty_timestamps(&u, storage) {
                    u = filled;
                }
            }
            statements.update(
                db_name,
                &coll,
                spec,
                n,
                n_modified,
                upserted.len(),
                write_errors.len(),
            );
            if absent {
                // Nothing to read, but mongod still parses the statement.
                if let Some((code, errmsg)) = unmatched_parse_error(spec) {
                    write_errors.push(Bson::Document(doc! {
                        "index": index as i32, "code": code, "errmsg": errmsg,
                    }));
                    if ordered {
                        break;
                    }
                }
                continue;
            }
            run(selection, first, &q, &mut |upsert| {
                storage.update_matching_array_filters(
                    db_name,
                    &coll,
                    &q,
                    &u,
                    multi,
                    upsert,
                    &array_filters,
                    &stmt_vars,
                    collation.as_ref(),
                    validator.as_ref(),
                    validator_moderate,
                    false,
                )
            })
        };

        if outcome.is_ok() {
            // The statement's own query: a sort has pinned `q` to a document.
            crate::explain::order::count_index_use(
                storage,
                &crate::explain::order::Ask {
                    db: db_name,
                    coll: &coll,
                    filter: &doc_field(spec, "q"),
                    sort: sort_spec.as_ref(),
                    hint: argtypes::given_hint(spec),
                    collation: collation.as_ref(),
                    vars: &stmt_vars,
                    limit: 0,
                    asked: Default::default(),
                },
                crate::explain::order::Uses::Write {
                    delete: false,
                    multi,
                    upsert,
                    returns: false,
                },
            );
        }
        match outcome {
            Ok(outcome)
                if outcome.matched == 0
                    && outcome.upserted_id.is_none()
                    && unmatched_parse_error(spec).is_some() =>
            {
                // No document reached the engine, so its parse-time checks
                // did not run; mongod's do regardless (RM-065).
                let (code, errmsg) = unmatched_parse_error(spec).unwrap_or_default();
                write_errors.push(Bson::Document(doc! {
                    "index": index as i32, "code": code, "errmsg": errmsg,
                }));
                if ordered {
                    break;
                }
            }
            Ok(outcome) => {
                n += outcome.matched as i32;
                n_modified += outcome.modified as i32;
                pre_image_rounds(storage, db_name, &coll, outcome.modified);
                if let (true, Some(stats)) = (multi, status_counters) {
                    stats.status.many_statement(
                        true,
                        outcome.matched as u64,
                        statement_started.elapsed(),
                    );
                }
                if outcome.modified > 0 {
                    crate::transactions::note_statement(
                        index,
                        crate::transactions::StmtRecord::Update { upserted: None },
                    );
                }
                let upserted_id = outcome.upserted_id;
                if let Some(id) = upserted_id {
                    crate::transactions::note_statement(
                        index,
                        crate::transactions::StmtRecord::Update {
                            upserted: Some(id.clone()),
                        },
                    );
                    upserted.push(Bson::Document(doc! { "index": index as i32, "_id": id }));
                    n += 1;
                }
            }
            Err(StorageError::Internal(msg)) => {
                return Ok(CommandError::new(1, "InternalError", msg).into_reply())
            }
            // A write conflict fails the whole statement command-level (mongod
            // semantics), so the dispatch txn envelope attaches the transient
            // label and drivers retry the transaction.
            Err(e @ StorageError::WriteConflict) => {
                let reply = command_error(e).into_reply();
                // The statement's own line says how it failed too.
                write_errors.push(Bson::Document(doc! {
                    "index": index as i32,
                    "code": reply.get_i32("code").unwrap_or(0),
                    "errmsg": reply.get_str("errmsg").unwrap_or_default(),
                }));
                statements.close(n, n_modified, upserted.len(), &write_errors);
                return Ok(reply);
            }
            Err(e) => {
                let failing = match &e {
                    StorageError::ValidationFailure(d) => Some(d.clone()),
                    _ => None,
                };
                // An interrupt ends the batch, ordered or not (RM-313).
                let stop = ordered || is_interruption(&e);
                let mut we = interrupted_in_plan(write_error(index, e, "update"), "update");
                if let (Some(d), Some(v)) = (failing, &validator) {
                    let (errmsg, info) = validation_report(v, &d);
                    we.insert("errmsg", crate::util::exec_wrapped(errmsg, true, "update"));
                    we.insert("errInfo", info);
                }
                write_errors.push(Bson::Document(we));
                if stop {
                    break;
                }
            }
        }
    }

    statements.close(n, n_modified, upserted.len(), &write_errors);
    let mut reply = doc! { "n": n, "nModified": n_modified, "ok": 1.0 };
    if !upserted.is_empty() {
        reply.insert("upserted", upserted);
    }
    if !write_errors.is_empty() {
        reply.insert("writeErrors", write_errors);
    }
    Ok(reply)
}

// --- helpers -------------------------------------------------------------

/// Whether a statement failed because its operation was interrupted -- a
/// kill or a spent `maxTimeMS` -- which ends a write batch, ordered or not:
/// mongod 8.2.11 stops an unordered batch at the interrupted statement too
/// (measured 2026-10-27), and `dispatch` fails the command (RM-313).
fn is_interruption(e: &StorageError) -> bool {
    matches!(e, StorageError::WriteError { code, .. }
        if *code == secantus_core::deadline::MaxTimeMsExpired::CODE)
}

/// Whether mongod gives a write of one document by `query` an express plan:
/// an equality on `_id` and nothing more.
pub(crate) fn express_write(query: Option<&Document>) -> bool {
    query.is_some_and(|q| {
        q.len() == 1
            && match q.get("_id") {
                None | Some(Bson::RegularExpression(_)) => false,
                Some(Bson::Document(d)) => !d.keys().any(|k| k.starts_with('$')),
                Some(_) => true,
            }
    })
}

/// A statement interrupted while its plan ran -- in its scan or a filter's
/// expression -- under mongod's executor wrapper; one interrupted between
/// statements is bare (measured 8.2.11: the same kill of a 50-statement
/// batch answers either, by where it lands).
fn interrupted_in_plan(mut we: Document, command: &str) -> Document {
    use secantus_core::deadline::MaxTimeMsExpired as E;
    // Met waiting out another's write, it is bare (measured 8.2.11,
    // 2026-12-29: `maxTimeMS` and `killOp` of an update waiting on a
    // transaction's document).
    if secantus_core::deadline::take_backoff_interrupted() {
        return we;
    }
    if we.get_i32("code") == Ok(E::CODE) && we.get_str("errmsg") == Ok(E::MESSAGE) {
        we.insert(
            "errmsg",
            format!(
                "Plan executor error during {command} :: caused by :: {}",
                E::MESSAGE
            ),
        );
    }
    we
}

/// Statement `index`'s write error when its operation has been interrupted
/// before it writes: in the reads that pick its documents, whose poll
/// already failed (under the executor's wrapper), or between statements
/// (bare).
fn interrupted_statement(index: usize, command: &str) -> Option<Document> {
    use secantus_core::deadline::MaxTimeMsExpired as E;
    let in_plan = secantus_core::deadline::tripped();
    secantus_core::deadline::check_now().err().map(|_| {
        let we = doc! {
            "index": index as i32,
            "code": E::CODE,
            "errmsg": E::MESSAGE,
        };
        if in_plan {
            interrupted_in_plan(we, command)
        } else {
            we
        }
    })
}

/// An array-valued field as a slice, or empty.
fn array_field<'a>(doc: &'a Document, key: &str) -> &'a [Bson] {
    match doc.get(key) {
        Some(Bson::Array(a)) => a,
        _ => &[],
    }
}

/// Encode a document to BSON bytes for the storage seam.
fn encode_doc(d: &Document) -> Result<Vec<u8>, CommandError> {
    let mut bytes = Vec::new();
    crate::bsondoc::write(d, &mut bytes).map_err(|e| {
        CommandError::new(
            1,
            "InternalError",
            format!("failed to encode document: {e}"),
        )
    })?;
    Ok(bytes)
}

fn bson_array(docs: Vec<Document>) -> Vec<Bson> {
    docs.into_iter().map(Bson::Document).collect()
}

/// A write statement whose `$near` cannot run, as its `writeErrors` entry:
/// no geo index it could read (291), or a centre its `2d` index cannot hash
/// (16433, under the executor prefix). Measured 8.2.11, 2026-10-15: both
/// writes changed documents here instead.
fn near_refusal(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    index: usize,
    command: &str,
) -> Option<Document> {
    let near = match crate::near::find_near(filter) {
        Ok(Some(near)) => near,
        Ok(None) => return None,
        Err(e) => return Some(crate::util::write_error(index, e, command)),
    };
    near.check_index(storage, db, coll, Default::default(), false, None)
        .err()
        .map(|e| crate::util::write_error(index, e, command))
}

#[cfg(test)]
mod tests {
    use super::insert_retry_rounds;
    use bson::{doc, Document};

    fn at(indices: &[i32]) -> Vec<Document> {
        indices.iter().map(|i| doc! { "index": *i }).collect()
    }

    #[test]
    fn a_failed_batch_is_retried_in_mongods_rounds() {
        // Measured against mongod 8.2.11 (2026-11-27), less the batch's own round.
        assert_eq!(insert_retry_rounds(1, &at(&[0]), false), 0);
        assert_eq!(insert_retry_rounds(3, &[], false), 0);
        assert_eq!(insert_retry_rounds(2, &at(&[1]), false), 1);
        assert_eq!(insert_retry_rounds(2, &at(&[0]), false), 2);
        assert_eq!(insert_retry_rounds(2, &at(&[0]), true), 1);
        assert_eq!(insert_retry_rounds(3, &at(&[1]), false), 2);
        assert_eq!(insert_retry_rounds(3, &at(&[2]), false), 1);
        assert_eq!(insert_retry_rounds(2, &at(&[0, 1]), false), 2);
        assert_eq!(insert_retry_rounds(4, &at(&[1, 3]), false), 2);
        assert_eq!(insert_retry_rounds(5, &at(&[3]), true), 1);
    }
}
