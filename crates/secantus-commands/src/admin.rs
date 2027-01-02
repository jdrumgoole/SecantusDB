//! Collection/index DDL + introspection + db-admin commands: `create` /
//! `collMod` / `explain` / `drop` / `listCollections` / `listIndexes` /
//! `createIndexes` / `dropIndexes` / `dropDatabase` / `renameCollection` /
//! `collStats` / `dbStats` / `serverStatus` / `validate` / `profile`.
//!
//! Ports of the corresponding `commands.py` handlers, scoped to the core paths.
//!
//! `create` persists recognised options (`validator` / `validationLevel` /
//! `validationAction` / `changeStreamPreAndPostImages` / `capped` / `size` /
//! `max`); `collMod` merges the same set into an existing collection (else
//! `NamespaceNotFound`). The `insert` handler enforces `validator` (code 121).
//!
//! `create` with `viewOn` + `pipeline` registers a read-only view; `count`
//! resolves through the view's pipeline and `listCollections` reports it as
//! `type: "view"` (readOnly, no `_id` index).
//!
//! **Deferred (documented so parity is honest):**
//! * capped-size enforcement.
//! * `validator` enforcement on `findAndModify` (insert / `update` / replace are
//!   enforced — the command layer reads the validator and the storage update
//!   checks the post-apply doc; code 121, bypassable via
//!   `bypassDocumentValidation`).
//! * `listIndexes` `NamespaceNotFound` on a missing collection (returns an empty
//!   cursor instead).
//! * `dropIndexes` by key-spec document (only by name / `"*"`).
//! * `serverStatus` reports a minimal subset.
//! * `writeConcern`, `_reject_oplog_rs_write`.

use bson::{doc, Bson, Document};

use crate::argtypes;
use crate::find::split_into_cursor;
use crate::util::{as_i64, bool_field, coll_arg, command_error, docs_to_bson, encode_docs};
use crate::{CommandContext, CommandError, HandlerResult, StorageError, DEFAULT_BATCH_SIZE};

/// Collection-option keys (from `create` / `collMod`) the Rust server persists.
/// `validator` + `validationLevel`/`validationAction` drive document validation;
/// `changeStreamPreAndPostImages` drives pre-image capture; `capped`/`size`/`max`
/// are reported in stats. (`collMod`'s `index` option, which modifies an
/// index's `expireAfterSeconds` and the rest, is handled in `coll_mod_inner`.)
const STORED_COLL_OPTIONS: [&str; 11] = [
    "validator",
    "validationLevel",
    "validationAction",
    "changeStreamPreAndPostImages",
    "capped",
    "size",
    "max",
    // Persisted so the storage layer can recognise a timeseries collection and
    // relax `_id` uniqueness (mongod buckets by time; `_id` is not a key).
    "timeseries",
    // The collection's default collation — surfaced back in `listCollections`.
    "collation",
    // Round-tripped in `listCollections` so drivers see the options they set on
    // `create` (the rust driver's collection_management asserts both).
    "storageEngine",
    "indexOptionDefaults",
];

/// The largest capped-collection `size` mongod accepts (1 PB).
const CAPPED_SIZE_MAX: i64 = 1 << 50;
/// What mongod stores for a capped `max` that means "no document limit".
pub(crate) const CAPPED_MAX_UNLIMITED: i64 = i32::MAX as i64;

/// An integer as mongod reports it: int32 when it fits, int64 otherwise.
pub(crate) fn int_bson(v: i64) -> Bson {
    match i32::try_from(v) {
        Ok(n) => Bson::Int32(n),
        Err(_) => Bson::Int64(v),
    }
}

/// A capped collection's byte bound, as `create.size` / `collMod.cappedSize`
/// take it (`field` names it in the error). mongod reads any number as a
/// 64-bit integer -- a fraction is dropped, NaN is 0, an out-of-range double
/// saturates -- and then requires 1 to 1 PB. Measured on 8.2.11.
fn capped_size(field: &str, v: &Bson) -> Result<i64, CommandError> {
    let n = as_i64(v).unwrap_or(0);
    if n < 1 {
        return Err(CommandError::new(
            2,
            "BadValue",
            format!("BSON field '{field}' value must be >= 1, actual value '{n}'"),
        ));
    }
    if n > CAPPED_SIZE_MAX {
        return Err(CommandError::new(
            2,
            "BadValue",
            format!("BSON field '{field}' value must be <= {CAPPED_SIZE_MAX}, actual value '{n}'"),
        ));
    }
    Ok(n)
}

/// A capped collection's document bound (`create.max` / `collMod.cappedMax`).
/// Zero or less means no limit, which mongod stores as 2147483647; 2^31 or
/// more is refused. Measured on 8.2.11.
fn capped_max(field: &str, v: &Bson) -> Result<i64, CommandError> {
    let n = as_i64(v).unwrap_or(0);
    if n > CAPPED_MAX_UNLIMITED {
        return Err(CommandError::new(
            2,
            "BadValue",
            format!("BSON field '{field}' value must be < 2147483648, actual value '{n}'"),
        ));
    }
    Ok(if n <= 0 { CAPPED_MAX_UNLIMITED } else { n })
}

/// The subset of a command doc that maps to persisted collection options.
fn collection_option_subset(doc: &Document) -> Document {
    let mut out = Document::new();
    for k in STORED_COLL_OPTIONS {
        if let Some(v) = doc.get(k) {
            out.insert(k.to_string(), v.clone());
        }
    }
    out
}

/// Why mongod would refuse to parse `validator` as a collection validator:
/// an invalid `$jsonSchema` (9 / 14 / 2, the same check `find` runs) or an
/// unknown query operator (2 `unknown operator: $x`). Measured 8.2.11,
/// 2026-10-06 -- both used to be accepted and stored.
fn validator_problem(v: &Document) -> Option<CommandError> {
    if let Some(e) = operator_not_allowed_in_validator(v) {
        return Some(e);
    }
    let (code, why) = secantus_core::query::parse_refusal_with(v, &expression_in_validator)
        .or_else(|| samples(v).then(|| (3040500, RAND_IN_VALIDATOR.to_string())))?;
    Some(CommandError::new(
        code,
        crate::util::error_code_name(code),
        why,
    ))
}

const RAND_IN_VALIDATOR: &str = "$rand not allowed inside collection validators";

/// An `$expr` of a validator, parsed as mongod parses it: `$rand` and
/// `$function` have no place there (measured 8.2.11, 2026-12-30).
fn expression_in_validator(expr: &Bson) -> Result<(), secantus_core::fallback::Fallback> {
    use secantus_core::fallback::Fallback;
    fn barred(expr: &Bson) -> Option<(i32, &'static str)> {
        match expr {
            Bson::Document(d) => d.iter().find_map(|(op, arg)| match op.as_str() {
                "$literal" | "$const" => None,
                "$rand" => Some((3040500, RAND_IN_VALIDATOR)),
                "$function" => Some((4660800, "$function cannot be used inside a validator.")),
                _ => barred(arg),
            }),
            Bson::Array(items) => items.iter().find_map(barred),
            _ => None,
        }
    }
    let refused = barred(expr).map(|(code, why)| (code, why.to_string()));
    // Of the operators only a server with JavaScript has, mongod names the
    // place before it says it does not know one.
    if let Some((4660800, why)) = &refused {
        return Err(Fallback::mongo(4660800, why.clone()));
    }
    secantus_core::expr_parse::operand(expr)?;
    match refused.or_else(|| argtypes::expression_problem(expr, &[])) {
        Some((code, why)) => Err(Fallback::mongo(code, why)),
        None => Ok(()),
    }
}

/// Whether a `$sampleRate` in `filter` draws a number: one that keeps all, or
/// none, is a constant.
fn samples(filter: &Document) -> bool {
    filter
        .iter()
        .any(|(key, value)| match (key.as_str(), value) {
            ("$sampleRate", rate) => !matches!(sampled(rate), Some(0.0 | 1.0)),
            ("$and" | "$or" | "$nor", Bson::Array(clauses)) => {
                clauses.iter().filter_map(Bson::as_document).any(samples)
            }
            _ => false,
        })
}

fn sampled(rate: &Bson) -> Option<f64> {
    match rate {
        Bson::Double(d) => Some(*d),
        other => as_i64(other).map(|n| n as f64),
    }
}

/// The operators a validator may not hold, anywhere in it: `$where`, `$text`
/// and the sorting geo operators. They were accepted and stored.
fn operator_not_allowed_in_validator(v: &Document) -> Option<CommandError> {
    for (key, value) in v {
        match key.as_str() {
            "$where" | "$text" => {
                return Some(CommandError::new(
                    2,
                    "BadValue",
                    format!("{key} is not allowed in this context"),
                ))
            }
            "$near" | "$nearSphere" | "$geoNear" => {
                return Some(CommandError::new(
                    5626500,
                    "Location5626500",
                    "$geoNear, $near, and $nearSphere are not allowed in this context, as these \
                     operators require sorting geospatial data. If you do not need sort, consider \
                     using $geoWithin instead. Check out \
                     https://dochub.mongodb.org/core/near-sort-operation and \
                     https://dochub.mongodb.org/core/nearSphere-sort-operationfor more details.",
                ))
            }
            _ => {}
        }
        let nested = match value {
            Bson::Document(d) => operator_not_allowed_in_validator(d),
            Bson::Array(a) => a
                .iter()
                .filter_map(Bson::as_document)
                .find_map(operator_not_allowed_in_validator),
            _ => None,
        };
        if nested.is_some() {
            return nested;
        }
    }
    None
}

/// `validationLevel` / `validationAction` take a fixed set of words; anything
/// else was stored as given and then silently read as the default.
fn validation_enum_problem(doc: &Document, command: &str) -> Option<CommandError> {
    for (field, allowed) in [
        ("validationLevel", &["off", "strict", "moderate"][..]),
        ("validationAction", &["error", "warn", "errorAndLog"][..]),
    ] {
        if let Some(Bson::String(v)) = doc.get(field) {
            if !allowed.contains(&v.as_str()) {
                return Some(CommandError::new(
                    2,
                    "BadValue",
                    format!(
                        "Enumeration value '{v}' for field '{command}.{field}' is not a valid value."
                    ),
                ));
            }
        }
    }
    None
}

/// `create` — create a collection, persisting recognised options.
/// What mongod's IDL parse of `create` refuses, run ahead of the command
/// (`parse_before_locks`): its fields in document order, each unknown one
/// 40415 and each known one checked for its type (measured 8.2.11:
/// `{bogus: 1, storageEngine: 1}` is 40415, `{expireAfterSeconds: "x",
/// bogus: 1}` is 14), then the options refused on sight and the range of
/// `size` and `max`. All of it comes before the capped 72s and the
/// namespace checks, which run with the command (RM-602).
pub(crate) fn create_parse(doc: &Document) -> Result<(), CommandError> {
    for key in doc.keys() {
        if key.starts_with('$') || argtypes::is_generic_field(key) {
            continue;
        }
        if !CREATE_KNOWN_OPTIONS.contains(&key.as_str()) {
            return Err(CommandError::new(
                40415,
                "IDLUnknownField",
                format!("BSON field 'create.{key}' is an unknown field."),
            ));
        }
        match key.as_str() {
            "storageEngine" | "validator" | "timeseries" | "collation" => {
                argtypes::require_object(doc, key, &format!("create.{key}"))?
            }
            "capped" => argtypes::require_bool_or_number(doc, "capped", "create.capped")?,
            "size" | "max" => argtypes::require_number(doc, key, &format!("create.{key}"))?,
            "viewOn" | "validationLevel" | "validationAction" => {
                crate::ddl_checks::string(doc, "create", key)?
            }
            "expireAfterSeconds" => {
                argtypes::require_number(doc, "expireAfterSeconds", "create.expireAfterSeconds")?
            }
            "pipeline" => match doc.get("pipeline") {
                None | Some(Bson::Null | Bson::Array(_)) => {}
                Some(v) => {
                    return Err(CommandError::new(
                        14,
                        "TypeMismatch",
                        format!(
                            "BSON field 'create.pipeline' is the wrong type '{}', expected \
                             type 'array'",
                            secantus_core::query::bson_type_name(v)
                        ),
                    ))
                }
            },
            _ => {}
        }
    }
    crate::ddl_checks::create(doc)?;
    for (field, check) in [
        (
            "size",
            capped_size as fn(&str, &Bson) -> Result<i64, CommandError>,
        ),
        ("max", capped_max),
    ] {
        if let Some(v) = doc.get(field).filter(|v| !matches!(v, Bson::Null)) {
            check(field, v)?;
        }
    }
    Ok(())
}

pub fn create(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    create_parse(doc)?;
    // Before the namespace checks: mongod parses the command before executing it,
    // so a wrong-typed option on a MISSING collection is still the type error.
    argtypes::require_object(doc, "storageEngine", "create.storageEngine")?;
    argtypes::require_object(doc, "validator", "create.validator")?;
    argtypes::require_object(doc, "timeseries", "create.timeseries")?;
    argtypes::require_object(doc, "collation", "create.collation")?;
    crate::ddl_checks::create(doc)?;
    create_storage_engines_problem(ctx.storage()?, doc)?;
    // `capped` is bool-OR-number here; `size` / `max` are plain numeric. A null
    // in any of the three is ACCEPTED as absent and then answers the semantic
    // error ("the 'size' field is required when 'capped' is true"), not a type
    // error — which is why these use the null-tolerant validators.
    argtypes::require_bool_or_number(doc, "capped", "create.capped")?;
    argtypes::require_number(doc, "size", "create.size")?;
    argtypes::require_number(doc, "max", "create.max")?;
    // Past the type checks, two SEMANTIC rules mongod applies to the same three
    // options. A null reaches here (null means absent to the validators above),
    // which is why `capped: null, size: 4096` lands on the second one.
    let capped_true = matches!(doc.get("capped"), Some(Bson::Boolean(true)))
        || matches!(doc.get("capped"), Some(Bson::Int32(n)) if *n != 0)
        || matches!(doc.get("capped"), Some(Bson::Int64(n)) if *n != 0)
        || matches!(doc.get("capped"), Some(Bson::Double(d)) if *d != 0.0)
        || matches!(doc.get("capped"), Some(d @ Bson::Decimal128(_)) if as_i64(d) != Some(0));
    let has = |f: &str| !matches!(doc.get(f), None | Some(Bson::Null));
    // The RANGE of `size` and `max` is part of parsing the command, so it is
    // checked before the two rules below and whether or not `capped` is set:
    // `{create: "c", size: 0}` is the range error, not "needs to be true".
    let size = match doc.get("size") {
        None | Some(Bson::Null) => None,
        Some(v) => Some(capped_size("size", v)?),
    };
    let max = match doc.get("max") {
        None | Some(Bson::Null) => None,
        Some(v) => Some(capped_max("max", v)?),
    };
    if capped_true && !has("size") {
        return Err(CommandError::new(
            72,
            "InvalidOptions",
            "the 'size' field is required when 'capped' is true",
        ));
    }
    if !capped_true && (has("size") || has("max")) {
        return Err(CommandError::new(
            72,
            "InvalidOptions",
            "the 'capped' field needs to be true when either the 'size' or 'max' fields \
             are present",
        ));
    }
    let coll = coll_arg(doc, "create")?;
    if let Some(e) = invalid_collection_name(&ctx.db_name, &coll) {
        return Ok(e.into_reply());
    }
    if let Some(e) = crate::ddl_checks::namespace_too_long(&ctx.db_name, &coll) {
        return Ok(e.into_reply());
    }
    if let Some(e) = validation_enum_problem(doc, "create") {
        return Ok(e.into_reply());
    }
    // A time-series definition is checked whole, with the options it cannot
    // be combined with, before anything is created.
    let ns = format!("{}.{coll}", ctx.db_name);
    let ts_def = crate::timeseries::definition(doc, &ns)?;
    if ts_def.is_none() && coll.starts_with("system.buckets.") {
        return Ok(CommandError::new(
            20,
            "IllegalOperation",
            "Creation of a timeseries bucket collection without timeseries options is not allowed",
        )
        .into_reply());
    }
    let ts_expire = match doc.get("expireAfterSeconds") {
        Some(v) if ts_def.is_some() && !matches!(v, Bson::Null) => {
            Some(crate::timeseries::expire_after("create", v)?)
        }
        _ => None,
    };
    // A view's definition is checked when it is created, not when it is first
    // read: a pipeline that is not an array, an unknown or write stage, an
    // empty `viewOn` and a cycle were all accepted and stored.
    match doc.get("viewOn") {
        None | Some(Bson::Null | Bson::String(_)) => {}
        Some(v) => {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "BSON field 'create.viewOn' is the wrong type '{}', expected type 'string'",
                    secantus_core::query::bson_type_name(v)
                ),
            ))
        }
    }
    let view_pipeline = match doc.get("pipeline") {
        None | Some(Bson::Null) => None,
        Some(Bson::Array(p)) => Some(p.as_slice()),
        Some(v) => {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "BSON field 'create.pipeline' is the wrong type '{}', expected type 'array'",
                    secantus_core::query::bson_type_name(v)
                ),
            ))
        }
    };
    match doc.get("viewOn") {
        // A collection of that name answers "exists" before the definition
        // is looked at.
        Some(Bson::String(_))
            if ctx
                .storage()?
                .collection_exists(&ctx.db_name, &coll)
                .unwrap_or(false)
                && !crate::views::is_view(ctx.storage()?, &ctx.db_name, &coll) => {}
        Some(Bson::String(view_on)) => {
            let storage = ctx.storage()?;
            if let Some(problem) = crate::views::definition_problem(
                storage,
                &ctx.db_name,
                &coll,
                view_on,
                view_pipeline,
            ) {
                return Ok(problem.into_reply());
            }
        }
        _ if view_pipeline.is_some() => {
            return Ok(CommandError::new(
                72,
                "InvalidOptions",
                "'pipeline' requires 'viewOn' to also be specified",
            )
            .into_reply())
        }
        _ => {}
    }
    if let Some(unknown) = first_unknown_field(doc, CREATE_KNOWN_OPTIONS) {
        return Ok(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'create.{unknown}' is an unknown field."),
        )
        .into_reply());
    }
    // Build the options up front so they ride the `create` oplog entry (carried
    // by create_collection_with_options) — that's what lets PITR replay
    // reconstruct capped / validator / … rather than seeing a bare create.
    let mut opts = collection_option_subset(doc);
    // An option given as null is an option not given.
    opts = opts
        .into_iter()
        .filter(|(_, v)| !matches!(v, Bson::Null))
        .collect();
    // The default collation is stored spelled out in full, and `simple` as no
    // collation, which is how mongod stores and compares them.
    if let Some(Bson::Document(given)) = doc.get("collation") {
        match secantus_core::collation::parse_strict(
            given,
            secantus_core::collation::Context::CREATE,
        )
        .map_err(crate::util::collation_error)?
        {
            Some(c) => opts.insert("collation", c.spec().clone()),
            None => opts.remove("collation"),
        };
    }
    // A view on a view reads through both, so the two must agree.
    if let Some(Bson::String(view_on)) = doc.get("viewOn") {
        let storage = ctx.storage()?;
        let target = storage
            .get_collection_options(&ctx.db_name, view_on)
            .unwrap_or_default();
        if target.contains_key("viewOn") && target.get("collation") != opts.get("collation") {
            return Ok(CommandError::new(
                167,
                "OptionNotSupportedOnView",
                format!(
                    "View {db}.{coll} has conflicting collation with view {db}.{view_on}",
                    db = ctx.db_name
                ),
            )
            .into_reply());
        }
    }
    // An empty validator is no validator: mongod stores nothing for it.
    if matches!(opts.get("validator"), Some(Bson::Document(v)) if v.is_empty()) {
        opts.remove("validator");
    }
    // A capped collection's options are stored as mongod reports them:
    // `capped: true` whatever number said so, and integer `size` / `max`
    // (pymongo sends `size` as a double, and it used to be echoed as one).
    opts.remove("capped");
    opts.remove("size");
    opts.remove("max");
    if capped_true {
        opts.insert("capped", true);
        if let Some(size) = size {
            opts.insert("size", int_bson(size));
        }
        if let Some(max) = max {
            opts.insert("max", int_bson(max));
        }
    }
    // `viewOn` + `pipeline` makes this a read-only view of another collection
    // (mongod 3.4+). Store the source and the pipeline (under `viewPipeline` so
    // it doesn't collide with an aggregate's `pipeline`); `listCollections`
    // surfaces it as `type: "view"` and `count` resolves through it.
    if let Some(Bson::String(view_on)) = doc.get("viewOn") {
        opts.insert("viewOn", view_on.clone());
        let pipeline = doc
            .get("pipeline")
            .and_then(Bson::as_array)
            .cloned()
            .unwrap_or_default();
        opts.insert("viewPipeline", Bson::Array(pipeline));
    }
    // A collection-level TTL belongs to a clustered or time-series collection.
    if has("expireAfterSeconds") && !has("clusteredIndex") && !has("timeseries") {
        return Ok(CommandError::new(
            72,
            "InvalidOptions",
            "'expireAfterSeconds' is only supported on time-series collections or when the \
             'clusteredIndex' option is specified",
        )
        .into_reply());
    }
    // `clusteredIndex` clusters the collection on `_id` — which is already
    // SecantusDB's doc-table layout (keyed by `_id`), so this is metadata-only.
    // mongod allows it only on `{_id: 1}` with `unique: true`; normalise the
    // stored option (default name `_id_`, add `v: 2`) so listCollections /
    // listIndexes echo mongod's shape. Built before create so an invalid spec
    // rejects without leaving a half-created collection. Mirrors commands.py.
    if let Some(ci) = doc.get("clusteredIndex").and_then(Bson::as_document) {
        if let Some(v) = ci.get("v").filter(|v| as_i64(v).is_some_and(|n| n != 2)) {
            return Ok(CommandError::new(
                5_979_704,
                "Location5979704",
                format!(
                    "Invalid clusteredIndex specification {{ v: {v}, key: {{ _id: 1 }}, name: \
                     \"{}\", unique: true }}; cannot create a clusteredIndex with v={v}",
                    ci.get_str("name").unwrap_or("_id_"),
                    v = as_i64(v).unwrap_or(0),
                ),
            )
            .into_reply());
        }
        let key_ok = ci.get_document("key").is_ok_and(|k| {
            k.len() == 1
                && k.get("_id").is_some_and(|v| {
                    matches!(v, Bson::Int32(1) | Bson::Int64(1)) || v.as_f64() == Some(1.0)
                })
        });
        if !key_ok {
            return Ok(CommandError::new(
                197,
                "InvalidIndexSpecificationOption",
                "The clusteredIndex option is only supported for key: {_id: 1}",
            )
            .into_reply());
        }
        if !ci.get("unique").is_some_and(crate::util::truthy) {
            return Ok(CommandError::new(
                5979700,
                "Location5979700",
                "The clusteredIndex option requires unique: true to be specified",
            )
            .into_reply());
        }
        let name = ci.get_str("name").unwrap_or("_id_").to_string();
        opts.insert(
            "clusteredIndex",
            doc! { "v": 2i32, "key": { "_id": 1i32 }, "name": name, "unique": true },
        );
    }
    // A clustered collection's expiry is one of its options.
    if opts.contains_key("clusteredIndex") {
        if let Some(seconds) = doc.get("expireAfterSeconds").and_then(as_i64) {
            opts.insert("expireAfterSeconds", Bson::Int64(seconds));
        }
    }
    // A view keeps what defines it and nothing else: mongod takes `capped`
    // or a validator on a view and stores neither.
    if opts.contains_key("viewOn") {
        opts = opts
            .into_iter()
            .filter(|(k, _)| matches!(k.as_str(), "viewOn" | "viewPipeline" | "collation"))
            .collect();
    }
    // The definition is stored as mongod lists it: defaults filled in, and
    // after every other option.
    opts.remove("timeseries");
    if let Some(def) = &ts_def {
        if let Some(seconds) = ts_expire {
            opts.insert("expireAfterSeconds", Bson::Int64(seconds));
        }
        opts.insert("timeseries", def.clone());
    }
    let storage = ctx.storage()?;
    // The validator is parsed as the collection is created, so an existing
    // collection still answers 48 first (measured 8.2.11, 2026-10-06).
    if let Some(Bson::Document(v)) = doc.get("validator") {
        if let Some(problem) = validator_problem(v) {
            let exists = storage
                .list_collections(&ctx.db_name)
                .map_err(command_error)?
                .iter()
                .any(|c| c == &coll);
            if !exists {
                return Ok(problem.into_reply());
            }
        }
    }
    let created = storage
        .create_collection_with_options(&ctx.db_name, &coll, &opts)
        .map_err(command_error)?;
    if created {
        if let Ok(validator) = doc.get_document("validator") {
            crate::operator_counters::filter(validator);
        }
        if let Some(def) = &ts_def {
            let time = def.get_str("timeField").unwrap_or_default();
            crate::operator_counters::filter(&crate::ts_buckets::validator(time));
        }
    }
    if !created {
        // mongod answers ok when the collection already exists with the SAME
        // options -- a bare `create` of an existing collection included -- and
        // 48 quoting the existing options otherwise (measured 8.2.11,
        // 2026-10-01). This was always 48.
        let mut existing = storage
            .get_collection_options(&ctx.db_name, &coll)
            .unwrap_or_default();
        // The stored options carry the collection's UUID; it is quoted
        // separately, and is never a requested option.
        existing.remove("uuid");
        if existing == opts {
            // mongod answers this before it acquires the collection: its
            // line names `<db>.$cmd` (measured 8.2.11, RM-595).
            ctx.unacquired = true;
            return Ok(doc! { "ok": 1.0 });
        }
        // A time-series collection on either side has its own wording.
        // A view in the way is described by what it reads, or by its pipeline
        // when it reads the same thing.
        if let (Ok(on), false) = (
            existing.get_str("viewOn"),
            existing.contains_key("timeseries"),
        ) {
            let db = &ctx.db_name;
            let wanted = doc.get_str("viewOn").unwrap_or("");
            let pipeline = |d: &Document, key: &str| {
                crate::ddl_checks::spaced_value(d.get(key).unwrap_or(&Bson::Array(vec![])))
            };
            let message = if wanted == on {
                format!(
                    "namespace {ns} already exists, but with pipeline {} rather than {}",
                    pipeline(&existing, "viewPipeline"),
                    pipeline(doc, "pipeline"),
                )
            } else {
                let other = format!("{db}.{wanted}");
                format!(
                    "namespace {ns} already exists, but is a view on {db}.{on} rather than {}",
                    other.trim_end_matches('.'),
                )
            };
            return Ok(CommandError::new(48, "NamespaceExists", message).into_reply());
        }
        let message = match (existing.contains_key("timeseries"), ts_def.is_some()) {
            (true, true) => Some(format!("A timeseries collection already exists. NS: {ns}")),
            (false, true) => Some(format!("Collection {ns} already exists.")),
            (true, false) => Some(format!(
                "namespace {ns} already exists, but is a view on {db}.system.buckets.{coll} \
                 rather than {db}",
                db = ctx.db_name
            )),
            (false, false) => None,
        };
        if let Some(message) = message {
            return Ok(CommandError::new(48, "NamespaceExists", message).into_reply());
        }
        let uuid = storage
            .collection_uuid(&ctx.db_name, &coll)
            .ok()
            .and_then(|b| uuid_text(&b))
            .unwrap_or_default();
        let mut shown = format!("uuid: UUID(\"{uuid}\")");
        for (k, v) in &existing {
            shown.push_str(&format!(", {k}: {}", argtypes::render_stage_value(v)));
        }
        return Ok(CommandError::new(
            48,
            "NamespaceExists",
            format!(
                "namespace {}.{coll} already exists, but with different options: {{ {shown} }}",
                ctx.db_name
            ),
        )
        .into_reply());
    }
    // A time-series collection keeps its measurements in buckets.
    if ts_def.is_some() {
        crate::ts_store::create_buckets(storage, &ctx.db_name, &coll)?;
    }
    // A time-series collection with a meta field starts with an index on
    // the meta and time fields.
    if let Some((name, key)) = ts_def
        .as_ref()
        .and_then(|_| crate::timeseries::Fields::of(&opts))
        .and_then(|f| f.default_index())
    {
        let collation = crate::util::default_collation(storage, &ctx.db_name, &coll);
        let spec_of = |key: &Document| {
            let mut spec = doc! { "key": key.clone(), "name": name.clone() };
            if let Some(collation) = &collation {
                spec.insert("collation", collation.spec().clone());
            }
            spec
        };
        storage
            .create_index(&ctx.db_name, &coll, &name, &key, &spec_of(&key))
            .map_err(command_error)?;
        // mongod builds it over the buckets, keyed as it keys it there
        // (`{meta: 1, control.min.t: 1, control.max.t: 1}`): a read of the
        // meta field scans it (RM-457).
        if let Some(layout) = crate::ts_store::layout_of(storage, &ctx.db_name, &coll) {
            let on_buckets = crate::ts_buckets::bucket_key(&key, &layout);
            let spec = spec_of(&on_buckets);
            storage
                .create_index(
                    &ctx.db_name,
                    &crate::ts_store::buckets_ns(&coll),
                    &name,
                    &on_buckets,
                    &spec,
                )
                .map_err(command_error)?;
        }
    }
    // Its view document last, as mongod logs it (RM-740).
    if ts_def.is_some() {
        storage
            .finish_time_series_create(&ctx.db_name, &coll)
            .map_err(command_error)?;
    }
    Ok(doc! { "ok": 1.0 })
}

/// `collMod` — modify a collection's options (`validator` / `validationLevel` /
/// `validationAction` / `changeStreamPreAndPostImages`). Merges the recognised
/// options into the collection's stored blob. Errors `NamespaceNotFound` (26)
/// when the collection doesn't exist. (TTL-index `index` modification deferred.)
pub fn coll_mod(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    // mongod's reply ends with `ok`, after what the command changed.
    let mut reply = coll_mod_inner(doc, ctx)?;
    sync_bucket_indexes_after(doc, "collMod", ctx, &reply)?;
    if reply.get("ok").is_some_and(crate::util::truthy) {
        if let Some(ok) = reply.remove("ok") {
            reply.insert("ok", ok);
        }
    }
    Ok(reply)
}

/// A field of a `collMod.index`, unless it is null: one given as null is one
/// not given.
fn given_in<'a>(spec: &'a Document, field: &str) -> Option<&'a Bson> {
    spec.get(field).filter(|v| !matches!(v, Bson::Null))
}

/// The index a `collMod.index` names, by name or key pattern, or mongod's
/// refusal when it names none.
fn find_coll_mod_index(
    indexes: &[Document],
    index_spec: &Document,
    db: &str,
    coll: &str,
    time_series: bool,
) -> Result<Document, CommandError> {
    let target = if let Ok(want) = index_spec.get_str("name") {
        indexes.iter().find(|ix| ix.get_str("name") == Ok(want))
    } else if let Some(Bson::Document(want_key)) = index_spec.get("keyPattern") {
        indexes.iter().find(|ix| {
            ix.get_document("key")
                .map(|k| key_patterns_eq(k, want_key))
                .unwrap_or(false)
        })
    } else {
        return Err(CommandError::new(
            72,
            "InvalidOptions",
            "Must specify either index name or key pattern.",
        ));
    };
    if let Some(t) = target {
        return Ok(t.clone());
    }
    let wanted = match index_spec.get("name") {
        Some(Bson::String(n)) => n.clone(),
        _ => index_spec
            .get("keyPattern")
            .map(argtypes::render_stage_value)
            .unwrap_or_default(),
    };
    Err(CommandError::new(
        27,
        "IndexNotFound",
        format!(
            "cannot find index {wanted} for ns {db}.{}{coll}",
            if time_series { "system.buckets." } else { "" }
        ),
    ))
}

/// `collMod` as mongod parses it, before the command runs: its fields, their
/// types and the ranges of their values.
pub(crate) fn coll_mod_parse(doc: &Document) -> Result<(), CommandError> {
    crate::ddl_checks::coll_mod(doc)?;
    argtypes::require_object(doc, "index", "collMod.index")?;
    argtypes::require_object(doc, "validator", "collMod.validator")?;
    argtypes::require_object(
        doc,
        "changeStreamPreAndPostImages",
        "collMod.changeStreamPreAndPostImages",
    )?;
    argtypes::require_string(doc, "viewOn", "collMod.viewOn")?;
    if doc.get_str("viewOn") == Ok("") {
        return Err(CommandError::new(2, "BadValue", "'viewOn' cannot be empty"));
    }
    argtypes::require_array_of_objects(doc, "pipeline", "collMod.pipeline")?;
    if let Some(e) = validation_enum_problem(doc, "collMod") {
        return Err(e);
    }
    for field in ["cappedSize", "cappedMax"] {
        if let Some(v) = doc.get(field) {
            if !matches!(
                v,
                Bson::Null
                    | Bson::Int32(_)
                    | Bson::Int64(_)
                    | Bson::Double(_)
                    | Bson::Decimal128(_)
            ) {
                // Not `argtypes::require_number`: collMod lists the numeric
                // types in its own order.
                return Err(CommandError::new(
                    14,
                    "TypeMismatch",
                    format!(
                        "BSON field 'collMod.{field}' is the wrong type '{}', expected types \
                         '[double, int, long, decimal]'",
                        secantus_core::query::bson_type_name(v)
                    ),
                ));
            }
        }
    }
    if let Some(v) = given_in(doc, "cappedSize") {
        capped_size("cappedSize", v)?;
    }
    if let Some(v) = given_in(doc, "cappedMax") {
        capped_max("cappedMax", v)?;
    }
    // An unknown field is refused, not ignored (measured 8.2.11, 2026-10-01).
    if let Some(unknown) = doc
        .keys()
        .skip(1)
        .find(|k| !COLLMOD_FIELDS.contains(&k.as_str()) && !argtypes::is_generic_field(k))
    {
        return Err(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'collMod.{unknown}' is an unknown field."),
        ));
    }
    if !matches!(
        doc.get("pipeline"),
        None | Some(Bson::Null | Bson::Array(_))
    ) {
        argtypes::require_array(doc, "pipeline", "collMod.pipeline")?;
    }
    crate::ddl_checks::coll_mod_index_fields(doc)?;
    argtypes::require_object(doc, "timeseries", "collMod.timeseries")?;
    if let Ok(change) = doc.get_document("timeseries") {
        crate::timeseries::check_change(change)?;
    }
    Ok(())
}

fn coll_mod_inner(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    coll_mod_parse(doc)?;
    let capped_size_arg = match doc.get("cappedSize") {
        None | Some(Bson::Null) => None,
        Some(v) => Some(capped_size("cappedSize", v)?),
    };
    let capped_max_arg = match doc.get("cappedMax") {
        None | Some(Bson::Null) => None,
        Some(v) => Some(capped_max("cappedMax", v)?),
    };
    let coll = match doc.get("collMod") {
        Some(Bson::String(s)) => s.clone(),
        _ => {
            return Err(CommandError::new(
                2,
                "BadValue",
                "collMod requires a string collection name",
            ))
        }
    };
    let new_pipeline = doc.get_array("pipeline").ok().cloned();
    if let Some(refused) = crate::ddl_checks::coll_mod_time_series_alone(doc, &coll)? {
        return Err(refused);
    }
    let storage = ctx.storage()?;
    let exists = storage
        .list_collections(&ctx.db_name)
        .map_err(command_error)?
        .iter()
        .any(|c| c == &coll);
    if !exists {
        return Ok(CommandError::new(26, "NamespaceNotFound", "ns does not exist").into_reply());
    }
    {
        let options = storage
            .get_collection_options(&ctx.db_name, &coll)
            .unwrap_or_default();
        if let Some(refused) = crate::ddl_checks::coll_mod_on(doc, &options) {
            return Err(refused);
        }
    }
    if let Some(Bson::Document(v)) = doc.get("validator") {
        if let Some(mut problem) = validator_problem(v) {
            problem.errmsg = format!(
                "Parsing of collection validator failed :: caused by :: {}",
                problem.errmsg
            );
            return Ok(problem.into_reply());
        }
        crate::operator_counters::filter(v);
    }
    // `viewOn` / `pipeline` redefine a view and nothing else; a view takes
    // none of a collection's options. Until 2026-10-09 a view's `collMod` was
    // stored under the wrong key and changed nothing.
    let is_view = crate::views::is_view(storage, &ctx.db_name, &coll);
    let given = |f: &str| !matches!(doc.get(f), None | Some(Bson::Null));
    let new_view_on = doc.get_str("viewOn").ok().map(String::from);
    if is_view {
        const NOT_ON_A_VIEW: [&str; 6] = [
            "expireAfterSeconds",
            "validator",
            "validationLevel",
            "validationAction",
            "index",
            "changeStreamPreAndPostImages",
        ];
        if let Some(option) = doc
            .keys()
            .find(|k| NOT_ON_A_VIEW.contains(&k.as_str()) && given(k))
        {
            return Ok(CommandError::new(
                72,
                "InvalidOptions",
                format!("option not supported on a view: {option}"),
            )
            .into_reply());
        }
        if new_view_on.is_some() || new_pipeline.is_some() {
            let current = storage
                .get_collection_options(&ctx.db_name, &coll)
                .unwrap_or_default();
            let view_on = new_view_on
                .clone()
                .or_else(|| current.get_str("viewOn").ok().map(String::from))
                .unwrap_or_default();
            if let Some(problem) = crate::views::definition_problem(
                storage,
                &ctx.db_name,
                &coll,
                &view_on,
                new_pipeline.as_deref(),
            ) {
                return Ok(problem.into_reply());
            }
        }
    } else if let Some(option) = ["pipeline", "viewOn"].into_iter().find(|f| given(f)) {
        return Ok(CommandError::new(
            72,
            "InvalidOptions",
            format!("option only supported on a view: {option}"),
        )
        .into_reply());
    }
    // A time-series collection takes a wider bucket and a TTL, and none of
    // the validation options; `timeseries` belongs to no other collection.
    let stored_options = storage
        .get_collection_options(&ctx.db_name, &coll)
        .unwrap_or_default();
    let ts_now = stored_options.get_document("timeseries").ok();
    let mut ts_changes = Document::new();
    match ts_now {
        Some(current) => {
            // mongod looks the index up, and refuses its `prepareUnique`,
            // before it refuses any other option (8.2.11, RM-998).
            if let Some(Bson::Document(index_spec)) = doc.get("index") {
                let indexes = storage
                    .list_indexes(&ctx.db_name, &coll)
                    .map_err(command_error)?;
                let target =
                    match find_coll_mod_index(&indexes, index_spec, &ctx.db_name, &coll, true) {
                        Ok(t) => t,
                        Err(missing) => return Ok(missing.into_reply()),
                    };
                // A conversion to unique is checked before `prepareUnique`.
                if index_spec.get("unique").and_then(Bson::as_bool) == Some(true)
                    && !target.get_bool("unique").unwrap_or(false)
                    && !target.get_bool("prepareUnique").unwrap_or(false)
                {
                    return Ok(CommandError::new(
                        72,
                        "InvalidOptions",
                        "Cannot make index unique with 'prepareUnique=false'. Run collMod to set \
                         it first.",
                    )
                    .into_reply());
                }
                if given_in(index_spec, "prepareUnique").is_some() {
                    return Ok(CommandError::new(
                        72,
                        "InvalidOptions",
                        "cannot set 'prepareUnique' for indexes of a time-series collection.",
                    )
                    .into_reply());
                }
            }
            const NOT_ON_TIME_SERIES: [&str; 4] = [
                "validator",
                "validationLevel",
                "validationAction",
                "changeStreamPreAndPostImages",
            ];
            if let Some(option) = doc
                .keys()
                .find(|k| NOT_ON_TIME_SERIES.contains(&k.as_str()) && given(k))
            {
                return Ok(CommandError::new(
                    72,
                    "InvalidOptions",
                    format!("option not supported on a time-series collection: {option}"),
                )
                .into_reply());
            }
            if let Some(Bson::Document(change)) = doc.get("timeseries") {
                ts_changes.insert("timeseries", crate::timeseries::modified(current, change)?);
            }
        }
        None if given("timeseries") => {
            return Ok(CommandError::new(
                72,
                "InvalidOptions",
                "option only supported on a time-series collection: timeseries",
            )
            .into_reply());
        }
        None => {}
    }
    // A time-series collection's and a clustered one's own TTL; any other
    // collection's was refused above.
    match doc.get("expireAfterSeconds") {
        None => {}
        Some(Bson::String(s)) if s == "off" => {
            ts_changes.insert("expireAfterSeconds", Bson::Null);
        }
        Some(Bson::String(s)) => {
            return Ok(CommandError::new(
                72,
                "InvalidOptions",
                format!(
                    "Invalid string value for the 'clusteredIndex::expireAfterSeconds' \
                     option. Got: '{s}'. Accepted value is 'off'"
                ),
            )
            .into_reply());
        }
        Some(v) => {
            let seconds = crate::timeseries::expire_after("collMod", v)?;
            ts_changes.insert("expireAfterSeconds", Bson::Int64(seconds));
        }
    }
    let mut reply = doc! { "ok": 1.0 };
    // What an index change logs: `o.index` names the index and each option
    // that changed, `o2.indexOptions_old` what each was (`{}` for a
    // conversion to unique), and nothing at all when nothing changed
    // (mongod 8.2.11).
    let mut index_logged: Option<(Document, Document)> = None;
    // Index modification: `collMod {index: {keyPattern|name, prepareUnique|unique|expireAfterSeconds}}`.
    if let Some(Bson::Document(index_spec)) = doc.get("index") {
        let indexes = storage
            .list_indexes(&ctx.db_name, &coll)
            .map_err(command_error)?;
        let names_one = ["name", "keyPattern"]
            .iter()
            .any(|f| given_in(index_spec, f).is_some());
        // Before the index is looked for (mongod 8.2.11).
        if names_one
            && !["expireAfterSeconds", "hidden", "unique", "prepareUnique"]
                .iter()
                .any(|f| given_in(index_spec, f).is_some())
        {
            return Ok(CommandError::new(
                72,
                "InvalidOptions",
                "no expireAfterSeconds, hidden, unique, or prepareUnique field",
            )
            .into_reply());
        }
        let target = match find_coll_mod_index(
            &indexes,
            index_spec,
            &ctx.db_name,
            &coll,
            ts_now.is_some(),
        ) {
            Ok(t) => t,
            Err(e) => return Ok(e.into_reply()),
        };
        let target_name = target.get_str("name").unwrap_or("").to_string();
        let mut log_change = |field: &str, new: Bson, old: Option<Bson>| {
            let (new_doc, old_doc) = index_logged
                .get_or_insert_with(|| (doc! {"name": target_name.clone()}, Document::new()));
            new_doc.insert(field, new);
            if let Some(old) = old {
                old_doc.insert(field, old);
            }
        };
        // mongod applies `expireAfterSeconds`, then `hidden`, then `unique`,
        // whatever order the command gives them (measured 8.2.11, RM-734): the
        // order the spec lists the fields they add.
        let new_expiry = if let Some(new_expiry) = given_in(index_spec, "expireAfterSeconds") {
            // Checked as mongod checks it (measured 8.2.11, 2026-10-10). Every
            // one of these used to be stored: a string, a negative number, and
            // a TTL on a compound index, which then deleted documents.
            let invalid = |why: &str| CommandError::new(72, "InvalidOptions", why).into_reply();
            let seconds = match new_expiry {
                Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => {
                    as_i64(new_expiry).unwrap_or(0)
                }
                other => {
                    return Ok(CommandError::new(
                        14,
                        "TypeMismatch",
                        format!(
                            "BSON field 'collMod.index.expireAfterSeconds' is the wrong type \
                             '{}', expected types '[long, int, decimal, double]'",
                            secantus_core::query::bson_type_name(other)
                        ),
                    )
                    .into_reply())
                }
            };
            if seconds < 0 {
                return Ok(invalid(
                    "TTL index 'expireAfterSeconds' option cannot be less than 0",
                ));
            }
            let target_key = target.get_document("key").cloned().unwrap_or_default();
            if target_name == "_id_" {
                return Ok(invalid("the _id field does not support TTL indexes"));
            }
            if target_key.len() > 1 {
                return Ok(invalid(
                    "TTL indexes are single-field indexes, compound indexes do not support TTL",
                ));
            }
            // A value past int32 is stored, and reported, as int32's largest.
            Some(seconds.min(i64::from(i32::MAX)))
        } else {
            None
        };
        // Checked before the expiry, `hidden` or `prepareUnique` is applied, so
        // one of these refusals changes nothing, and a conversion to unique
        // needs an index already prepared, not one this command prepares.
        let already_unique = target.get_bool("unique").unwrap_or(false);
        let prepared = target.get_bool("prepareUnique").unwrap_or(false);
        if index_spec.get("unique").and_then(Bson::as_bool) == Some(false) {
            return Ok(
                CommandError::new(2, "BadValue", "Cannot make index non-unique").into_reply(),
            );
        }
        // The conversion is a second step: the index must already be refusing
        // new duplicates.
        if index_spec.get("unique").and_then(Bson::as_bool) == Some(true)
            && !already_unique
            && !prepared
        {
            return Ok(CommandError::new(
                72,
                "InvalidOptions",
                "Cannot make index unique with 'prepareUnique=false'. Run collMod to set it \
                 first.",
            )
            .into_reply());
        }
        if ts_now.is_some() && given_in(index_spec, "prepareUnique").is_some() {
            return Ok(CommandError::new(
                72,
                "InvalidOptions",
                "cannot set 'prepareUnique' for indexes of a time-series collection.",
            )
            .into_reply());
        }
        if let Some(seconds) = new_expiry {
            // Both as int64, and no `_old` for an index that had no TTL.
            if let Some(old) = target.get("expireAfterSeconds").and_then(as_i64) {
                reply.insert("expireAfterSeconds_old", old);
            }
            reply.insert("expireAfterSeconds_new", seconds);
            log_change(
                "expireAfterSeconds",
                Bson::Int32(seconds as i32),
                target.get("expireAfterSeconds").cloned(),
            );
            storage
                .set_index_options(
                    &ctx.db_name,
                    &coll,
                    &target_name,
                    &doc! {"expireAfterSeconds": seconds as i32},
                )
                .map_err(command_error)?;
        }
        // `hidden` was accepted and ignored: the reply said ok and the index
        // stayed as it was. The reply names the change only when there is one.
        if let Some(hide) = index_spec.get("hidden").and_then(Bson::as_bool) {
            if target_name == "_id_" {
                return Ok(CommandError::new(2, "BadValue", "can't hide _id index").into_reply());
            }
            let hidden = target.get_bool("hidden").unwrap_or(false);
            if hidden != hide {
                reply.insert("hidden_old", hidden);
                reply.insert("hidden_new", hide);
                log_change("hidden", Bson::Boolean(hide), Some(Bson::Boolean(hidden)));
                storage
                    .set_index_options(&ctx.db_name, &coll, &target_name, &doc! {"hidden": hide})
                    .map_err(command_error)?;
            }
        }
        // `prepareUnique` arms the index: new dup writes are rejected (11000)
        // while pre-existing duplicates are tolerated — the staging step before
        // a `unique: true` conversion.
        if let Some(prep) = index_spec.get("prepareUnique").and_then(Bson::as_bool) {
            // The reply names the change only when there is one, and a unique
            // index has nothing left to prepare.
            if !already_unique && prep != prepared {
                reply.insert("prepareUnique_old", prepared);
                reply.insert("prepareUnique_new", prep);
                log_change(
                    "prepareUnique",
                    Bson::Boolean(prep),
                    Some(Bson::Boolean(prepared)),
                );
                storage
                    .set_index_options(
                        &ctx.db_name,
                        &coll,
                        &target_name,
                        &doc! {"prepareUnique": prep},
                    )
                    .map_err(command_error)?;
            }
        }
        // `unique: true` converts the index; if any docs already share a key the
        // conversion is refused with 359 and the offending `_id` groups reported
        // as `violations`. Mirrors commands.py::_coll_mod.
        if index_spec.get("unique").and_then(Bson::as_bool) == Some(true)
            && !target.get_bool("unique").unwrap_or(false)
        {
            let dups = storage
                .find_index_duplicates(&ctx.db_name, &coll, &target_name)
                .map_err(command_error)?;
            if !dups.is_empty() {
                let violations: Vec<Bson> = dups
                    .into_iter()
                    .map(|ids| Bson::Document(doc! {"ids": ids}))
                    .collect();
                let mut reply = CommandError::new(
                    359,
                    "CannotConvertIndexToUnique",
                    "Cannot convert the index to unique. Please resolve conflicting documents \
                     before running collMod again.",
                )
                .into_reply();
                reply.insert("violations", violations);
                return Ok(reply);
            }
            // A dry run stops at having found nothing in the way.
            if doc.get("dryRun").is_some_and(crate::util::truthy) {
                return Ok(reply);
            }
            reply.insert("unique_new", true);
            log_change("unique", Bson::Boolean(true), None);
            storage
                .set_index_options(
                    &ctx.db_name,
                    &coll,
                    &target_name,
                    &doc! {"unique": true, "prepareUnique": false},
                )
                .map_err(command_error)?;
        }
    }
    let mut opts = collection_option_subset(doc);
    // An option given as null is an option not given.
    opts = opts
        .into_iter()
        .filter(|(_, v)| !matches!(v, Bson::Null))
        .collect();
    // The `timeseries` field of a `collMod` is a change, not a definition:
    // what is stored is the definition it produces.
    opts.remove("timeseries");
    opts.extend(ts_changes);
    // What the command said, for the change event; the defaults written out
    // below are not part of it (mongod 8.2.11).
    let mut given = opts.clone();
    // A time-series change itself and a TTL's `"off"`, not what they are
    // stored as (RM-740).
    if ts_now.is_some() {
        if let Some(Bson::Document(change)) = doc.get("timeseries") {
            given.insert("timeseries", crate::timeseries::logged_change(change)?);
        }
    }
    if let Some(Bson::String(off)) = doc.get("expireAfterSeconds") {
        given.insert("expireAfterSeconds", off.clone());
    }
    // A `collMod` that touches validation leaves the collection with BOTH
    // `validationLevel` and `validationAction` written out (the defaults
    // where neither was ever given). An empty validator removes the
    // validator while keeping them; it is stored empty, which validates
    // nothing, and `listCollections` leaves it out. Measured on 8.2.11.
    if ["validator", "validationLevel", "validationAction"]
        .iter()
        .any(|f| opts.contains_key(*f))
    {
        let current = storage
            .get_collection_options(&ctx.db_name, &coll)
            .unwrap_or_default();
        for (field, default) in [("validationLevel", "strict"), ("validationAction", "error")] {
            if !opts.contains_key(field) {
                let kept = current.get_str(field).unwrap_or(default).to_string();
                opts.insert(field, kept);
            }
        }
    }
    // Each of `viewOn` and `pipeline` replaces its own half of the view's
    // definition and leaves the other as it was.
    if is_view {
        if let Some(view_on) = new_view_on {
            opts.insert("viewOn", view_on);
        }
        if let Some(pipeline) = new_pipeline {
            opts.insert("viewPipeline", pipeline);
        }
    }
    // `cappedSize` / `cappedMax` re-bound a capped collection. Nothing is
    // evicted here; the next insert brings the collection within the new
    // bounds, as on mongod. They were accepted and ignored until 2026-10-09.
    if capped_size_arg.is_some() || capped_max_arg.is_some() {
        if !storage
            .collection_is_capped(&ctx.db_name, &coll)
            .map_err(command_error)?
        {
            return Ok(
                CommandError::new(72, "InvalidOptions", "Collection must be capped.").into_reply(),
            );
        }
        if let Some(size) = capped_size_arg {
            opts.insert("size", int_bson(size));
        }
        if let Some(max) = capped_max_arg {
            opts.insert("max", int_bson(max));
        }
    }
    // The change event and the oplog name them as the command did, first and
    // as 64-bit integers, the fraction dropped and a `cappedMax` of 0 or less
    // as sent (measured 8.2.11).
    let given = {
        let mut recorded = Document::new();
        for (field, set) in [
            ("cappedSize", capped_size_arg.is_some()),
            ("cappedMax", capped_max_arg.is_some()),
        ] {
            if let (true, Some(n)) = (set, doc.get(field)) {
                recorded.insert(field, Bson::Int64(as_i64(n).unwrap_or(0)));
            }
        }
        if let Some((new, old)) = index_logged {
            recorded.insert("index", new);
            // Not an option of the command: the storage moves it to `o2`.
            recorded.insert("indexOptions_old", old);
        }
        recorded.extend(given);
        recorded
    };
    // `coll_mod` (not `set_collection_options`) so a `showExpandedEvents` change
    // stream sees the resulting `modify` event.
    storage
        .coll_mod_recording(&ctx.db_name, &coll, &opts, &given)
        .map_err(command_error)?;
    Ok(reply)
}

/// Whether two index key patterns are equal (same fields, same order, same
/// `±1` direction regardless of the numeric BSON type they're encoded as).
fn key_patterns_eq(a: &Document, b: &Document) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|((ak, av), (bk, bv))| ak == bk && as_i64(av) == as_i64(bv))
}

/// What mongod tells a cursor whose collection was dropped under it.
pub(crate) fn dropped_reason(storage: &dyn crate::Storage, db: &str, coll: &str) -> String {
    format!(
        "collection dropped. UUID {}",
        collection_uuid_text(storage, db, coll)
    )
}

pub(crate) fn collection_uuid_text(storage: &dyn crate::Storage, db: &str, coll: &str) -> String {
    // Asking for the id of a collection that is not there would register it.
    if !storage.collection_exists(db, coll).unwrap_or(false) {
        return String::new();
    }
    storage
        .collection_uuid(db, coll)
        .ok()
        .and_then(|b| uuid_text(&b))
        .unwrap_or_default()
}

/// `drop` as mongod's IDL parses it, before the command runs. A
/// command refused here never ran -- no `Slow query` line, no profile entry,
/// not a connection's first command (RM-386, measured 8.2.11).
pub(crate) fn drop_parse(doc: &Document) -> Result<(), CommandError> {
    if let Some(field) = argtypes::unknown_field(
        doc,
        &["drop", "collectionUUID", "dropSystemBucketsCollection"],
    ) {
        return Err(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'drop.{field}' is an unknown field."),
        ));
    }
    Ok(())
}

/// `drop` — drop a collection.
pub fn drop(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    drop_parse(doc)?;
    let coll = coll_arg(doc, "drop")?;
    let ns = format!("{}.{}", ctx.db_name, coll);
    // mongod keeps the profiler's collection while it writes to it.
    if coll == crate::profiler::PROFILE_COLLECTION
        && ctx
            .profiler
            .as_ref()
            .is_some_and(|p| p.settings(&ctx.db_name).level != 0)
    {
        return Err(CommandError::new(
            20,
            "IllegalOperation",
            "turn off profiling before dropping system.profile collection",
        ));
    }
    let storage = ctx.storage()?;
    // `system.views` holds every view's definition: dropping it drops them
    // all. It used to answer ok and leave the views in place.
    if coll == "system.views" {
        let views: Vec<String> = storage
            .list_collections(&ctx.db_name)
            .map_err(command_error)?
            .into_iter()
            .filter(|c| crate::views::is_view(storage, &ctx.db_name, c))
            .collect();
        for view in &views {
            storage
                .drop_collection(&ctx.db_name, view)
                .map_err(command_error)?;
        }
        // The definitions are a stored collection of their own since
        // storage-model phase 7; it goes too, as mongod's does.
        let stored = storage
            .drop_collection(&ctx.db_name, "system.views")
            .map_err(command_error)?;
        if views.is_empty() && !stored {
            return Ok(doc! { "ok": 1.0 });
        }
        return Ok(doc! { "nIndexesWas": 1_i32, "ns": ns, "ok": 1.0 });
    }
    // Kill the collection's cursors BEFORE the storage drop, not after: the
    // drop emits an oplog entry that wakes any awaitData getMore parked on a
    // tailable cursor, and that getMore must observe the tombstone set here so
    // it reports "collection dropped" instead of re-polling a collection that
    // is already gone. Non-tailable cursors are removed outright, so a later
    // getMore is CursorNotFound (mongo-c-driver's error_document/getmore).
    // Mirrors commands.py::_drop.
    if let Ok(cursors) = ctx.cursors() {
        cursors.kill_namespace(&ns, &dropped_reason(storage, &ctx.db_name, &coll));
    }
    // mongod reports the index count the collection HAD, `_id_` included -- 3
    // for a collection with two secondary indexes, where this always said 1
    // (measured 8.2.11, 2026-09-30). A collection that does not exist lists
    // nothing, and that branch reports no count at all.
    // `system.profile` alone has no `_id` index to count.
    let n_indexes = match storage.list_indexes(&ctx.db_name, &coll) {
        Ok(ix) if coll == crate::profiler::PROFILE_COLLECTION => ix.len(),
        Ok(ix) => ix.len().max(1),
        Err(_) => 1,
    };
    // The indexes of a build the drop aborted count (mongod 8.2.11).
    let n_indexes = n_indexes + crate::index_builds::take_aborted().len();
    // A time-series collection has no `_id` index to count, and a clustered
    // collection does not count its clustered key (measured 8.2.11).
    let n_indexes = if storage
        .get_collection_options(&ctx.db_name, &coll)
        .is_ok_and(|o| o.contains_key("timeseries") || o.contains_key("clusteredIndex"))
    {
        n_indexes - 1
    } else {
        n_indexes
    };
    let was_view = crate::views::is_view(storage, &ctx.db_name, &coll);
    // A time-series collection's buckets go with it, in the storage's drop
    // (one entry, as mongod logs it; RM-740).
    if crate::ts_store::layout_of(storage, &ctx.db_name, &coll).is_some() {
        crate::ts_store::forget_buckets(storage, &ctx.db_name, &coll)?;
    }
    let existed = storage
        .drop_collection(&ctx.db_name, &coll)
        .map_err(command_error)?;
    if !existed {
        // Modern mongod treats `drop` of a non-existent collection as an
        // idempotent success (`{ok: 1}`), not a NamespaceNotFound error. The
        // ok:1 shape also lets dispatch attach a `writeConcernError` for an
        // unsatisfiable write concern — pymongo's test_drop_collection drops an
        // already-absent collection with w:50 and asserts a WriteConcernError.
        // Mirrors commands.py::_drop.
        return Ok(doc! { "ok": 1.0 });
    }
    // A view had no indexes to count: mongod answers `{ns, ok}`, and keeps
    // its `top` record.
    if was_view {
        return Ok(doc! { "ns": ns, "ok": 1.0 });
    }
    crate::topstats::dropped(&ctx.db_name, &coll);
    // mongod's field order: the count first, then the namespace.
    Ok(doc! { "nIndexesWas": n_indexes as i32, "ns": ns, "ok": 1.0 })
}

/// `secantusAdmin.backupArchive` — force a checkpoint and tar the WiredTiger home
/// into `outputPath` (a server-side path) for point-in-time recovery. The on-disk
/// and oplog formats match the Python server, so either server's restore tooling
/// reads the result. Mirrors the Python `secantusAdmin.backupArchive` command.
pub fn backup_archive(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let output_path = doc.get_str("outputPath").unwrap_or("");
    if output_path.is_empty() {
        return Err(CommandError::new(
            14,
            "TypeMismatch",
            "secantusAdmin.backupArchive requires outputPath: <string>",
        ));
    }
    let storage = ctx.storage()?;
    let (path, size_bytes) = storage.create_archive(output_path).map_err(command_error)?;
    Ok(doc! { "path": path, "sizeBytes": size_bytes as i64, "ok": 1.0 })
}

/// `secantusAdmin.pruneOplog` — drop oplog rows past the retention window now,
/// returning `{pruned, ok}`. An operator-driven immediate sweep (the storage
/// engine also prunes opportunistically on every emit). Mirrors the Python
/// `secantusAdmin.pruneOplog` command.
pub fn prune_oplog(_doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let storage = ctx.storage()?;
    let pruned = storage.prune_oplog().map_err(command_error)?;
    Ok(doc! { "pruned": pruned as i64, "ok": 1.0 })
}

/// `secantusAdmin.pruneTtl` — run TTL pruning across every collection now,
/// returning `{pruned, ok}` (the docs deleted). Lets callers force a
/// deterministic pass instead of waiting for the background cadence. Mirrors
/// the Python `secantusAdmin.pruneTtl` command.
pub fn prune_ttl(_doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let storage = ctx.storage()?;
    let pruned = storage.prune_ttl_all().map_err(command_error)?;
    Ok(doc! { "pruned": pruned as i64, "ok": 1.0 })
}

/// `secantusAdmin.restoreArchive` — extract a backup archive (from
/// `backupArchive`) into `targetDir`, a fresh directory the operator then points
/// a *new* server at (the running server's storage is untouched — same
/// side-channel model as the Python command and real mongod's "stop, swap
/// dbpath, start"). Required: `archivePath`, `targetDir`. Optional
/// `allowExisting` (bool, default false) overlays into a non-empty target.
/// Returns `{targetDir, fileCount, archive, ok}`. Mirrors the Python
/// `secantusAdmin.restoreArchive` command.
pub fn restore_archive(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let archive_path = doc.get_str("archivePath").unwrap_or("");
    if archive_path.is_empty() {
        return Err(CommandError::new(
            14,
            "TypeMismatch",
            "secantusAdmin.restoreArchive requires archivePath: <string>",
        ));
    }
    let target_dir = doc.get_str("targetDir").unwrap_or("");
    if target_dir.is_empty() {
        return Err(CommandError::new(
            14,
            "TypeMismatch",
            "secantusAdmin.restoreArchive requires targetDir: <string>",
        ));
    }
    let allow_existing = doc.get_bool("allowExisting").unwrap_or(false);
    let storage = ctx.storage()?;
    let (abs_target, abs_archive, file_count) = storage
        .restore_archive(archive_path, target_dir, allow_existing)
        // A failed restore (missing/invalid archive, non-empty target) is a
        // caller error, not an internal fault — mirror the Python handler's
        // IllegalOperation(20) rather than InternalError.
        .map_err(|e| CommandError::new(20, "IllegalOperation", command_error(e).errmsg))?;
    Ok(doc! {
        "targetDir": abs_target,
        "fileCount": file_count as i64,
        "archive": abs_archive,
        "ok": 1.0,
    })
}

/// `secantusAdmin.archiveBaseSnapshot` — take a PITR v2 base snapshot into
/// `archiveDir` (`base-<head>.tar.gz`). Pair with a server started with
/// `--oplog-archive-dir <archiveDir>` so pruned oplog rows are archived as
/// segments there too; recovery then stitches the newest base ≤ T plus the
/// segments. Mirrors the Python `secantusAdmin.archiveBaseSnapshot` command.
pub fn archive_base_snapshot(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let archive_dir = doc.get_str("archiveDir").unwrap_or("");
    if archive_dir.is_empty() {
        return Err(CommandError::new(
            14,
            "TypeMismatch",
            "secantusAdmin.archiveBaseSnapshot requires archiveDir: <string>",
        ));
    }
    let storage = ctx.storage()?;
    let (path, size_bytes) = storage
        .archive_base_snapshot(archive_dir)
        .map_err(command_error)?;
    Ok(doc! { "path": path, "sizeBytes": size_bytes as i64, "ok": 1.0 })
}

/// `listCollections` as mongod's IDL parses it, before the command runs: its
/// fields and their types. The filter is parsed as it runs (measured 8.2.11:
/// `filter: {$bogus: 1}` counts). A command refused here never ran -- no
/// `Slow query` line, no profile entry, not a connection's first command
/// (RM-386, measured 8.2.11).
pub(crate) fn list_collections_parse(doc: &Document) -> Result<(), CommandError> {
    argtypes::require_object(doc, "filter", "listCollections.filter")?;
    argtypes::require_object(doc, "cursor", "listCollections.cursor")?;
    argtypes::require_cursor_options(doc, "listCollections.cursor")?;
    argtypes::require_bool_field(doc, "nameOnly", "listCollections.nameOnly")?;
    match doc.get("authorizedCollections") {
        None | Some(Bson::Null | Bson::Boolean(_)) => {}
        Some(other) => {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "BSON field 'listCollections.authorizedCollections' is the wrong type \
                     '{}', expected type 'bool'",
                    secantus_core::query::bson_type_name(other)
                ),
            ))
        }
    }
    const FIELDS: &[&str] = &[
        "listCollections",
        "cursor",
        "filter",
        "nameOnly",
        "authorizedCollections",
        "includePendingDrops",
    ];
    if let Some(key) = argtypes::unknown_field(doc, FIELDS) {
        return Err(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'listCollections.{key}' is an unknown field."),
        ));
    }
    Ok(())
}

/// `listCollections` — a cursor over the collections in the database, honouring
/// `filter` (a query predicate over each entry) and `nameOnly`. Each entry's
/// `options` reflects the collection's stored options (capped / validator /
/// collation / timeseries / …) so drivers introspecting them see the real
/// values. Mirrors `commands._list_collections`.
pub fn list_collections(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    list_collections_parse(doc)?;
    // mongod parses the filter before it lists anything, so an operator it
    // does not know is refused even when nothing would have been tested.
    if let Some(Bson::Document(f)) = doc.get("filter") {
        if let Some((code, msg)) = secantus_core::query::parse_refusal(f) {
            return Err(CommandError::new(
                code,
                crate::util::error_code_name(code),
                msg,
            ));
        }
    }
    let storage = ctx.storage()?;
    let cursors = ctx.cursors()?;
    let filter = doc
        .get("filter")
        .and_then(Bson::as_document)
        .filter(|d| !d.is_empty());
    let name_only = bool_field(doc, "nameOnly", false);
    let mut names = listed_collection_names(storage, &ctx.db_name, ctx.replica_set_name.is_some())?;
    // `authorizedCollections` lists only the collections the user has any
    // action on, which leaves out a system collection unless the user has
    // `anyResource` or that collection's name (measured 8.2.11: `read` on
    // the database lists `c1` and `c2` and not `system.views`).
    if bool_field(doc, "authorizedCollections", false) {
        if let Some(az) = crate::rbac::enforced(ctx)? {
            let db = ctx.db_name.clone();
            names.retain(|n| {
                az.any_action_on(&crate::privileges::Resource::Ns {
                    db: db.clone(),
                    collection: n.clone(),
                })
            });
        }
    }
    let mut entries = collection_entries(storage, &ctx.db_name, &names)?;
    // With `nameOnly` the filter sees what is returned, the name and the
    // type: `{"options.capped": true}` then matches nothing (mongod 8.2.11).
    if name_only {
        for e in &mut entries {
            let name = e.get_str("name").unwrap_or("").to_string();
            let ty = e.get_str("type").unwrap_or("collection").to_string();
            *e = doc! { "name": name, "type": ty };
        }
    }
    // A name that is not UTF-8 is listed, and filtered, as the string of
    // its bytes (RM-222).
    for e in &mut entries {
        if let Some(Bson::String(n)) = e.get("name") {
            if n.contains('\0') {
                let v = crate::names::name_value(n);
                e.insert("name", v);
            }
        }
        if let Some(Bson::Document(o)) = e.get_mut("options") {
            if let Some(Bson::String(n)) = o.get("viewOn") {
                if n.contains('\0') {
                    let v = crate::names::name_value(n);
                    o.insert("viewOn", v);
                }
            }
        }
    }
    if let Some(f) = filter {
        entries.retain(|e| {
            secantus_core::query::matches(e, f, &secantus_core::vars::Vars::new(), None)
                .unwrap_or(false)
        });
    }
    let ns = format!("{}.$cmd.listCollections", ctx.db_name);
    // Honour `cursor: {batchSize: N}` so a client that asks for a small batch
    // gets a real getMore (drivers' "listCollections getMore is monitored"
    // tests force this); absent ⇒ the wire default.
    let batch_size = doc
        .get("cursor")
        .and_then(Bson::as_document)
        .and_then(|c| c.get("batchSize"))
        .and_then(as_i64)
        .unwrap_or(DEFAULT_BATCH_SIZE as i64);
    let (first, cid) = split_into_cursor(encode_docs(entries)?, batch_size, &ns, cursors, true)?;
    Ok(doc! {
        "cursor": { "id": Bson::Int64(cid), "ns": ns, "firstBatch": docs_to_bson(first)? },
        "ok": 1.0,
    })
}

/// `listCollections`' entry for each of `names` in `db`, followed by those
/// of what mongod keeps beside them and this server derives: a
/// `system.buckets.<name>` per time-series collection, and `system.views`.
pub(crate) fn collection_entries(
    storage: &dyn crate::storage::Storage,
    db: &str,
    names: &[String],
) -> Result<Vec<Document>, CommandError> {
    let mut entries: Vec<Document> = Vec::with_capacity(names.len());
    // A time-series collection's bucket collection is listed beside it,
    // with the options mongod shows (below), not as it is stored.
    let names: Vec<&String> = names
        .iter()
        .filter(|n| crate::ts_buckets::bucketed(storage, db, n).is_none())
        .collect();
    for n in names {
        let mut options = storage
            .get_collection_options(db, n)
            .map_err(command_error)?;
        // A `viewOn` collection is a read-only view: type "view", readOnly true,
        // no `_id` index, and the stored `viewPipeline` surfaces as `pipeline`.
        let is_view = options.contains_key("viewOn");
        if let Some(p) = options.remove("viewPipeline") {
            options.insert("pipeline", p);
        }
        // `uuid` is an internal option (the collection identity) — it's surfaced
        // under `info.uuid`, not as a collection option. Strip it from `options`.
        options.remove("uuid");
        let options = secantus_core::viewdefs::listed_options(&options);
        let coll_type = if is_view {
            "view"
        } else if options.contains_key("timeseries") {
            "timeseries"
        } else {
            "collection"
        };
        // `info.uuid` is BinData(4) — driver CollectionSpecification readers
        // (e.g. the go driver) read it as a Binary, so it must be present and the
        // right type.
        let mut info = doc! { "readOnly": is_view };
        // A view is a definition, not a collection: it has no uuid. Nor is
        // a time-series collection, whose buckets' entry has it (measured
        // 8.2.12).
        let no_uuid = is_view || coll_type == "timeseries";
        let uuid = if db == "local" && n == "oplog.rs" {
            Ok(crate::serverinfo::oplog_uuid(storage))
        } else {
            storage.collection_uuid(db, n)
        };
        if let (false, Ok(uuid)) = (no_uuid, uuid) {
            if uuid.len() == 16 {
                info.insert(
                    "uuid",
                    Bson::Binary(bson::Binary {
                        subtype: bson::spec::BinarySubtype::Uuid,
                        bytes: uuid,
                    }),
                );
            }
        }
        // mongod 8.2.11 marks every collection of `config` as one its
        // debug dump leaves out, after the uuid (measured 2026-10-28).
        if db == "config" {
            info.insert("configDebugDump", false);
        }
        // Captured before `options` is moved into the entry below.
        // An oplog has no `_id` index either (`autoIndexId: false`).
        let is_clustered = options.contains_key("clusteredIndex")
            || options.get("autoIndexId") == Some(&Bson::Boolean(false));
        let mut entry = doc! {
            "name": n,
            "type": coll_type,
            "options": Bson::Document(options),
            "info": info,
        };
        // A clustered collection has no separate `_id_` index (the clustering
        // key IS the index), so mongod omits `idIndex` for it — same as views.
        // Nor has `system.profile` (mongod 8.2.11).
        if !is_view
            && !is_clustered
            && coll_type != "timeseries"
            && n.as_str() != crate::profiler::PROFILE_COLLECTION
        {
            let mut id_index = doc! {
                "v": 2,
                "key": { "_id": 1 },
                "name": "_id_",
            };
            let collation = entry
                .get_document("options")
                .ok()
                .and_then(|o| o.get_document("collation").ok());
            if let Some(collation) = collation {
                id_index.insert("collation", collation.clone());
            }
            entry.insert("idIndex", id_index);
        }
        entries.push(entry);
    }
    // What mongod keeps views and time-series collections in: `system.views`,
    // and a `system.buckets.<name>` per time-series collection. The view
    // definitions are rows of the catalog here; the buckets are stored
    // (`ts_store`) and listed with the options mongod shows for them.
    let mut derived: Vec<Document> = Vec::new();
    for entry in &entries {
        let (Ok(name), Ok("timeseries")) = (entry.get_str("name"), entry.get_str("type")) else {
            continue;
        };
        let Ok(definition) = entry
            .get_document("options")
            .and_then(|o| o.get_document("timeseries"))
        else {
            continue;
        };
        let time = definition.get_str("timeField").unwrap_or_default();
        let mut info = doc! { "readOnly": false };
        let buckets = crate::ts_store::buckets_ns(name);
        match storage.collection_uuid(db, &buckets) {
            Ok(uuid) if uuid.len() == 16 => {
                info.insert(
                    "uuid",
                    Bson::Binary(bson::Binary {
                        subtype: bson::spec::BinarySubtype::Uuid,
                        bytes: uuid,
                    }),
                );
            }
            _ => {
                if let Ok(uuid) = storage.collection_uuid(db, name) {
                    info.insert("uuid", crate::ts_buckets::derived_uuid(&uuid, 1));
                }
            }
        }
        derived.push(doc! {
            "name": format!("{}{name}", crate::ts_buckets::BUCKETS_PREFIX),
            "type": "collection",
            "options": {
                "validator": crate::ts_buckets::validator(time),
                "clusteredIndex": true,
                "timeseries": definition.clone(),
            },
            "info": info,
        });
    }
    // A store keeps it as a collection (storage-model phase 7), listed
    // above; only one without it gets the derived entry.
    if entries
        .iter()
        .any(|e| matches!(e.get_str("type"), Ok("view" | "timeseries")))
        && !entries
            .iter()
            .any(|e| e.get_str("name") == Ok("system.views"))
    {
        derived.push(doc! {
            "name": "system.views",
            "type": "collection",
            "options": {},
            "info": {
                "readOnly": false,
                "uuid": crate::ts_buckets::derived_uuid(db.as_bytes(), 2),
            },
            "idIndex": { "v": 2, "key": { "_id": 1 }, "name": "_id_" },
        });
    }
    // Each bucket namespace follows its collection, and `system.views` is
    // last. mongod's own order is not one a client can rely on.
    for entry in derived {
        let after = entry
            .get_str("name")
            .ok()
            .and_then(|n| n.strip_prefix(crate::ts_buckets::BUCKETS_PREFIX))
            .and_then(|base| entries.iter().position(|e| e.get_str("name") == Ok(base)));
        match after {
            Some(i) => entries.insert(i + 1, entry),
            None => entries.push(entry),
        }
    }
    Ok(entries)
}

/// The collections `listCollections` names in `db`. `set_member`: this
/// server is a replica-set member, whose oplog is `local.oplog.rs`.
pub(crate) fn listed_collection_names(
    storage: &dyn crate::storage::Storage,
    db: &str,
    set_member: bool,
) -> Result<Vec<String>, CommandError> {
    let mut names = storage.list_collections(db).map_err(command_error)?;
    // A set member's oplog is `local.oplog.rs`. Here it is the oplog table,
    // with no catalog entry, so it is added by name.
    if db == "local" && set_member && !names.iter().any(|n| n == "oplog.rs") {
        names.push("oplog.rs".to_string());
        names.sort();
    }
    Ok(names)
}

/// `listIndexes` as mongod's IDL parses it, before the command runs. A
/// command refused here never ran -- no `Slow query` line, no profile entry,
/// not a connection's first command (RM-386, measured 8.2.11).
pub(crate) fn list_indexes_parse(doc: &Document) -> Result<(), CommandError> {
    // Nullable here, unlike aggregate's -- mongod accepts `cursor: null`.
    argtypes::require_object(doc, "cursor", "listIndexes.cursor")?;
    argtypes::require_cursor_options(doc, "listIndexes.cursor")?;
    const FIELDS: &[&str] = &[
        "listIndexes",
        "cursor",
        "includeBuildUUIDs",
        "includeIndexBuildInfo",
        "isTimeseriesNamespace",
        "rawData",
    ];
    if let Some(key) = argtypes::unknown_field(doc, FIELDS) {
        return Err(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'listIndexes.{key}' is an unknown field."),
        ));
    }
    Ok(())
}

/// `listIndexes` — a cursor over the indexes of a collection.
pub fn list_indexes(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    list_indexes_parse(doc)?;
    let coll = coll_arg(doc, "listIndexes")?;
    let storage = ctx.storage()?;
    let oplog = ctx.db_name == "local" && coll == "oplog.rs" && ctx.replica_set_name.is_some();
    let Some(mut indexes) = listed_indexes(storage, &ctx.db_name, &coll, oplog)? else {
        // A collection that exists always has at least the synthesised `_id_`
        // index, so none at all means the namespace doesn't exist — mongod
        // errors NamespaceNotFound (mongo-ruby-driver `Index::View#each ...
        // collection does not exist`). Mirrors commands.py's `if not indexes`.
        return Ok(CommandError::new(
            26,
            "NamespaceNotFound",
            format!("ns does not exist: {}.{}", ctx.db_name, coll),
        )
        .into_reply());
    };
    // An index being built is listed after the finished ones (mongod
    // 8.2.11, RM-187); `includeBuildUUIDs` names its build beside it and
    // `includeIndexBuildInfo` describes the build, wrapping every spec.
    let with_uuids = doc
        .get("includeBuildUUIDs")
        .is_some_and(crate::util::truthy);
    let with_info = doc
        .get("includeIndexBuildInfo")
        .is_some_and(crate::util::truthy);
    if with_info {
        indexes = indexes
            .into_iter()
            .map(|spec| doc! {"spec": spec})
            .collect();
    }
    for build in storage.index_builds(Some(&ctx.db_name), Some(&coll)) {
        let uuid = Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Uuid,
            bytes: build.uuid.to_vec(),
        });
        let opid = ctx
            .ops
            .as_ref()
            .and_then(|ops| ops.index_build_opid(&build.uuid));
        for spec in &build.indexes {
            let spec = listed_spec(spec.clone());
            indexes.push(if with_info {
                let mut info = doc! {
                    "buildUUID": uuid.clone(),
                    "method": "Hybrid",
                    "phase": build.phase,
                    "phaseStr": build.phase_str.clone(),
                };
                if let Some(opid) = opid {
                    info.insert("opid", opid);
                }
                info.insert("resumable", true);
                info.insert("replicationState", doc! {"state": "In progress"});
                doc! {"indexBuildInfo": info, "spec": spec}
            } else if with_uuids {
                doc! {"buildUUID": uuid.clone(), "spec": spec}
            } else {
                spec
            });
        }
    }
    // mongod reports a listIndexes cursor under the PLAIN collection namespace
    // (`db.coll`), not a `$cmd.` pseudo-namespace -- probed on 8.3.4. That is
    // also what drivers put in the follow-up getMore's `collection` field, so a
    // `$cmd.listIndexes.<coll>` namespace failed the getMore ownership check and
    // made the second batch unreachable (CursorNotFound), i.e. listIndexes could
    // not be paginated at all. Contrast `listCollections`, which really is
    // `db.$cmd.listCollections` on mongod, and the collectionless `aggregate: 1`
    // form, which really is `db.$cmd.aggregate` -- both already correct.
    let ns = format!("{}.{}", ctx.db_name, coll);
    index_cursor(doc, indexes, &ns, ctx)
}

/// The reply to a `listIndexes` of `ns`: a cursor over `indexes`.
pub(crate) fn index_cursor(
    doc: &Document,
    indexes: Vec<Document>,
    ns: &str,
    ctx: &CommandContext,
) -> HandlerResult {
    let cursors = ctx.cursors()?;
    // Honour `cursor: {batchSize: N}` so a client asking for a small batch gets a
    // real getMore round-trip (the Go driver's
    // `TestIndexView/list/getMore_commands_are_monitored` asserts a getMore fires
    // at batchSize 2); absent ⇒ the wire default. Mirrors `list_collections`.
    let batch_size = doc
        .get("cursor")
        .and_then(Bson::as_document)
        .and_then(|c| c.get("batchSize"))
        .and_then(as_i64)
        .unwrap_or(DEFAULT_BATCH_SIZE as i64);
    // A negative batchSize is rejected, not clamped. mongo-ruby-driver's
    // `Collection#indexes when a session is provided` uses `batch_size: -100`
    // as its deliberately-failing operation and asserts an OperationFailure.
    // Mirrors `commands._list_indexes`.
    if batch_size < 0 {
        // 6.0 answered 51024 Location51024 here; 8.x answers 2 BadValue with
        // the same message. Mirrors `commands._require_non_negative_number`.
        return Ok(CommandError::new(
            2,
            "BadValue",
            format!("BSON field 'batchSize' value must be >= 0, actual value {batch_size}"),
        )
        .into_reply());
    }
    let (first, cid) = split_into_cursor(encode_docs(indexes)?, batch_size, ns, cursors, true)?;
    Ok(doc! {
        "cursor": { "id": Bson::Int64(cid), "ns": ns, "firstBatch": docs_to_bson(first)? },
        "ok": 1.0,
    })
}

/// The indexes of `db.coll` as `listIndexes` lists them, `None` when the
/// collection does not exist. `oplog`: the collection is a set member's
/// oplog, which exists and has no index at all.
pub(crate) fn listed_indexes(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    oplog: bool,
) -> Result<Option<Vec<Document>>, CommandError> {
    let mut indexes = storage.list_indexes(db, coll).map_err(command_error)?;
    // `system.profile` exists and has no index at all (mongod creates it
    // without one), like a set member's oplog.
    let unindexed = coll == crate::profiler::PROFILE_COLLECTION
        && storage.collection_exists(db, coll).unwrap_or(false);
    if indexes.is_empty() && !oplog && !unindexed {
        return Ok(None);
    }
    // `_id_` is always listed first, as on mongod. The rest come back in name
    // order here (mongod: creation order), which put an index named `$**_1`
    // or `A_1` ahead of it.
    indexes.sort_by_key(|ix| ix.get_str("name") != Ok("_id_"));
    // `hidden` is listed only on an index that is hidden.
    for ix in &mut indexes {
        if ix.get_bool("hidden") == Ok(false) {
            ix.remove("hidden");
        }
        // Listed only while it is armed: a unique index has nothing to prepare.
        if ix.get_bool("prepareUnique") == Ok(false) || ix.get_bool("unique") == Ok(true) {
            ix.remove("prepareUnique");
        }
    }
    // A time-series collection has no `_id` index to list.
    if storage
        .get_collection_options(db, coll)
        .is_ok_and(|o| o.contains_key("timeseries"))
    {
        indexes.retain(|ix| ix.get_str("name") != Ok("_id_"));
    }
    // `multikey` is SecantusDB's internal catalog flag. mongod keeps the
    // equivalent in the durable catalog and never echoes it from `listIndexes`
    // (probed 6.0.16) — drivers see it only as explain's `isMultiKey`. Keep it
    // off the wire. Mirrors commands.py.
    // `collationKeys`, `buildSeq`, `binDataOrder` and `multikeyPaths` are
    // likewise this catalog's own; mongod has no such fields.
    for ix in &mut indexes {
        ix.remove("multikey");
        ix.remove("collationKeys");
        ix.remove("buildSeq");
        ix.remove("binDataOrder");
        ix.remove("multikeyPaths");
        // The key a time-series collection's index was asked for with.
        if let Some(Bson::Document(original)) = ix.remove(TS_ORIGINAL_SPEC) {
            if let Ok(key) = original.get_document("key") {
                ix.insert("key", key.clone());
            }
        }
        *ix = listed_spec(std::mem::take(ix));
    }
    // The `_id` index of a collection with a default collation carries it.
    if let Some(default) = crate::util::default_collation(storage, db, coll) {
        for ix in &mut indexes {
            if ix.get_str("name") == Ok("_id_") {
                ix.insert("collation", default.spec().clone());
            }
        }
    }
    // A clustered collection's clustering key IS its index: mongod reports a
    // single entry carrying `clustered: true` (with the user's name) in place of
    // the synthesised `_id_`. Mirrors commands.py.
    let options = storage.get_collection_options(db, coll).unwrap_or_default();
    // mongod's own clustered collections (`config.system.preimages`) carry
    // the legacy form, `clusteredIndex: true`, whose index is the default
    // one (measured 8.2.11).
    let legacy = options.get_bool("clusteredIndex") == Ok(true);
    let legacy_spec = Document::new();
    let clustered_spec = if legacy {
        Ok(&legacy_spec)
    } else {
        options.get_document("clusteredIndex")
    };
    if let Ok(ci) = clustered_spec {
        let mut clustered = doc! {
            "v": ci.get_i32("v").unwrap_or(2),
            "key": { "_id": 1i32 },
            "name": ci.get_str("name").unwrap_or("_id_").to_string(),
            "unique": true,
        };
        // The collection's own expiry is its clustered index's (measured
        // 8.2.11, 2026-10-13); it was left out.
        if let Some(seconds) = options.get("expireAfterSeconds") {
            // As an int where it fits one, which is how mongod lists it.
            let listed = match crate::util::as_i64(seconds).map(i32::try_from) {
                Some(Ok(n)) => Bson::Int32(n),
                _ => seconds.clone(),
            };
            clustered.insert("expireAfterSeconds", listed);
        }
        clustered.insert("clustered", true);
        let mut rest: Vec<Document> = indexes
            .into_iter()
            .filter(|ix| ix.get_str("name") != Ok("_id_"))
            .collect();
        indexes = std::iter::once(clustered).chain(rest.drain(..)).collect();
    }
    Ok(Some(indexes))
}

/// Whether a BSON value is "falsy" the way mongod treats default index options
/// (`hidden` / `sparse` / `unique`): `false`, `0`, `0.0`, or null.
fn is_falsy(v: &Bson) -> bool {
    match v {
        Bson::Boolean(b) => !b,
        Bson::Int32(i) => *i == 0,
        Bson::Int64(i) => *i == 0,
        Bson::Double(d) => *d == 0.0,
        Bson::Null => true,
        _ => false,
    }
}

/// Whether a command's write concern waits for its last op to be majority
/// committed or journaled once the command is done: on a member of a replica
/// set, under `majority` (the default) or `j: true`.
fn waits_for_commit_point(ctx: &CommandContext, doc: &Document) -> bool {
    ctx.replica_set_name.is_some()
        && doc.get_document("writeConcern").map_or(true, |wc| {
            wc.get_bool("j").unwrap_or(false)
                || wc.get("w").is_none_or(|w| w.as_str() == Some("majority"))
        })
}

/// Whether the one member here can give `createIndexes` the `commitQuorum`
/// it asks for, which mongod looks at whether or not there is an index to
/// build (measured 8.2.11).
fn commit_quorum_problem(
    doc: &Document,
    ctx: &CommandContext,
) -> Result<Option<CommandError>, CommandError> {
    let Some(asked) = given_in(doc, "commitQuorum") else {
        return Ok(None);
    };
    let asked = crate::generic::commit_quorum(asked)?;
    if ctx.replica_set_name.is_none() {
        return Ok(Some(CommandError::new(
            2,
            "BadValue",
            "Standalones can't specify commitQuorum",
        )));
    }
    if ctx.db_name == "local" {
        return Ok(Some(CommandError::new(
            2,
            "BadValue",
            "commitQuorum is supported only for two phase index builds with commit quorum support \
             enabled ",
        )));
    }
    Ok(match asked {
        Bson::Int32(n) if n > 1 => Some(CommandError::new(
            278,
            "UnsatisfiableCommitQuorum",
            "Not enough data-bearing nodes to satisfy commit quorum",
        )),
        Bson::String(mode) if !matches!(mode.as_str(), "majority" | "votingMembers") => {
            Some(CommandError::new(
                79,
                "UnknownReplWriteConcern",
                format!("No write concern mode named '{mode}' found in replica set configuration"),
            ))
        }
        _ => None,
    })
}

/// `createIndexes` — create one or more indexes (auto-creating the collection).
pub fn create_indexes(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let reply = create_indexes_inner(doc, ctx);
    match &reply {
        Ok(reply) => crate::index_build_counts::answered(
            reply.get_i32("code").unwrap_or(0),
            reply.get_str("errmsg").unwrap_or_default(),
        ),
        Err(e) => crate::index_build_counts::answered(e.code, &e.errmsg),
    }
    let reply = reply?;
    sync_bucket_indexes_after(doc, "createIndexes", ctx, &reply)?;
    Ok(reply)
}

/// A time-series collection's index changed: make its copies over the
/// buckets as many (RM-701). `name` is the command that ran.
fn sync_bucket_indexes_after(
    doc: &Document,
    name: &str,
    ctx: &mut CommandContext,
    reply: &Document,
) -> Result<(), CommandError> {
    if !reply.get("ok").is_some_and(crate::util::truthy) {
        return Ok(());
    }
    let Ok(coll) = doc.get_str(name) else {
        return Ok(());
    };
    let storage = ctx.storage()?;
    crate::ts_store::sync_bucket_indexes(storage, &ctx.db_name, coll)
}

fn create_indexes_inner(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    // `indexes` is an array of specs; a scalar there used to report ok:1 and
    // create NOTHING, so a driver believed an index existed that did not.
    // An explicit `indexes: null` means ABSENT on 8.x (40414), identical to
    // omitting it; the fields INSIDE a spec quote the whole spec back. Neither
    // follows the generic families -- probed per slot.
    argtypes::require_index_specs(doc)?;
    if let Some(bson::Bson::Array(specs)) = doc.get("indexes") {
        for (at, spec) in specs.iter().enumerate() {
            if let bson::Bson::Document(spec) = spec {
                let ts = doc.get_str("createIndexes").ok().and_then(|coll| {
                    ctx.storage()
                        .ok()?
                        .get_collection_options(&ctx.db_name, coll)
                        .ok()
                });
                // mongod translates a time-series collection's index spec to
                // its buckets before it validates it (RM-854).
                let fields = ts.as_ref().and_then(crate::timeseries::Fields::of);
                let raw = ctx.bucket_specs.is_some();
                if let Some(e) =
                    fields.and_then(|f| crate::timeseries::index_problem(spec, &f, raw))
                {
                    let layout = ts.as_ref().and_then(crate::ts_buckets::Layout::of);
                    let sent = ctx.bucket_specs.as_ref();
                    return Ok(requoted(e, at, spec, layout.as_ref(), sent).into_reply());
                }
                if let Some(problem) = index_spec_fields_problem(spec) {
                    let layout = ts.as_ref().and_then(crate::ts_buckets::Layout::of);
                    let sent = ctx.bucket_specs.as_ref();
                    return Ok(requoted(problem, at, spec, layout.as_ref(), sent).into_reply());
                }
            }
        }
    }
    let coll = coll_arg(doc, "createIndexes")?;
    if let Some(e) = crate::admin::invalid_write_namespace(&ctx.db_name, &coll) {
        return Ok(e.into_reply());
    }
    let storage = ctx.storage()?;
    let mut specs: Vec<Bson> = match doc.get("indexes") {
        Some(Bson::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    // A clustered spec matching a clustered collection's clustered index is
    // an index that already exists (RM-858): mongod drops it from the
    // request and builds the rest.
    let mut clustered_existed = false;
    if specs
        .iter()
        .any(|s| matches!(s, Bson::Document(s) if s.contains_key("clustered")))
    {
        let exists = storage
            .collection_exists(&ctx.db_name, &coll)
            .map_err(command_error)?;
        let clustered_index = if exists {
            storage
                .get_collection_options(&ctx.db_name, &coll)
                .ok()
                .and_then(|o| o.get_document("clusteredIndex").ok().cloned())
        } else {
            None
        };
        let mut kept = Vec::with_capacity(specs.len());
        for spec in specs {
            match &spec {
                Bson::Document(s) if s.contains_key("clustered") => {
                    match clustered_spec_existing(s, exists, clustered_index.as_ref()) {
                        Ok(()) => clustered_existed = true,
                        Err(e) => return Ok(e.into_reply()),
                    }
                }
                _ => kept.push(spec),
            }
        }
        specs = kept;
    }

    if specs.is_empty() && !clustered_existed {
        return Ok(
            CommandError::new(2, "BadValue", "Must specify at least one index to create")
                .into_reply(),
        );
    }
    let specs: Vec<Bson> = specs
        .into_iter()
        .map(|spec| match spec {
            Bson::Document(mut s) => {
                // mongod stores a TTL as an int32 whatever number type it was
                // given, truncating a fraction. NaN is left for the check
                // below to refuse.
                let seconds = s.get("expireAfterSeconds").and_then(|v| match v {
                    Bson::Double(d) if d.is_nan() => None,
                    Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => as_i64(v),
                    _ => None,
                });
                if let Some(n) = seconds.filter(|n| (0..=i64::from(i32::MAX)).contains(n)) {
                    s.insert("expireAfterSeconds", n as i32);
                }
                Bson::Document(s)
            }
            other => other,
        })
        .collect();
    // Every spec is checked before anything is created: an invalid spec used
    // to leave the collection, and the specs before it, created.
    let ts_layout = crate::ts_store::layout_of(storage, &ctx.db_name, &coll);
    let mut ttl_refused = None;
    for (at, spec) in specs.iter().enumerate() {
        if let Bson::Document(s) = spec {
            if let Some(problem) = index_spec_problem(s) {
                let sent = ctx.bucket_specs.as_ref();
                return Ok(requoted(problem, at, s, ts_layout.as_ref(), sent).into_reply());
            }
            if ttl_refused.is_none() {
                ttl_refused = ttl_problem(s);
            }
            // A spec with no name, too, before the collection is created
            // (RM-150, measured 8.2.11: mongod leaves no collection behind).
            if s.contains_key("key") && s.get("name").and_then(Bson::as_str).is_none() {
                let nameless = CommandError::new(
                    9,
                    "FailedToParse",
                    format!(
                        "Error in specification {} :: caused by :: The 'name' field is a \
                         required property of an index specification",
                        argtypes::render_stage_value(spec)
                    ),
                );
                let sent = ctx.bucket_specs.as_ref();
                return Ok(requoted(nameless, at, s, ts_layout.as_ref(), sent).into_reply());
            }
        }
    }

    if let Some(refused) = ttl_refused {
        let conflict = conflict_before_ttl(storage, &ctx.db_name, &coll, &specs)?;
        return Ok(conflict.unwrap_or(refused).into_reply());
    }

    if let Some(e) = commit_quorum_problem(doc, ctx)? {
        return Ok(e.into_reply());
    }

    let before = storage
        .list_indexes(&ctx.db_name, &coll)
        .map_err(command_error)?
        .len();
    // createIndexes implicitly creates the collection if absent.
    let created_coll = storage
        .create_collection(&ctx.db_name, &coll)
        .map_err(command_error)?;
    if created_coll && doc.contains_key("autocommit") {
        crate::lock_manager::note_nested_collection_create_lock(&ctx.db_name)
            .map_err(CommandError::from)?;
    }

    let existing = storage
        .list_indexes(&ctx.db_name, &coll)
        .map_err(command_error)?;
    // A time-series collection lists no `_id` index and restricts the rest.
    let ts_fields = storage
        .get_collection_options(&ctx.db_name, &coll)
        .ok()
        .and_then(|o| crate::timeseries::Fields::of(&o));
    // Nor does a clustered collection count its clustered `_id` key among
    // its indexes, though `listIndexes` shows it (measured 8.2.11:
    // `numIndexesBefore: 0` on a new clustered collection).
    let clustered = storage
        .get_collection_options(&ctx.db_name, &coll)
        .is_ok_and(|o| o.contains_key("clusteredIndex"));
    let unlisted = usize::from(ts_fields.is_some() || clustered);
    let before = before.saturating_sub(unlisted);
    // Nor does an `_id` index it does not list conflict with one asked for.
    let mut existing: Vec<Document> = existing
        .into_iter()
        .filter(|ix| ts_fields.is_none() || ix.get_str("name") != Ok("_id_"))
        .collect();
    // An index being built is an index to this request (RM-187): one asked
    // for again waits for its build to end, as mongod's does, and any other
    // spec is checked against it as against a finished one.
    let requested: Vec<(&str, &Document)> = specs
        .iter()
        .filter_map(|s| {
            let s = s.as_document()?;
            Some((s.get_str("name").ok()?, s.get_document("key").ok()?))
        })
        .collect();
    let waited = wait_for_builds_of(storage, &ctx.db_name, &coll, &requested)?;
    if waited {
        existing = storage
            .list_indexes(&ctx.db_name, &coll)
            .map_err(command_error)?
            .into_iter()
            .filter(|ix| ts_fields.is_none() || ix.get_str("name") != Ok("_id_"))
            .collect();
    }
    for build in storage.index_builds(Some(&ctx.db_name), Some(&coll)) {
        existing.extend(build.indexes.into_iter().map(|mut spec| {
            spec.insert(BUILDING_MARK, true);
            spec
        }));
    }
    let mut any_created = false;
    let mut any_existed = clustered_existed;
    // The indexes this request has built so far: mongod builds a request's
    // indexes together, so one that fails leaves none of them.
    let mut built_here: Vec<Document> = Vec::new();
    // Over documents mongod builds on a thread of its own, which logs its
    // own `Slow query` line when slow (below).
    // (`Some(0)` is empty; `None` means more than none.)
    let scans = !matches!(
        storage.collection_count_at_most(&ctx.db_name, &coll, 0),
        Ok(Some(0))
    );
    // A time-series collection's documents are its buckets (`ts_store`),
    // which mongod's build thread scans, so it is those that say whether
    // the build logs a line of its own (RM-583).
    let scans_buckets = ts_fields.is_some()
        && !matches!(
            storage.collection_count_at_most(&ctx.db_name, &crate::ts_store::buckets_ns(&coll), 0),
            Ok(Some(0))
        );
    let build_started = std::time::Instant::now();
    // The build is an operation of its own on mongod, on a thread of its
    // own: what it does to the store is not the command's (RM-023).
    let build_counts = storage.begin_operation_counts_apart();
    // Over documents, outside a transaction, the request's new indexes are
    // ONE two-phase build that lets writes go on (RM-187): the loop below
    // only checks them, and the build runs after it.
    let hybrid = scans && !created_coll && !ctx.txn_locks && storage.supports_index_builds();
    let mut planned: Vec<(String, Document, Document)> = Vec::new();
    for (at, spec) in specs.iter().enumerate() {
        let Bson::Document(s) = spec else { continue };
        if let Some(e) = ts_fields
            .as_ref()
            .and_then(|f| crate::timeseries::index_problem(s, f, ctx.bucket_specs.is_some()))
        {
            let sent = ctx.bucket_specs.as_ref();
            return Ok(requoted(e, at, s, ts_layout.as_ref(), sent).into_reply());
        }
        let key = s
            .get("key")
            .and_then(Bson::as_document)
            .cloned()
            .unwrap_or_default();
        // mongod refuses these two before anything else about the spec, and
        // quotes the spec as given (measured 8.2.11, 2026-10-01). Both used to
        // be ACCEPTED: an empty key built an index over nothing, and a missing
        // name was invented from the key.
        let spec_text = argtypes::render_stage_value(&Bson::Document(s.clone()));
        // The `_id` index always exists, under its own name: asking for it
        // again, whatever the request calls it, creates nothing. A
        // time-series collection has none, and builds one as asked (mongod
        // 8.2.11 lists it as `_id_1`).
        if ts_fields.is_none() && key.len() == 1 && key.get("_id").and_then(as_i64) == Some(1) {
            // It has the collection's collation and takes no other.
            let full = |c: Option<secantus_core::collation::Collation>| match c {
                Some(c) => c.spec().clone(),
                None => doc! { "locale": "simple" },
            };
            let own = full(crate::util::default_collation(storage, &ctx.db_name, &coll));
            let asked = match s.get_document("collation") {
                Ok(given) if !given.is_empty() => full(
                    secantus_core::collation::parse_strict(
                        given,
                        secantus_core::collation::Context::COMMAND,
                    )
                    .map_err(crate::util::collation_error)?,
                ),
                _ => own.clone(),
            };
            if asked != own {
                // Nothing is built, the collection included.
                if created_coll {
                    storage
                        .drop_collection(&ctx.db_name, &coll)
                        .map_err(command_error)?;
                }
                return Ok(CommandError::new(
                    2,
                    "BadValue",
                    format!(
                        "The _id index must have the same collation as the collection. Index \
                         collation: {}, collection collation: {}",
                        argtypes::render_stage_value(&Bson::Document(asked)),
                        argtypes::render_stage_value(&Bson::Document(own)),
                    ),
                )
                .into_reply());
            }
            any_existed = true;
            continue;
        }
        let Some(name) = s.get("name").and_then(Bson::as_str).map(str::to_string) else {
            return Ok(CommandError::new(
                9,
                "FailedToParse",
                format!(
                    "Error in specification {spec_text} :: caused by :: The 'name' field is a \
                     required property of an index specification"
                ),
            )
            .into_reply());
        };
        // Guard the index name against an embedded NUL before it reaches the
        // WT key encoder (see crate::nul_in_namespace / #139).
        if let Some(e) = crate::nul_in_namespace("index name", &name) {
            return Ok(e.into_reply());
        }
        // mongod stores only the non-default form of hidden / sparse / unique: a
        // falsy value is dropped so it doesn't come back from listIndexes
        // (mongo-ruby-driver `hidden is false` asserts hidden isn't echoed).
        let mut spec = s.clone();
        if let (Some(layout), Ok(filter)) = (
            ts_layout.as_ref().filter(|_| ctx.bucket_specs.is_none()),
            s.get_document("partialFilterExpression"),
        ) {
            crate::timeseries::index_bucket_filter(
                filter,
                &layout.time,
                layout.meta.as_deref(),
                layout.span_ms,
            )?;
        }
        // mongod parses `hidden`, `unique` and `prepareUnique` into its
        // index spec and writes each back only when set; `sparse` and
        // `background` it keeps as given, false included (8.2.11, RM-788).
        // `dropDups` and `ns` it no longer reads at all.
        // A number is a boolean to `unique` and `prepareUnique`: mongod writes
        // the bool back, and `v` an int, where it keeps `sparse` and
        // `background` as given -- a `1.0` stays a double (8.2.11, RM-791).
        for flag in ["unique", "prepareUnique"] {
            if let Some(set) = spec.get(flag).and_then(crate::util::truthy_number_or_bool) {
                spec.insert(flag, set);
            }
        }
        if let Some(v) = spec.get("v").and_then(as_i64).filter(|_| {
            matches!(
                spec.get("v"),
                Some(Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_))
            )
        }) {
            spec.insert("v", v as i32);
        }
        for opt in ["hidden", "unique", "prepareUnique"] {
            if spec.get(opt).is_some_and(is_falsy) {
                spec.remove(opt);
            }
        }
        spec.remove("dropDups");
        spec.remove("ns");
        // The collation is stored spelled out in full, as mongod stores it:
        // the one given, else the collection's default. `simple` is stored
        // as no collation at all.
        match s.get_document("collation") {
            Ok(given) if given.is_empty() => {
                return Ok(CommandError::new(
                    2,
                    "BadValue",
                    format!(
                        "Error in specification {spec_text} :: caused by :: The field \
                         'collation' cannot be an empty object."
                    ),
                )
                .into_reply());
            }
            Ok(given) => {
                match secantus_core::collation::parse_strict(
                    given,
                    secantus_core::collation::Context::COMMAND,
                ) {
                    Ok(Some(c)) => {
                        spec.insert("collation", c.spec().clone());
                    }
                    Ok(None) => {
                        spec.remove("collation");
                    }
                    Err(e) => {
                        let mut shown = s.clone();
                        if !shown.contains_key("v") {
                            shown.insert("v", 2i32);
                        }
                        let e = CommandError::new(
                            e.code,
                            crate::util::error_code_name(e.code),
                            format!(
                                "failed to add collation information to index spec for index \
                                 creation: {} :: caused by :: {}",
                                argtypes::render_stage_value(&Bson::Document(shown)),
                                e.message
                            ),
                        );
                        let sent = ctx.bucket_specs.as_ref();
                        return Ok(requoted(e, at, s, ts_layout.as_ref(), sent).into_reply());
                    }
                }
            }
            Err(_) => {
                if let Some(default) = crate::util::default_collation(storage, &ctx.db_name, &coll)
                {
                    spec.insert("collation", default.spec().clone());
                }
            }
        }
        // The spec as asked for, which a time-series collection's index
        // keeps beside it and any other index only when given one.
        let collation = spec.get("collation").cloned();
        let original = match (s.get_document("originalSpec"), &ts_layout) {
            (Ok(given), _) => {
                // Both have one collation: what is given, or the collection's.
                let default = crate::util::default_collation(storage, &ctx.db_name, &coll);
                let own = match given.get_document("collation") {
                    Ok(given) => secantus_core::collation::parse_strict(
                        given,
                        secantus_core::collation::Context::COMMAND,
                    )
                    .map_err(crate::util::collation_error)?,
                    Err(_) => default,
                };
                let simple = || Bson::from(doc! { "locale": "simple" });
                let theirs = own.as_ref().map(|c| Bson::from(c.spec().clone()));
                if theirs != collation {
                    undo_request(storage, &ctx.db_name, &coll, created_coll, &built_here)?;
                    let shown = (given.get("collation").cloned())
                        .or(theirs)
                        .unwrap_or_else(simple);
                    return Ok(CommandError::new(
                        197,
                        "InvalidIndexSpecificationOption",
                        format!(
                            "The collation of the originalSpec must be the same as the \
                             collation of the outer index spec. originalSpec's collation: {}, \
                             indexSpec's collation: {}",
                            argtypes::render_stage_value(&shown),
                            argtypes::render_stage_value(&collation.unwrap_or_else(simple)),
                        ),
                    )
                    .into_reply());
                }
                Some(kept_original(given, collation.as_ref()))
            }
            (Err(_), Some(layout)) if ctx.bucket_specs.is_none() => {
                crate::ts_bucket_ns::original_spec(s, collation.as_ref(), layout)
            }
            (Err(_), Some(_)) if s.contains_key("partialFilterExpression") => Some(Document::new()),
            _ => None,
        };
        if ts_layout.is_some() {
            spec.remove("originalSpec");
        }
        if let Some(original) = original {
            let field = if ts_layout.is_some() {
                TS_ORIGINAL_SPEC
            } else {
                "originalSpec"
            };
            spec.insert(field, original);
        }
        if let Some(e) = plugin_collation_problem(s, &spec, ts_layout.as_ref()) {
            undo_request(storage, &ctx.db_name, &coll, created_coll, &built_here)?;
            return Ok(e.into_reply());
        }
        if let Some(e) = storage_engine_problem(storage, &spec) {
            undo_request(storage, &ctx.db_name, &coll, created_coll, &built_here)?;
            return Ok(e.into_reply());
        }
        if let Some(e) = index_conflict(
            &existing,
            &name,
            &key,
            &with_geo_version(&spec),
            ts_layout.as_ref(),
        ) {
            undo_request(storage, &ctx.db_name, &coll, created_coll, &built_here)?;
            return Ok(e.into_reply());
        }
        // A collection holds at most 64 indexes, `_id_` included. One that
        // is already full refuses the spec before any build starts; one the
        // request itself fills refuses it in the build, which names the build
        // (measured 8.2.11, 2026-10-20 -- no limit was kept).
        let too_many = || {
            format!(
                "add index fails, too many indexes for {}.{coll} key:{}",
                ctx.db_name,
                argtypes::render_stage_value(&Bson::Document(key.clone()))
            )
        };
        // An index that already exists is no new index. Past
        // `index_conflict`, one existing under this name is this index.
        let exists = existing
            .iter()
            .any(|ix| ix.get_str("name") == Ok(name.as_str()));
        // A collection this request created already holds `_id_`.
        let held = existing.len();
        if !exists && held >= MAX_INDEXES {
            undo_request(storage, &ctx.db_name, &coll, created_coll, &built_here)?;
            return Ok(CommandError::new(67, "CannotCreateIndex", too_many()).into_reply());
        }
        // What only the index BUILD refuses: a spec this request already
        // asked for, options the index's own code cannot start from, and one
        // index past the limit.
        let refused = request_conflict(&built_here, &spec)
            .map(|p| (BuildStep::Prepare, p))
            .or_else(|| index_build_problem(&spec).map(|p| (BuildStep::Init, p)))
            .or_else(|| {
                (!exists && held + built_here.len() >= MAX_INDEXES)
                    .then(|| (BuildStep::Prepare, BuildProblem::Refused(67, too_many())))
            })
            // A user write block refuses a new index as its build starts.
            .or_else(|| {
                let reason = (!exists)
                    .then(|| storage.user_write_block_for(&ctx.db_name))
                    .flatten()?;
                Some((
                    BuildStep::Init,
                    BuildProblem::Refused(371, format!("User writes blocked, reason: {reason}")),
                ))
            });
        if let Some((step, problem)) = refused {
            let e = build_failure(
                storage,
                &ctx.db_name,
                &coll,
                created_coll,
                &specs,
                step,
                problem,
            );
            undo_request(storage, &ctx.db_name, &coll, created_coll, &built_here)?;
            return Ok(e.into_reply());
        }
        if exists {
            any_existed = true;
            continue;
        }
        if hybrid {
            built_here.push(spec.clone());
            planned.push((name, key, spec));
            continue;
        }
        let outcome = storage.create_index(&ctx.db_name, &coll, &name, &key, &spec);
        if outcome.is_err() {
            undo_request(storage, &ctx.db_name, &coll, created_coll, &built_here)?;
        }
        let created = match outcome {
            Ok(c) => c,
            // A unique index over data that already holds duplicates: mongod
            // fails the BUILD, under its own wrapper, and still carries
            // keyPattern / keyValue (measured 8.2.11, 2026-10-01).
            Err(StorageError::DuplicateKey(info)) => {
                let coll_uuid = storage
                    .collection_uuid(&ctx.db_name, &coll)
                    .ok()
                    .and_then(|b| uuid_text(&b))
                    .unwrap_or_default();
                let build = uuid_text(&bson::uuid::Uuid::new().bytes()).unwrap_or_default();
                let mut reply = doc! {
                    "ok": 0.0,
                    "errmsg": format!(
                        "Index build failed: {build}: Collection {}.{coll} ( {coll_uuid} ) \
                         :: caused by :: {}",
                        ctx.db_name, info.errmsg
                    ),
                    "code": 11000,
                    "codeName": "DuplicateKey",
                };
                if let Some(kp) = info.key_pattern {
                    reply.insert("keyPattern", kp);
                }
                if let Some(kv) = info.key_value {
                    reply.insert("keyValue", kv);
                }
                if let Some(extra) = info.extra {
                    reply.extend(extra);
                }
                return Ok(reply);
            }
            // A document the index cannot hold stops the build's scan, and
            // mongod reports it under the same wrapper.
            Err(StorageError::WriteError { code, errmsg, .. })
                if errmsg.starts_with("collection scan stopped.") =>
            {
                let coll_uuid = storage
                    .collection_uuid(&ctx.db_name, &coll)
                    .ok()
                    .and_then(|b| uuid_text(&b))
                    .unwrap_or_default();
                let build = uuid_text(&bson::uuid::Uuid::new().bytes()).unwrap_or_default();
                return Err(CommandError::new(
                    code,
                    crate::util::error_code_name(code),
                    format!(
                        "Index build failed: {build}: Collection {}.{coll} ( {coll_uuid} ) :: \
                         caused by :: {errmsg}",
                        ctx.db_name
                    ),
                ));
            }
            // A `configString` WiredTiger will not build the table from: the
            // build fails with WiredTiger's code and text (RM-796).
            Err(StorageError::WriteError { code, errmsg, .. })
                if errmsg.starts_with(INDEX_TABLE_FAILED) =>
            {
                undo_request(storage, &ctx.db_name, &coll, created_coll, &built_here)?;
                let why = errmsg[INDEX_TABLE_FAILED.len()..].to_string();
                let e = build_failure(
                    storage,
                    &ctx.db_name,
                    &coll,
                    created_coll,
                    &specs,
                    BuildStep::Prepare,
                    BuildProblem::Refused(code, why),
                );
                return Ok(e.into_reply());
            }
            Err(e) => return Err(command_error(e)),
        };
        if created {
            built_here.push(spec);
        }
        any_created |= created;
        any_existed |= !created;
    }
    let mut build_line = None;
    if !planned.is_empty() {
        if let Some(failed) = run_index_build(ctx, storage, doc, &coll, &planned, &mut build_line)?
        {
            // A build that failed has its thread's line as well, where this
            // server ran it as mongod's thread does, and its command's
            // `checkForInterruptNoAssert` once the wait on the build threw
            // (`create_indexes_cmd.cpp`).
            if build_line.is_some() && (scans || scans_buckets) {
                log_build_line(ctx, storage, doc, &coll, &build_line, build_started);
                // A replica set's majority write concern (the default) waits
                // for the failed command's last op once more, which makes 5
                // more checks on mongod's usual run (24 to 27 in all
                // with the grants of the journal wait, as the flusher's
                // timing decides); `w: 1` waits for nothing: 20 on every
                // run (measured 8.2.11, 2026-12-10).
                let waits = waits_for_commit_point(ctx, doc);
                secantus_core::deadline::count_checks(if waits { 9 } else { 4 });
            }
            return Ok(failed);
        }
        any_created = true;
    }
    // The build thread's line: type `none`, not from a user connection,
    // once for a request's indexes, with the global IS it takes (measured
    // 8.2.11, 2026-10-24; RM-299). An empty collection builds in the
    // command, which logs alone.
    if any_created && (scans || scans_buckets) {
        crate::index_build_counts::committed(build_started.elapsed());
        log_build_line(ctx, storage, doc, &coll, &build_line, build_started);
    }
    std::mem::drop(build_counts);

    let after = storage
        .list_indexes(&ctx.db_name, &coll)
        .map_err(command_error)?
        .len()
        .saturating_sub(unlisted);
    // mongod's reply, in its order: the two counts, whether the collection
    // was created (left out when nothing was built), the commit quorum a
    // replica-set member reports, and the no-op note.
    let all_existed = !any_created && (!specs.is_empty() || clustered_existed);
    // The command's own interrupt checks beyond its lock grants, which this
    // server counts as it takes them: what mongod's command thread makes
    // besides (its dispatch, the collection's creation, the build's
    // registration and the wait for the build to end), measured per shape on
    // 8.2.11 (2026-12-10) and not yet made where mongod makes them: a
    // request whose indexes were all there, 2; a collection created by the
    // command, 5; an empty collection built in the command, 6; a build on
    // the build thread, 8 (a standalone's: 0, 0, 1 and 3; RM-1104).
    let member = ctx.replica_set_name.is_some();
    // `serverStatus.locks` counts one global `IS` more than the lines list
    // beside a standalone's build, whether on its thread or in the command
    // (the command's wait on it): 2 with nothing logged and 4 with both
    // lines logged, where the lines list the command's round and the log's
    // (measured 8.2.11, 2026-12-10); not attributed to a locker.
    if !member && any_created && !created_coll {
        crate::lock_manager::note_server_grant("Global", crate::lock_manager::Mode::Is);
    }
    // The commit point's wait is part of those numbers under a majority or
    // journaled write concern, and is not made under `w: 1`: 11, 17 and 9
    // checks over no collection, an empty one and an index already there
    // (measured 8.2.11, 2026-12-10, 20 runs of each under load, where the
    // majority wait's 5, or 4 on some runs, make 18, 24 and 13).
    // A statement of a transaction builds its indexes in its own unit of
    // work: no build is registered, no thread waited for and no commit
    // point waited on, so the command makes none of these (RM-355, measured
    // 8.2.11, 2026-12-11); its locks and dispatch are the transaction's.
    let waits = waits_for_commit_point(ctx, doc);
    let in_transaction = doc.contains_key("autocommit");
    secantus_core::deadline::count_checks(if in_transaction {
        0
    } else if created_coll {
        if member && waits {
            5
        } else {
            0
        }
    } else if build_line.is_some() {
        if member && waits {
            8
        } else {
            3
        }
    } else if any_created {
        if member {
            if waits {
                6
            } else {
                1
            }
        } else {
            1
        }
    } else if all_existed && member && waits {
        2
    } else {
        0
    });
    // A collection created here already has its `_id` index when counted.
    let before = if created_coll && ts_fields.is_none() {
        before.max(1)
    } else {
        before
    };
    let mut reply = doc! {
        "numIndexesBefore": before as i32,
        "numIndexesAfter": after as i32,
    };
    if !all_existed {
        reply.insert("createdCollectionAutomatically", created_coll);
    }
    // `local` is not replicated, so what is built there takes no quorum.
    if ctx.replica_set_name.is_some() && ctx.db_name != "local" {
        let quorum = given_in(doc, "commitQuorum").map_or_else(
            || Ok(Bson::String("votingMembers".into())),
            crate::generic::commit_quorum,
        )?;
        reply.insert("commitQuorum", quorum);
    }
    if any_created && any_existed {
        reply.insert("note", "index already exists");
    }
    // When every requested index already existed, mongod adds
    // `note: "all indexes already exist"` so drivers report a no-op (mongocxx's
    // `index_view::create_one` returns an empty optional off this).
    if all_existed {
        reply.insert("note", "all indexes already exist");
    }
    reply.insert("ok", 1.0);
    Ok(reply)
}

/// What `createIndexes` marks an index still being built with, among the
/// indexes it checks a request against.
const BUILDING_MARK: &str = "$building";

/// Wait for the builds of any of `requested` (`(name, key)`) over `db.coll`
/// to end, as a `createIndexes` asking again for an index being built waits
/// for it on mongod. `true` when there was one to wait for. The request's
/// `maxTimeMS` bounds the wait (mongod 8.2.11 answers 50). A spec that only
/// shares a building index's NAME does not wait: it conflicts with it (86).
fn wait_for_builds_of(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
    requested: &[(&str, &Document)],
) -> Result<bool, CommandError> {
    let building = |b: &crate::storage::IndexBuildInfo| {
        b.indexes.iter().any(|ix| {
            requested.iter().any(|(name, key)| {
                ix.get_str("name") == Ok(*name)
                    && ix
                        .get_document("key")
                        .is_ok_and(|k| docs_equal_by_value(k, key))
            })
        })
    };
    let mut waited = false;
    while storage
        .index_builds(Some(db), Some(coll))
        .iter()
        .any(building)
    {
        waited = true;
        if secantus_core::deadline::check_now().is_err() {
            return Err(if secantus_core::deadline::interrupted() {
                CommandError::new(11601, "Interrupted", "operation was interrupted")
            } else {
                CommandError::max_time_expired()
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(waited)
}

/// The build thread's `Slow query` line (type `none`, not from a user
/// connection, once for a request's indexes, with the global `IS` it takes
/// for its statistics; measured 8.2.11, 2026-10-24, RM-299), with the checks
/// and locks the build thread made where this server built the indexes as
/// mongod's thread does (RM-1104).
fn log_build_line(
    ctx: &CommandContext,
    storage: &dyn crate::Storage,
    doc: &Document,
    coll: &str,
    build_line: &Option<crate::index_build_locker::BuildLine>,
    started: std::time::Instant,
) {
    let build_storage = crate::opdebug::storage_section(storage.operation_counts().as_ref(), None);
    // A time-series collection's index is built on its buckets (RM-484).
    let built_on = crate::opdebug::buckets_of(ctx, "createIndexes", &ctx.db_name, coll)
        .unwrap_or_else(|| coll.to_string());
    let mut attr = doc! {
        "type": "none",
        "isFromUserConnection": false,
        "ns": format!("{}.{built_on}", ctx.db_name),
        "collectionType": crate::opdebug::line_collection_type(ctx, &ctx.db_name, &built_on, true),
        "command": doc.clone(),
        "numYields": 0_i64,
    };
    if let Some(s) = build_storage {
        attr.insert("storage", s);
    }
    if let Some(b) = build_line {
        attr.insert("numYields", b.yields);
        attr.insert("numInterruptChecks", b.checks);
        attr.insert("locks", b.locks.clone());
        attr.insert("flowControl", doc! {"acquireCount": b.flow_control});
        attr.insert(
            "queues",
            doc! {"ingress": {}, "execution": {"admissions": b.admissions}},
        );
        attr = crate::opdebug::reorder(attr, crate::opdebug::LINE_ORDER);
    }
    crate::slowop::statement("STORAGE", attr, started.elapsed());
}

/// mongod's `writeConcernError` beside a build's interruption (8.2.11).
fn build_write_concern_error(code: i32, code_name: &str, errmsg: &str) -> Document {
    doc! {
        "code": code,
        "codeName": code_name,
        "errmsg": errmsg,
        "errInfo": {"writeConcern": {"w": 1, "wtimeout": 0}},
    }
}

/// Run one two-phase build of `planned` (`(name, key, spec)`) over
/// `db.coll` (RM-187): set up and commit under the collection's exclusive
/// lock, scan and drain with the collection taking writes. `None` when it
/// committed; the error reply mongod gives when it did not, the build
/// aborted and `abortIndexBuild` logged.
fn run_index_build(
    ctx: &CommandContext,
    storage: &dyn crate::Storage,
    doc: &Document,
    coll: &str,
    planned: &[(String, Document, Document)],
    line: &mut Option<crate::index_build_locker::BuildLine>,
) -> Result<Option<Document>, CommandError> {
    use crate::storage::IndexBuildAbort;
    let db = ctx.db_name.as_str();
    secantus_core::deadline::begin_build_checks();
    crate::index_build_locker::set_failure_counted(false);
    // mongod's build thread has a locker of its own: the locks it takes,
    // and the checks, tickets and yields that follow from them, are its
    // line's, not the command's (r8.2.11, RM-1104).
    let mut locker = crate::index_build_locker::BuildLocker::new(ctx.replica_set_name.is_none());
    locker.set_up();
    let uuid = bson::uuid::Uuid::new().bytes();
    let build_text = uuid_text(&uuid).unwrap_or_default();
    let exclusive = || -> Result<Option<crate::lock_manager::ExtraHold>, CommandError> {
        match crate::lock_manager::exclusive_round(db, coll) {
            None => Ok(None),
            Some(Ok(hold)) => Ok(Some(hold)),
            Some(Err(_)) => Err(if secantus_core::deadline::interrupted() {
                CommandError::new(11601, "Interrupted", "operation was interrupted")
            } else {
                CommandError::max_time_expired()
            }),
        }
    };
    let member = match &ctx.server_address {
        Some((h, p)) => format!("{h}:{p}"),
        None => "localhost:27017".to_string(),
    };
    {
        let _x = exclusive()?;
        storage
            .begin_index_build(db, coll, uuid, planned, &member)
            .map_err(command_error)?;
    }
    // Where the oplog stands as the build's interceptors are set.
    let interceptors_at = storage.latest_oplog_point();
    // The build's own operation, as mongod lists its build thread.
    let mut build_command = doc! {"createIndexes": coll};
    let specs: Vec<Bson> = storage
        .index_builds(Some(db), Some(coll))
        .into_iter()
        .find(|b| b.uuid == uuid)
        .map(|b| {
            b.indexes
                .into_iter()
                .map(|s| Bson::Document(listed_build_spec(&s)))
                .collect()
        })
        .unwrap_or_default();
    build_command.insert("indexes", specs);
    for (k, v) in doc.iter().skip(1) {
        if k != "indexes" {
            build_command.insert(k.clone(), v.clone());
        }
    }
    let _op = ctx.ops.as_ref().map(|ops| {
        let storage = ctx.storage.clone();
        let (db, coll) = (db.to_string(), coll.to_string());
        ops.begin_index_build(
            uuid,
            format!("{db}.{coll}"),
            build_command,
            Box::new(move || {
                if let Some(s) = &storage {
                    s.request_index_build_abort(
                        &db,
                        Some(&coll),
                        Some(&uuid),
                        &IndexBuildAbort::new(11601, "Interrupted", "operation was interrupted"),
                    );
                }
            }),
        )
    });
    let memory = ctx
        .server_params
        .as_ref()
        .and_then(|p| p.get("maxIndexBuildMemoryUsageMegabytes"))
        .and_then(|v| v.as_f64())
        .unwrap_or(200.0);
    let memory = (memory * 1024.0 * 1024.0).min(usize::MAX as f64) as usize;
    let pause = |name: &str| {
        if let Some(fp) = &ctx.failpoints {
            fp.pause_while_set(name, || storage.index_build_abort_cause(&uuid).is_some());
        }
    };
    pause("hangAfterStartingIndexBuild");
    // The scan waits for the last optime before its interceptors to be
    // majority committed, which on one member is the journal flusher's
    // point: a point it has not covered is waited for.
    let waited = !storage.oplog_majority_reached(interceptors_at);
    locker.scan_start(waited);
    // Whether the build had reached its commit, where a unique index finds
    // the keys two documents share.
    let committing = std::cell::Cell::new(false);
    // Whether it was still in its scan, where a document it cannot make keys
    // of stops it.
    let scanning = std::cell::Cell::new(true);
    let built = storage
        .run_index_build(&uuid, memory)
        .map(|()| {
            scanning.set(false);
            // The scan's end (`hangAfterIndexBuildDumpsInsertsFromBulk`
            // reads 20 + 2n: its own check and one for each document and
            // key), the yields it made on the way, and the first drain of
            // the writes made meanwhile under an intent lock.
            secantus_core::deadline::count_build_checks(1);
            for _ in 0..secantus_core::deadline::build_yields() {
                locker.scan_yield();
            }
            locker.first_drain();
        })
        .and_then(|()| storage.index_build_ready(&uuid, &member))
        .map_err(Failure::Storage)
        .and_then(|()| {
            // Voting for commit readiness and draining until the commit
            // action arrives (`hangIndexBuildBeforeCommit`), then the
            // commit, which takes the collection exclusively, drains
            // again, writes `commitIndexBuild` and makes the index ready
            // (48 + 2n at `hangBeforeUnregisteringAfterCommit`).
            locker.vote();
            locker.second_drain();
            pause("hangIndexBuildBeforeCommit");
            let _x = exclusive().map_err(Failure::Command)?;
            committing.set(true);
            storage
                .commit_index_build(&uuid)
                .map_err(Failure::Storage)?;
            locker.commit();
            Ok(())
        });
    let Err(failure) = built else {
        // The build thread's last check, as the build unregisters, and its
        // line: 49 + (1 + keys per document) * documents checks, over
        // every index of the request, from the grants and the checks
        // between them (RM-1104).
        locker.unregister();
        *line = Some(locker.line());
        return Ok(None);
    };
    // Why it failed, and what the client and the oplog are told.
    let coll_uuid = storage
        .collection_uuid(db, coll)
        .ok()
        .and_then(|b| uuid_text(&b))
        .unwrap_or_default();
    let wrapped = |why: &str| {
        format!("Index build failed: {build_text}: Collection {db}.{coll} ( {coll_uuid} ) :: caused by :: {why}")
    };
    let interrupted = secantus_core::deadline::interrupted();
    let spent = secantus_core::deadline::expired();
    let (cause, reply) = if let Some(cause) = storage.index_build_abort_cause(&uuid) {
        // Asked for: a dropIndexes, a drop, a killOp of the build.
        let mut reply = doc! {
            "ok": 0.0,
            "errmsg": wrapped(&cause.errmsg),
            "code": cause.code,
            "codeName": cause.code_name.clone(),
        };
        reply.extend(cause.extra.clone());
        // A killed build votes to abort itself, and logs the vote (mongod
        // 8.2.11), while its command answers the interruption.
        let cause = if cause.code == 11601 {
            IndexBuildAbort::new(
                276,
                "IndexBuildAborted",
                format!(
                    "'voteAbortIndexBuild' received from '{member}': {}",
                    cause.errmsg
                ),
            )
        } else {
            cause
        };
        (cause, reply)
    } else if interrupted || spent || matches!(&failure, Failure::Command(_)) {
        // The command itself was killed or ran out of time: the build is
        // aborted with it (mongod 8.2.11).
        let (code, code_name, errmsg) = if interrupted {
            (11601, "Interrupted", "operation was interrupted")
        } else {
            (50, "MaxTimeMSExpired", "operation exceeded time limit")
        };
        let cause = IndexBuildAbort::new(
            276,
            "IndexBuildAborted",
            format!("Index build aborted: {build_text}: {code_name}: {errmsg}"),
        );
        let reply = doc! {
            "writeConcernError": build_write_concern_error(code, code_name, errmsg),
            "ok": 0.0,
            "errmsg": errmsg,
            "code": code,
            "codeName": code_name,
        };
        (cause, reply)
    } else {
        match &failure {
            Failure::Storage(StorageError::DuplicateKey(info)) => {
                if committing.get() {
                    // A duplicate key is found at the commit, after every
                    // stage before it, and the build thread's line counts
                    // the commit's grants and its last check as for a build
                    // that succeeds (73 over twelve documents on mongod
                    // 8.2.11, 2026-12-10).
                    locker.commit();
                    locker.unregister();
                    *line = Some(locker.line());
                }
                let mut cause = IndexBuildAbort::new(11000, "DuplicateKey", info.errmsg.clone());
                let mut reply = doc! {
                    "ok": 0.0,
                    "errmsg": wrapped(&info.errmsg),
                    "code": 11000,
                    "codeName": "DuplicateKey",
                };
                if let Some(kp) = &info.key_pattern {
                    cause.extra.insert("keyPattern", kp.clone());
                    reply.insert("keyPattern", kp.clone());
                }
                if let Some(kv) = &info.key_value {
                    cause.extra.insert("keyValue", kv.clone());
                    reply.insert("keyValue", kv.clone());
                }
                if let Some(extra) = &info.extra {
                    reply.extend(extra.clone());
                }
                (cause, reply)
            }
            Failure::Storage(StorageError::WriteError { code, errmsg, .. }) => {
                let errmsg = errmsg.strip_prefix(INDEX_TABLE_FAILED).unwrap_or(errmsg);
                if scanning.get() && ctx.replica_set_name.is_some() {
                    scan_failure(&mut locker, line);
                }
                let name = crate::util::error_code_name(*code);
                let cause = IndexBuildAbort::new(*code, &name, errmsg.to_string());
                let reply = doc! {
                    "ok": 0.0,
                    "errmsg": wrapped(errmsg),
                    "code": *code,
                    "codeName": name,
                };
                (cause, reply)
            }
            Failure::Storage(other) => {
                if scanning.get() && ctx.replica_set_name.is_some() {
                    scan_failure(&mut locker, line);
                }
                let e = command_error(other.clone());
                let cause = IndexBuildAbort::new(e.code, &e.code_name, e.errmsg.clone());
                (cause, e.into_reply())
            }
            Failure::Command(e) => {
                let cause = IndexBuildAbort::new(e.code, &e.code_name, e.errmsg.clone());
                (cause, e.clone().into_reply())
            }
        }
    };
    {
        // The abort is not the command's to be interrupted: it runs to the
        // end whatever the command's budget or kill flag says.
        let _quiet = secantus_core::deadline::suspend();
        storage
            .abort_index_build(&uuid, &cause)
            .map_err(command_error)?;
    }
    Ok(Some(reply))
}

/// A scan that stops at a document it cannot make keys of (parallel arrays
/// in a compound index, an array under a hashed one, geometry out of
/// bounds) fails on its build thread with that thread's locks as they
/// stand, and the abort runs on a client of its own
/// (`_cleanUpTwoPhaseAfterNonShutdownFailure`), so the line holds the
/// setup's and the scan start's grants and the scan's checks: one for each
/// document before the bad one (counted by the scan), 3 more (the scan's
/// first, the bad document's and the failure's), then the last as the build
/// unregisters. mongod 8.2.11 counts 23 + k over k good documents first for
/// each of those (2026-12-16). A standalone's line is not measured and
/// writes none.
fn scan_failure(
    locker: &mut crate::index_build_locker::BuildLocker,
    line: &mut Option<crate::index_build_locker::BuildLine>,
) {
    locker.check_scan_failure();
    locker.unregister();
    *line = Some(locker.line());
    crate::index_build_locker::set_failure_counted(true);
}

/// How a build failed: in the storage, or in the command around it (a lock
/// wait the deadline ended).
enum Failure {
    Storage(StorageError),
    Command(CommandError),
}

/// A building index's spec as mongod's build operation shows it: `v`,
/// `unique` and `hidden`, then the rest.
/// The indexes being built over `db.coll`, `{v, key, name, <options>}`,
/// in the order `listIndexes` lists them after the finished ones. mongod
/// counts them in `collStats`, `dbStats` and `$indexStats` too (8.2.11,
/// RM-321).
pub(crate) fn building_indexes(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
) -> Vec<Document> {
    storage
        .index_builds(Some(db), Some(coll))
        .into_iter()
        .flat_map(|b| b.indexes)
        .collect()
}

fn listed_build_spec(spec: &Document) -> Document {
    let mut out = Document::new();
    for first in ["v", "unique", "hidden"] {
        if let Some(v) = spec.get(first) {
            out.insert(first, v.clone());
        }
    }
    for (k, v) in spec {
        if !matches!(k.as_str(), "v" | "unique" | "hidden") {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// What mongod refuses in a `partialFilterExpression`.
enum PartialProblem {
    /// An operator barred from the context altogether: `(code, name, op)`.
    NotAllowed(i32, &'static str, &'static str),
    /// An expression a partial index cannot hold, as mongod prints the
    /// offending node of its parsed tree.
    Unsupported(String),
    /// Nested past [`MAX_PARTIAL_FILTER_DEPTH`].
    TooDeep,
}

/// mongod's `internalPartialFilterExpressionMaxDepth`: the levels of a partial
/// filter's parsed tree, its leaves among them (measured 8.2.11, 2026-12-28).
const MAX_PARTIAL_FILTER_DEPTH: usize = 4;

/// The operator barred from a partial filter altogether, wherever it stands:
/// mongod parses the whole filter before it judges a node of it.
fn barred_in_partial_filter(filter: &Document) -> Option<PartialProblem> {
    filter.iter().find_map(|(key, value)| match key.as_str() {
        "$expr" => Some(PartialProblem::NotAllowed(
            224,
            "QueryFeatureNotAllowed",
            "$expr",
        )),
        "$jsonSchema" => Some(PartialProblem::NotAllowed(
            224,
            "QueryFeatureNotAllowed",
            "$jsonSchema",
        )),
        "$where" => Some(PartialProblem::NotAllowed(2, "BadValue", "$where")),
        "$text" => Some(PartialProblem::NotAllowed(2, "BadValue", "$text")),
        "$and" | "$or" | "$nor" => value
            .as_array()?
            .iter()
            .filter_map(Bson::as_document)
            .find_map(barred_in_partial_filter),
        _ => None,
    })
}

/// What mongod refuses about a partial filter as it parses it.
pub(crate) fn partial_filter_refusal(filter: &Document) -> Option<(i32, String)> {
    secantus_core::query::without_schemas(|| secantus_core::query::parse_refusal(filter))
        .or_else(|| crate::near::misplaced_near(filter))
}

/// [`partial_filter_refusal`] of a time-series index, whose filter is parsed
/// where `$text` and `$where` have no place either, and an `$expr` and a
/// `$jsonSchema` still do (measured 8.2.11, 2027-01-01).
pub(crate) fn partial_filter_parse_problem(filter: &Document) -> Option<(i32, String)> {
    match barred_in_partial_filter(filter) {
        Some(PartialProblem::NotAllowed(2, _, op)) => {
            Some((2, format!("{op} is not allowed in this context")))
        }
        Some(_) => None,
        None => partial_filter_refusal(filter),
    }
}

/// The first expression in `filter` a partial index does not support
/// (measured 8.2.11, 2026-10-10). Allowed: equality, `$gt` / `$gte` / `$lt` /
/// `$lte`, `$in`, `$exists: true`, `$type`, `$all`, the geo operators, and
/// `$and` / `$or` over those. The text after the operator name is mongod's
/// print of the node.
fn partial_filter_problem(filter: &Document) -> Option<PartialProblem> {
    barred_in_partial_filter(filter).or_else(|| unsupported_in_partial_filter(filter, 1))
}

/// [`partial_filter_problem`]'s walk of the parsed tree, `filter` at `level`.
fn unsupported_in_partial_filter(filter: &Document, level: usize) -> Option<PartialProblem> {
    if level > MAX_PARTIAL_FILTER_DEPTH {
        return Some(PartialProblem::TooDeep);
    }
    // Several conditions are an `$and` of their own; one stands by itself.
    let conditions: usize = filter
        .iter()
        .map(|(key, value)| match value {
            Bson::Document(d)
                if !key.starts_with('$') && secantus_core::query::is_operator_dict(d) =>
            {
                d.keys()
                    .filter(|k| k.starts_with('$') && *k != "$options")
                    .count()
                    .max(1)
            }
            _ => 1,
        })
        .sum();
    let level = level + usize::from(conditions > 1);
    if level > MAX_PARTIAL_FILTER_DEPTH {
        return Some(PartialProblem::TooDeep);
    }
    for (key, value) in filter {
        match key.as_str() {
            "$and" | "$or" => {
                let clauses = value.as_array().into_iter().flatten();
                if let Some(p) = clauses
                    .filter_map(Bson::as_document)
                    .find_map(|c| unsupported_in_partial_filter(c, level + 1))
                {
                    return Some(p);
                }
            }
            "$nor" | "$alwaysTrue" | "$alwaysFalse" | "$sampleRate" => {
                return Some(unsupported(clause_node(key, value)));
            }
            _ if key.starts_with('$') => {}
            field => {
                let ops = match value {
                    Bson::RegularExpression(_) => {
                        return field_nodes(field, value).pop().map(unsupported);
                    }
                    Bson::Document(d) if secantus_core::query::is_operator_dict(d) => d,
                    _ => continue,
                };
                for (op, arg) in ops {
                    let refused = match op.as_str() {
                        "$exists" => is_falsy(arg),
                        "$ne" | "$nin" | "$not" | "$regex" | "$mod" | "$size" | "$elemMatch"
                        | "$bitsAllSet" | "$bitsAllClear" | "$bitsAnySet" | "$bitsAnyClear" => true,
                        _ => false,
                    };
                    if refused {
                        return Some(unsupported(operator_node(field, op, arg, ops)));
                    }
                }
            }
        }
    }
    None
}

/// A node of a parsed filter as mongod prints one in the message that refuses
/// it: its own line, then its children's, each four spaces in (measured 8.2.11,
/// 2026-12-30).
struct Printed(String, Vec<Printed>);

fn unsupported(node: Printed) -> PartialProblem {
    fn print(node: &Printed, depth: usize, out: &mut String) {
        out.push_str(&format!("{}{}\n", "    ".repeat(depth), node.0));
        for child in &node.1 {
            print(child, depth + 1, out);
        }
    }
    let mut tree = String::new();
    print(&node, 0, &mut tree);
    PartialProblem::Unsupported(tree)
}

/// A filter's node: its one clause, or an `$and` of its several.
fn filter_node(filter: &Document) -> Printed {
    let mut clauses: Vec<Printed> = filter
        .iter()
        .flat_map(|(key, value)| {
            if key.starts_with('$') && !secantus_core::query::is_reference_field(key) {
                vec![clause_node(key, value)]
            } else {
                field_nodes(key, value)
            }
        })
        .collect();
    match clauses.len() {
        1 => clauses.remove(0),
        _ => Printed("$and".to_string(), clauses),
    }
}

/// The node of a clause that names no field.
fn clause_node(op: &str, arg: &Bson) -> Printed {
    let show = secantus_core::query::bson_value_repr;
    match (op, arg) {
        ("$and" | "$or" | "$nor", Bson::Array(clauses)) => Printed(
            op.to_string(),
            clauses
                .iter()
                .filter_map(Bson::as_document)
                .map(filter_node)
                .collect(),
        ),
        ("$sampleRate", rate) => Printed(
            match sampled(rate) {
                Some(0.0) => "$expr {$const: false}".to_string(),
                Some(1.0) => "$expr {$const: true}".to_string(),
                _ => format!(
                    "$expr {{$lt: [{{$rand: {{}}}}, {{$const: {}}}]}}",
                    show(rate)
                ),
            },
            Vec::new(),
        ),
        _ => Printed(format!("{op}: {}", show(arg)), Vec::new()),
    }
}

/// The nodes of the conditions `value` puts on `field`, which is empty where
/// they are on an array's elements themselves.
fn field_nodes(field: &str, value: &Bson) -> Vec<Printed> {
    match value {
        Bson::Document(ops) if secantus_core::query::is_operator_dict(ops) => ops
            .iter()
            .filter(|(op, _)| *op != "$options")
            .map(|(op, arg)| operator_node(field, op, arg, ops))
            .collect(),
        Bson::RegularExpression(re) => vec![Printed(
            format!("{field} regex /{}/{}", re.pattern, re.options),
            Vec::new(),
        )],
        _ => vec![Printed(
            format!(
                "{field} $eq {}",
                secantus_core::query::bson_value_repr(value)
            ),
            Vec::new(),
        )],
    }
}

/// The node of `field: {op: arg}`, one of the operators `ops`.
fn operator_node(field: &str, op: &str, arg: &Bson, ops: &Document) -> Printed {
    let show = secantus_core::query::bson_value_repr;
    let leaf = |text: String| Printed(format!("{field} {text}"), Vec::new());
    let not = |children: Vec<Printed>| Printed("$not".to_string(), children);
    let list = |arg: &Bson| -> String {
        let items: Vec<String> = match arg {
            Bson::Array(a) => a.iter().map(show).collect(),
            other => vec![show(other)],
        };
        items.join(" ")
    };
    match op {
        "$ne" => not(vec![leaf(format!("$eq {}", show(arg)))]),
        "$in" => leaf(format!("$in [ {}]", list(arg))),
        "$nin" => not(vec![leaf(format!("$in [ {}]", list(arg)))]),
        "$not" => not(match arg {
            Bson::Document(_) => vec![Printed("$and".to_string(), field_nodes(field, arg))],
            _ => field_nodes(field, arg),
        }),
        "$exists" if is_falsy(arg) => not(vec![leaf("exists".to_string())]),
        "$exists" => leaf("exists".to_string()),
        "$regex" => match arg {
            Bson::RegularExpression(re) => leaf(format!("regex /{}/{}", re.pattern, re.options)),
            _ => leaf(format!(
                "regex /{}/{}",
                arg.as_str().unwrap_or_default(),
                ops.get_str("$options").unwrap_or_default()
            )),
        },
        "$mod" => match arg {
            Bson::Array(a) if a.len() == 2 => {
                leaf(format!("mod {} % x == {}", show(&a[0]), show(&a[1])))
            }
            other => leaf(format!("mod {}", show(other))),
        },
        "$size" => leaf(format!("$size : {}", show(arg))),
        "$elemMatch" => match arg {
            Bson::Document(inner) if !secantus_core::query::elem_match_value_form(inner) => {
                Printed(
                    format!("{field} $elemMatch (obj)"),
                    vec![filter_node(inner)],
                )
            }
            _ => Printed(format!("{field} $elemMatch (value)"), field_nodes("", arg)),
        },
        "$bitsAllSet" | "$bitsAllClear" | "$bitsAnySet" | "$bitsAnyClear" => {
            // mongod prints the bit POSITIONS a numeric mask sets.
            let positions: Vec<String> = match arg {
                Bson::Array(a) => a.iter().map(show).collect(),
                other => {
                    let mask = as_i64(other).unwrap_or(0);
                    (0..63)
                        .filter(|bit| mask >> bit & 1 == 1)
                        .map(|bit| bit.to_string())
                        .collect()
                }
            };
            leaf(format!("{op}: [{}]", positions.join(", ")))
        }
        _ => leaf(format!("{op} {}", show(arg))),
    }
}

/// The fields of an index spec in the order `listIndexes` gives them:
/// mongod parses each spec it lists into its `NewIndexSpec` and writes that
/// back, field by field (`list_indexes.idl`, r8.2).
const LISTED_SPEC_ORDER: &[&str] = &[
    "v",
    "key",
    "name",
    "ns",
    "background",
    "unique",
    "hidden",
    "partialFilterExpression",
    "sparse",
    "expireAfterSeconds",
    "storageEngine",
    "weights",
    "default_language",
    "language_override",
    "textIndexVersion",
    "2dsphereIndexVersion",
    "bits",
    "min",
    "max",
    "bucketSize",
    "collation",
    "wildcardProjection",
    "coarsestIndexedLevel",
    "finestIndexedLevel",
    "dropDups",
    "originalSpec",
    "clustered",
    "prepareUnique",
];

/// mongod's refusal of a `2d` or `text` index under a collation, its own or
/// the collection's: `asked` is the spec as given, `stored` the one that would
/// be stored (measured 8.2.11, 2026-12-30).
fn plugin_collation_problem(
    asked: &Document,
    stored: &Document,
    buckets: Option<&crate::ts_buckets::Layout>,
) -> Option<CommandError> {
    let key = stored.get_document("key").ok()?;
    // (A `2dsphere` key on a measurement is of a kind of its own.)
    let key = match buckets {
        Some(layout) => crate::ts_buckets::bucket_key(key, layout),
        None => key.clone(),
    };
    let plugin = key.values().find_map(|v| {
        v.as_str()
            .filter(|k| matches!(*k, "2d" | "text" | "2dsphere_bucket"))
    })?;
    let collation = stored.get("collation")?;
    let mut shown = match buckets {
        Some(layout) => crate::ts_bucket_ns::quoted_spec(asked, layout),
        None => asked.clone(),
    };
    shown.remove("collation");
    let original = stored.get_document(TS_ORIGINAL_SPEC).ok();
    if let Some(original) = original.filter(|o| buckets.is_some() && !o.is_empty()) {
        shown.insert("originalSpec", original.clone());
    }
    if !shown.contains_key("v") {
        shown.insert("v", 2i32);
    }
    shown.insert("collation", collation.clone());
    Some(CommandError::new(
        67,
        "CannotCreateIndex",
        format!(
            "Error in specification {} :: caused by :: Index type '{plugin}' does not support \
             collation: {}",
            argtypes::render_stage_value(&Bson::Document(shown)),
            argtypes::render_stage_value(collation),
        ),
    ))
}

/// An index's spec in the order mongod's catalog keeps it ([`held_spec`]),
/// which its planner prints. `listed` is the spec with its values as
/// `listIndexes` gives them, `stored` the catalog's.
pub(crate) fn catalog_spec(stored: &Document, listed: &Document) -> Document {
    const FIRST: [&str; 3] = ["v", "key", "name"];
    let given = stored
        .keys()
        .map(String::as_str)
        .filter(|k| !FIRST.contains(k));
    let values = FIRST.into_iter().chain(given);
    held_spec(
        values
            .filter_map(|field| Some((field.to_string(), listed.get(field)?.clone())))
            .collect(),
    )
}

/// An index spec as `listIndexes` gives it (measured 8.2.11, 2026-10-15):
/// in [`LISTED_SPEC_ORDER`], without the options of another kind of index
/// (`repairIndexSpec`: `bits` on a `2dsphere` index is not listed), `bits`
/// and `2dsphereIndexVersion` as ints and `min`, `max` and `bucketSize` as doubles,
/// whatever number type they were given as.
pub(crate) fn listed_spec(spec: Document) -> Document {
    let key = spec.get_document("key").cloned().unwrap_or_default();
    let plugin = key.values().find_map(Bson::as_str).unwrap_or("");
    let wildcard = key.keys().any(|k| k == "$**" || k.ends_with(".$**"));
    let allowed = |field: &str| match field {
        "bits" | "min" | "max" => plugin == "2d",
        "2dsphereIndexVersion" => matches!(plugin, "2dsphere" | "2dsphere_bucket"),
        "coarsestIndexedLevel" | "finestIndexedLevel" => plugin == "2dsphere",
        "textIndexVersion" | "weights" => plugin == "text",
        "wildcardProjection" => wildcard,
        _ => true,
    };
    let int = |v: &Bson| match v {
        Bson::Int32(_) => v.clone(),
        Bson::Int64(n) => Bson::Int32((*n).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32),
        Bson::Double(d) => Bson::Int32(*d as i32),
        Bson::Decimal128(d) => Bson::Int32(d.to_string().parse::<f64>().map_or(0, |d| d as i32)),
        other => other.clone(),
    };
    // A decimal comes out no lower than the smallest positive double: -10
    // is listed as 2.2250738585072014e-308 (the bound the index USES is -10).
    let double = |v: &Bson| match v {
        Bson::Int32(n) => Bson::Double(f64::from(*n)),
        Bson::Int64(n) => Bson::Double(*n as f64),
        Bson::Decimal128(d) => Bson::Double(
            d.to_string()
                .parse::<f64>()
                .map_or(0.0, |d| d.clamp(f64::MIN_POSITIVE, f64::MAX)),
        ),
        other => other.clone(),
    };
    // The catalog keeps `sparse` and `background` as the request gave them;
    // `listIndexes` shows them as the bools they read as.
    let flag = |spec: &Document, field: &str| {
        Bson::Boolean(secantus_core::index_keys::spec_flag(spec, field))
    };
    let listed = |field: &str, v: &Bson| match field {
        "sparse" | "background" => flag(&doc! {field: v.clone()}, field),
        "bits" | "2dsphereIndexVersion" => int(v),
        "min" | "max" | "bucketSize" => double(v),
        _ => v.clone(),
    };
    let mut out = Document::new();
    for field in LISTED_SPEC_ORDER {
        if let Some(v) = spec.get(*field) {
            if allowed(field) {
                out.insert(*field, listed(field, v));
            }
        }
    }
    for (field, v) in &spec {
        if !LISTED_SPEC_ORDER.contains(&field.as_str()) {
            out.insert(field.clone(), v.clone());
        }
    }
    out
}

/// Which part of an index build refused a spec: preparing the request's
/// specs, or starting the index's own code on one.
#[derive(Clone, Copy, PartialEq)]
enum BuildStep {
    Prepare,
    Init,
}

/// Why an index build refused a spec.
/// mongod's limit on a collection's indexes, `_id_` included.
const MAX_INDEXES: usize = 64;

enum BuildProblem {
    /// The request already asked for this index, by this name.
    Identical(String),
    Refused(i32, String),
}

/// A spec as mongod quotes it from a request: the index version first,
/// then the spec as given.
fn requested_spec_text(spec: &Document) -> String {
    let mut out = Document::new();
    out.insert("v", 2i32);
    for (k, v) in spec {
        if k != "v" && !INDEX_CATALOG_ONLY.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    argtypes::render_stage_value(&Bson::Document(out))
}

/// A spec that conflicts with one built earlier in the same request
/// (measured 8.2.11, 2026-10-15): the same index again, the same name for a
/// different index (86), or the same index under another name (85).
fn request_conflict(built: &[Document], spec: &Document) -> Option<BuildProblem> {
    let name = spec.get_str("name").unwrap_or_default();
    let key = spec.get_document("key").ok()?;
    let wanted = index_options(spec);
    for idx in built {
        let same_name = idx.get_str("name").is_ok_and(|n| n == name);
        let same_key = idx
            .get_document("key")
            .is_ok_and(|k| docs_equal_by_value(k, key));
        let same_opts = docs_equal_by_value(&index_options(idx), &wanted);
        if same_name && same_key && same_opts {
            return Some(BuildProblem::Identical(name.to_string()));
        }
        if same_name {
            return Some(BuildProblem::Refused(
                86,
                format!(
                    "An existing index has the same name as the requested index. When index \
                     names are not specified, they are auto generated and can cause conflicts. \
                     Please refer to our documentation. Requested index: {}, existing index: {}",
                    requested_spec_text(spec),
                    requested_spec_text(idx),
                ),
            ));
        }
        if same_key && same_opts {
            return Some(BuildProblem::Refused(
                85,
                format!(
                    "Index already exists with a different name: {}",
                    idx.get_str("name").unwrap_or("")
                ),
            ));
        }
    }
    None
}

/// What the index's own code refuses when it starts on a spec (measured
/// 8.2.11, 2026-10-15): a `2d` key that is not first or is not the only one,
/// `2d` options its geohash converter cannot be made from, and a
/// `2dsphereIndexVersion` that is not a whole number.
fn index_build_problem(spec: &Document) -> Option<BuildProblem> {
    let key = spec.get_document("key").ok()?;
    let refused = |code: i32, why: String| Some(BuildProblem::Refused(code, why));
    if key.values().any(|v| v.as_str() == Some("2d")) {
        let (mut geo, mut other) = (false, false);
        for v in key.values() {
            if v.as_str() == Some("2d") {
                if geo {
                    return refused(16800, "can't have 2 geo fields".to_string());
                }
                if other {
                    return refused(16801, "2d has to be first in index".to_string());
                }
                geo = true;
            } else {
                other = true;
            }
        }
        if let Err((code, why)) = secantus_core::geoindex::Grid::from_options(spec) {
            return refused(code, why);
        }
    }
    if key.values().any(|v| v.as_str() == Some("2dsphere")) {
        if let Some(version) = spec.get("2dsphereIndexVersion") {
            let whole = match version {
                Bson::Int32(_) | Bson::Int64(_) => true,
                Bson::Double(d) => d.fract() == 0.0,
                Bson::Decimal128(d) => d.to_string().parse::<f64>().is_ok_and(|d| d.fract() == 0.0),
                _ => true,
            };
            if !whole {
                return refused(
                    2,
                    format!(
                        "Expected field \"2dsphereIndexVersion\" to have a value exactly \
                         representable as a 64-bit integer, but found 2dsphereIndexVersion: {}",
                        argtypes::render_stage_value(version)
                    ),
                );
            }
        }
    }
    None
}

/// mongod's reply to an index build that refused a spec. A collection this
/// request created answers with the reason alone; an existing one names the
/// build, and says more when it is empty or when the index's code refused
/// it (measured 8.2.11, 2026-10-15). An identical spec is 68 where mongod
/// builds one index after another (a new or empty collection) and 96 where
/// it builds them together.
fn build_failure(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
    created_coll: bool,
    specs: &[Bson],
    step: BuildStep,
    problem: BuildProblem,
) -> CommandError {
    let empty = created_coll
        || storage
            .count_collated(db, coll, &Document::new(), None)
            .is_ok_and(|n| n == 0);
    let (code, why) = match problem {
        BuildProblem::Identical(name) if empty => {
            (68, format!("Identical index already exists: {name}"))
        }
        BuildProblem::Identical(_) => (
            96,
            "Cannot build two identical indexes. Try again without duplicate indexes.".to_string(),
        ),
        BuildProblem::Refused(code, why) => (code, why),
    };
    let name = crate::util::error_code_name(code);
    if created_coll {
        return CommandError::new(code, name, why);
    }
    let ns = format!("{db}.{coll}");
    let coll_uuid = storage
        .collection_uuid(db, coll)
        .ok()
        .and_then(|b| uuid_text(&b))
        .unwrap_or_default();
    let build = uuid_text(&bson::uuid::Uuid::new().bytes()).unwrap_or_default();
    let why = if empty {
        format!("index build on empty collection failed: {build} :: caused by :: {why}")
    } else if step == BuildStep::Init {
        let first = match specs.first() {
            Some(Bson::Document(d)) => requested_spec_text(d),
            _ => "{}".to_string(),
        };
        format!(
            "Caught exception during index builder ({build}) initialization on namespace {ns} \
             ({coll_uuid}). {} index specs provided. First index spec: {first} :: caused by :: \
             {why}",
            specs.len()
        )
    } else {
        why
    };
    CommandError::new(
        code,
        name,
        format!(
            "Index build failed: {build}: Collection {ns} ( {coll_uuid} ) :: caused by :: {why}"
        ),
    )
}

/// Take back what a failed `createIndexes` built: its indexes, and the
/// collection when the request created it.
fn undo_request(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
    created_coll: bool,
    built: &[Document],
) -> Result<(), CommandError> {
    if created_coll {
        storage.drop_collection(db, coll).map_err(command_error)?;
        return Ok(());
    }
    for spec in built {
        if let Ok(name) = spec.get_str("name") {
            storage.drop_index(db, coll, name).map_err(command_error)?;
        }
    }
    Ok(())
}

/// What mongod refuses in a spec's `key` (measured 8.2.11, 2026-11-24): the
/// pattern's own shape, in the order it checks it, then a plugin it does not
/// know. The spec is quoted as it was given.
fn key_problem(spec: &Document) -> Option<CommandError> {
    let problem = key_pattern_problem(spec.get_document("key").ok()?)?;
    if problem.code != 67 {
        return Some(problem);
    }
    let text = argtypes::render_stage_value(&Bson::Document(spec.clone()));
    Some(CommandError::new(
        67,
        "CannotCreateIndex",
        format!(
            "Error in specification {text} :: caused by :: {}",
            problem.errmsg
        ),
    ))
}

/// [`key_problem`] for the pattern alone.
fn key_pattern_problem(key: &Document) -> Option<CommandError> {
    let cannot = |why: &str| CommandError::new(67, "CannotCreateIndex", why.to_string());
    if key.is_empty() {
        return Some(cannot("Index keys cannot be empty."));
    }
    for (field, value) in key {
        if field.is_empty() {
            return Some(cannot("Index keys cannot be an empty field."));
        }
        // The key's value has been read by then, and nothing else of its path.
        let number = match value {
            Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => {
                value.as_f64().or(as_i64(value).map(|n| n as f64))
            }
            Bson::Decimal128(d) => d.to_string().parse().ok(),
            _ => None,
        };
        let refused_value = match value {
            Bson::String(plugin) => !KNOWN_INDEX_PLUGINS.contains(&plugin.as_str()),
            _ => number.is_none_or(|n| n == 0.0 || n.is_nan()),
        };
        if !refused_value && secantus_core::update::path_has_too_many_dots(field) {
            return Some(CommandError::new(
                10_396_001,
                "Location10396001",
                secantus_core::update::TOO_MANY_DOTS,
            ));
        }
        if field.starts_with('$')
            && (field != "$**" || secantus_core::hashed::is_hashed_spec(value))
        {
            return Some(cannot(
                "Index key contains an illegal field name: field name starts with '$'.",
            ));
        }
        match number {
            Some(0.0) => return Some(cannot("Values in the index key pattern cannot be 0.")),
            Some(n) if n.is_nan() => {
                return Some(cannot("Values in the index key pattern cannot be NaN."))
            }
            None if value.as_str().is_none() => {
                return Some(cannot(&format!(
                    "Values in v:2 index key pattern cannot be of type {}. Only numbers > 0, \
                     numbers < 0, and strings are allowed.",
                    secantus_core::query::bson_type_name(value)
                )))
            }
            _ => {}
        }
    }
    // A wildcard field is a plugin of its own.
    let mut plugins: Vec<&str> = key.values().filter_map(Bson::as_str).collect();
    if key
        .iter()
        .any(|(f, v)| (f == "$**" || f.ends_with(".$**")) && v.as_str().is_none())
    {
        plugins.push("wildcard");
    }
    if plugins.iter().any(|p| *p != plugins[0]) {
        return Some(cannot(
            "Can't use more than one index plugin for a single index.",
        ));
    }
    if key.len() > 32 {
        return Some(CommandError::new(
            13103,
            "Location13103",
            "too many compound keys",
        ));
    }
    // A string key value names an index PLUGIN. mongod knows a handful; any
    // other name is refused as unknown (measured 8.2.11, 2026-10-01). Known
    // but unsupported types keep the storage layer's own refusal.
    if let Some(plugin) = key.values().find_map(|v| match v {
        Bson::String(p) if !KNOWN_INDEX_PLUGINS.contains(&p.as_str()) => Some(p.clone()),
        _ => None,
    }) {
        let why = match plugin.as_str() {
            "" => "Values in the index key pattern cannot be empty strings".to_string(),
            "geoHaystack" => {
                "GeoHaystack indexes cannot be created in version 5.0 and above".to_string()
            }
            other => format!("Unknown index plugin '{other}'"),
        };
        return Some(cannot(&why));
    }
    None
}

/// What the storage layer's error message begins with when an index's table
/// could not be made from the `configString` it was given
/// (`secantus_storage::TABLE_CREATE_FAILED`).
const INDEX_TABLE_FAILED: &str = "index table creation failed :: ";

/// What mongod refuses in an index's `storageEngine` option, last of all the
/// checks on a spec, and in the order it makes them (measured 8.2.11,
/// 2026-11-24). The spec is quoted with the index version it has been given
/// by then. A `configString` is checked by WiredTiger itself, whose message
/// is quoted: its timestamp, thread and source line are the engine's own.
fn storage_engine_problem(storage: &dyn crate::Storage, spec: &Document) -> Option<CommandError> {
    let engines = spec.get("storageEngine")?;
    let mut versioned = spec.clone();
    if !versioned.contains_key("v") {
        versioned.insert("v", 2_i32);
    }
    let text = argtypes::render_stage_value(&Bson::Document(versioned));
    let refuse = |code: i32, name: &str, why: String| {
        Some(CommandError::new(
            code,
            name,
            format!("Error in specification {text} :: caused by :: {why}"),
        ))
    };
    let Bson::Document(engines) = engines else {
        return refuse(
            67,
            "CannotCreateIndex",
            "\"storageEngine\" options must be a document if present".to_string(),
        );
    };
    if engines.is_empty() {
        return refuse(
            67,
            "CannotCreateIndex",
            "Empty \"storageEngine\" options are invalid. Please remove the field or include \
             valid options."
                .to_string(),
        );
    }
    if let Some((code, name, why)) = engine_options_problem(storage, engines, "has to be") {
        return refuse(code, name, why);
    }
    None
}

/// What mongod refuses in the engines of a `storageEngine` option (an index
/// spec's, a collection's, a collection's `indexOptionDefaults`'), as
/// `(code, name, why)` in the order it makes its checks (measured 8.2.11,
/// 2026-11-25). `must` is how an engine's options not being a document is
/// worded: "has to be" for an index and a collection, "must be" (no full
/// stop) for `indexOptionDefaults`.
fn engine_options_problem(
    storage: &dyn crate::Storage,
    engines: &Document,
    must: &str,
) -> Option<(i32, &'static str, String)> {
    for (engine, options) in engines {
        let Bson::Document(options) = options else {
            let stop = if must == "has to be" { "." } else { "" };
            return Some((
                2,
                "BadValue",
                format!("'storageEngine.{engine}' {must} an embedded document{stop}"),
            ));
        };
        if engine != "wiredTiger" {
            return Some((
                72,
                "InvalidOptions",
                format!("{engine} is not a registered storage engine for this server"),
            ));
        }
        for (option, value) in options {
            if option != "configString" {
                return Some((
                    72,
                    "InvalidOptions",
                    format!("'{option}' is not a supported option."),
                ));
            }
            let Bson::String(config) = value else {
                return Some((
                    14,
                    "TypeMismatch",
                    "'configString' must be a string.".to_string(),
                ));
            };
            // In the order mongod makes them: a NUL byte, then the two
            // configurations it refuses by name (a substring `type=lsm`; an
            // `encryption=(...)` group), then WiredTiger's own check.
            if config.contains('\0') {
                return Some((
                    9,
                    "FailedToParse",
                    "malformed 'configString' value.".to_string(),
                ));
            }
            if config.contains("type=lsm") {
                return Some((
                    6627201,
                    "Location6627201",
                    "Configuration 'type=lsm' is not supported.".to_string(),
                ));
            }
            if config
                .find("encryption=(")
                .is_some_and(|at| config[at..].contains(')'))
            {
                return Some((
                    20,
                    "IllegalOperation",
                    "Manual configuration of encryption options as part of 'configString' is not \
                     supported"
                        .to_string(),
                ));
            }
            if let Err((code, message)) = storage.validate_wt_config("WT_SESSION.create", config) {
                return Some((
                    2,
                    "BadValue",
                    format!("{code}: {} - . {message}.", wt_strerror(code)),
                ));
            }
        }
    }
    None
}

/// The `storageEngine` and `indexOptionDefaults` options of `create`, as
/// mongod checks them once the command is parsed (RM-796).
fn create_storage_engines_problem(
    storage: &dyn crate::Storage,
    doc: &Document,
) -> Result<(), CommandError> {
    let refuse =
        |(code, name, why): (i32, &'static str, String)| CommandError::new(code, name, why);
    if let Some(Bson::Document(engines)) = doc.get("storageEngine") {
        if let Some(problem) = engine_options_problem(storage, engines, "has to be") {
            return Err(refuse(problem));
        }
    }
    if let Some(Bson::Document(defaults)) = doc.get("indexOptionDefaults") {
        if let Some(Bson::Document(engines)) = defaults.get("storageEngine") {
            if let Some(problem) = engine_options_problem(storage, engines, "must be") {
                return Err(refuse(problem));
            }
        }
    }
    Ok(())
}

/// `strerror` for the codes WiredTiger's configuration check returns.
fn wt_strerror(code: i32) -> &'static str {
    match code {
        22 => "Invalid argument",
        _ => "Unknown error",
    }
}

/// A spec holding `clustered` is parsed by mongod as a clustered index spec
/// (measured 8.2.11, 2026-11-29, RM-795): a field other than `key`, `name`,
/// `unique`, `v` and `clustered` is refused first (197, "for a clustered
/// index specification"), then `clustered` and `unique` in the order given
/// must convert to bool (14), then a false `clustered` is 6492800 and a
/// missing or false `unique` 67. A spec that passes is refused by the build
/// ([`clustered_spec_existing`]).
fn clustered_spec_problem(spec: &Document, text: &str) -> Option<CommandError> {
    let in_spec = |code: i32, name: &str, why: &str| {
        CommandError::new(
            code,
            name,
            format!("Error in specification {text} :: caused by :: {why}"),
        )
    };
    if let Some(unknown) = spec
        .keys()
        .find(|k| !matches!(k.as_str(), "key" | "name" | "unique" | "v" | "clustered"))
    {
        return Some(in_spec(
            197,
            "InvalidIndexSpecificationOption",
            &format!(
                "The field '{unknown}' is not valid for a clustered index specification. \
                 Specification: {text}"
            ),
        ));
    }
    for field in spec.keys() {
        if matches!(field.as_str(), "clustered" | "unique") {
            if let Err(e) = argtypes::require_index_spec_bool(spec, field) {
                return Some(e);
            }
        }
    }
    if !spec.get("clustered").is_some_and(crate::util::truthy) {
        return Some(in_spec(
            6492800,
            "Location6492800",
            "Value 'false' for field 'clustered' is invalid",
        ));
    }
    if !spec.get("unique").is_some_and(crate::util::truthy) {
        return Some(in_spec(
            67,
            "CannotCreateIndex",
            "The 'unique' field is required when 'clustered' is specified",
        ));
    }
    None
}

/// A clustered spec that parsed, checked as mongod's build checks it
/// (measured 8.2.11, 2026-12-06, RM-858): on a collection that does not
/// exist yet it is 6100900. On a clustered collection a spec whose key is
/// the clustered index's key is that index, already there (`Ok`), unless it
/// names a different `v` (6100908); an `_id` key other than `{_id: 1}`, or the name `_id_` on another key, is 2.
/// Any other spec, and any spec on a collection that is not clustered, is
/// 6243700, quoting the spec with `v` filled in.
fn clustered_spec_existing(
    spec: &Document,
    exists: bool,
    clustered_index: Option<&Document>,
) -> Result<(), CommandError> {
    if !exists {
        return Err(CommandError::new(
            6100900,
            "Location6100900",
            "Cannot implicitly create a new collection with createIndex 'clustered' option",
        ));
    }
    if let Some(ci) = clustered_index {
        let key = spec.get_document("key").ok();
        if key.is_some() && key == ci.get_document("key").ok() {
            let theirs = ci
                .get("v")
                .map_or(2, |v| crate::util::as_i64(v).unwrap_or(2));
            if let Some(v) = spec.get("v") {
                if crate::util::as_i64(v) != Some(theirs) {
                    let text = argtypes::render_stage_value(&Bson::Document(spec.clone()));
                    return Err(CommandError::new(
                        6100908,
                        "Location6100908",
                        format!(
                            "Error in specification {text} :: caused by :: Cannot create an \
                             index with the same key pattern as the collection's \
                             clusteredIndex but a different 'v' field"
                        ),
                    ));
                }
            }
            return Ok(());
        }
        if let Some(k) = key.filter(|k| k.len() == 1 && k.contains_key("_id")) {
            let shown = argtypes::render_stage_value(&Bson::Document(k.clone()));
            return Err(CommandError::new(
                2,
                "BadValue",
                format!("The field 'key' for an _id index must be {{_id: 1}}, but got {shown}"),
            ));
        }
        if spec.get_str("name") == Ok("_id_") {
            let shown = key.map_or_else(
                || "{}".to_string(),
                |k| argtypes::render_stage_value(&Bson::Document(k.clone())),
            );
            return Err(CommandError::new(
                2,
                "BadValue",
                format!(
                    "The index name '_id_' is reserved for the _id index, which must have key \
                     pattern {{_id: 1}}, found key: {shown}"
                ),
            ));
        }
    }
    let mut shown = spec.clone();
    if !shown.contains_key("v") {
        shown.insert("v", 2);
    }
    let text = argtypes::render_stage_value(&Bson::Document(shown));
    Err(CommandError::new(
        6243700,
        "Location6243700",
        format!(
            "Error in specification {text} :: caused by :: Cannot create index with option \
             'clustered' that does not match an existing clustered index"
        ),
    ))
}

/// An index's spec as mongod's catalog entry holds it, which `$indexStats`
/// and `validate` show: the three flags it parses ahead of the key, the
/// others as sent, then the collation and the version of a 2dsphere index
/// (measured 8.2.11, 2027-01-01).
pub(crate) fn held_spec(spec: Document) -> Document {
    const FLAGS: [&str; 3] = ["unique", "hidden", "prepareUnique"];
    const LAST: [&str; 2] = ["collation", "2dsphereIndexVersion"];
    let mut out = Document::new();
    let mut take = |wanted: &dyn Fn(&str) -> bool| {
        for (k, v) in spec.iter().filter(|(k, _)| wanted(k)) {
            out.insert(k.clone(), v.clone());
        }
    };
    take(&|k| k == "v");
    for flag in FLAGS {
        take(&|k| k == flag);
    }
    take(&|k| k != "v" && !FLAGS.contains(&k) && !LAST.contains(&k));
    for last in LAST {
        take(&|k| k == last);
    }
    out
}

/// A given `originalSpec` as mongod keeps it: a spec it parsed, without what
/// it drops from one, and with what it fills in (measured 8.2.11,
/// 2027-01-01).
fn kept_original(given: &Document, collation: Option<&Bson>) -> Document {
    let mut kept = Document::new();
    for (k, v) in given {
        match (k.as_str(), v) {
            ("ns" | "collation", _) => {}
            ("originalSpec", Bson::Document(inner)) => {
                kept.insert(k.clone(), kept_original(inner, inner.get("collation")));
            }
            ("expireAfterSeconds", v) if as_i64(v).is_some_and(|n| n < 0) => {
                kept.insert(k.clone(), i32::MAX);
            }
            _ => {
                kept.insert(k.clone(), v.clone());
            }
        }
    }
    if !kept.contains_key("v") {
        kept.insert("v", 2_i32);
    }
    if let Some(collation) = collation {
        kept.insert("collation", collation.clone());
    }
    kept
}

/// A refusal `e` of `spec`, the request's `at`th, as mongod words it: on a
/// time-series collection it quotes the spec as made for the buckets.
fn requoted(
    mut e: CommandError,
    at: usize,
    spec: &Document,
    layout: Option<&crate::ts_buckets::Layout>,
    bucket_specs: Option<&Vec<Bson>>,
) -> CommandError {
    if let Some(layout) = layout {
        let quoted = match bucket_specs.and_then(|sent| sent.get(at)) {
            Some(sent) => sent.clone(),
            None => Bson::Document(crate::ts_bucket_ns::quoted_spec(spec, layout)),
        };
        let text = |spec: &Document| argtypes::render_stage_value(&Bson::Document(spec.clone()));
        if let Bson::Document(quoted) = quoted {
            e.errmsg = e.errmsg.replace(&text(spec), &text(&quoted));
            // As it stands once mongod has filled in the version, of the
            // spec it keeps first.
            if !spec.contains_key("v") {
                let mut versioned = spec.clone();
                versioned.insert("v", 2_i32);
                let mut shown = quoted;
                if let Ok(original) = shown.get_document_mut("originalSpec") {
                    if bucket_specs.is_none() {
                        original.insert("v", 2_i32);
                    }
                }
                shown.insert("v", 2_i32);
                e.errmsg = e.errmsg.replace(&text(&versioned), &text(&shown));
            }
        }
    }
    e
}

/// What mongod says of the first field of `spec` no index spec has.
fn unknown_index_field(spec: &Document) -> Option<String> {
    let unknown = spec.keys().find(|k| {
        !matches!(k.as_str(), "key" | "name") && !INDEX_SPEC_KNOWN_OPTIONS.contains(&k.as_str())
    })?;
    Some(format!(
        "The field '{unknown}' is not valid for an index specification. Specification: {}",
        argtypes::render_stage_value(&Bson::Document(spec.clone()))
    ))
}

/// The option fields mongod's index-spec parse reads, checked as it reads
/// them (measured 8.2.11, 2026-11-24 over every option and value class):
/// a field it does not know is refused first (197), then each field in the
/// order the spec gives them -- the first that is refused answers -- by its
/// type (14), its value where that is checked on the spot (`v`, the key,
/// `wildcardProjection`). What it checks once the fields are read
/// (`weights` on a key that is no text key, the TTL, the collation, the
/// storage engine) is in [`index_spec_problem`] and the build.
fn index_spec_fields_problem(spec: &Document) -> Option<CommandError> {
    let text = argtypes::render_stage_value(&Bson::Document(spec.clone()));
    let in_spec = |code: i32, name: &str, why: &str| {
        CommandError::new(
            code,
            name,
            format!("Error in specification {text} :: caused by :: {why}"),
        )
    };
    let mismatch = |field: &str, want: &str, v: &Bson| {
        in_spec(
            14,
            "TypeMismatch",
            &format!(
                "The field '{field}' must be {want}, but got {}",
                secantus_core::query::bson_type_name(v)
            ),
        )
    };
    if spec.contains_key("clustered") {
        return clustered_spec_problem(spec, &text);
    }
    let key = spec.get_document("key").ok();
    // The `_id` index has an unknown-field check of its own.
    let is_id = key.is_some_and(|k| {
        k.len() == 1 && k.contains_key("_id") && !secantus_core::hashed::is_hashed_spec(&k["_id"])
    });
    if !is_id {
        if let Some(unknown) = unknown_index_field(spec) {
            return Some(in_spec(197, "InvalidIndexSpecificationOption", &unknown));
        }
    }
    let is_number = |v: &Bson| {
        matches!(
            v,
            Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
        )
    };
    for (field, value) in spec {
        match field.as_str() {
            "key" => {
                if !matches!(value, Bson::Document(_)) {
                    return Some(mismatch("key", "an object", value));
                }
                if let Some(e) = key_problem(spec) {
                    return Some(e);
                }
            }
            "name" => {
                if !matches!(value, Bson::String(_)) {
                    return Some(mismatch("name", "a string", value));
                }
            }
            "v" => {
                if !is_number(value) {
                    return Some(mismatch("v", "a number", value));
                }
                if let Some(v) = as_i64(value).filter(|v| !(1..=2).contains(v)) {
                    return Some(in_spec(
                        67,
                        "CannotCreateIndex",
                        &format!(
                            "Invalid index specification {text}; cannot create an index with \
                             v={v}"
                        ),
                    ));
                }
            }
            "hidden" => {
                if !matches!(value, Bson::Boolean(_)) {
                    return Some(mismatch("hidden", "a bool", value));
                }
            }
            // The spec an index on a time-series collection's buckets was asked
            // for with: a spec itself, its fields known ones.
            "originalSpec" => {
                let Bson::Document(original) = value else {
                    return Some(mismatch(field, "an object", value));
                };
                let unset = |d: &Document| d.is_empty();
                if unset(original) {
                    return Some(in_spec(
                        2,
                        "BadValue",
                        "The field 'originalSpec' cannot be an empty object.",
                    ));
                }
                if original.get_document("collation").is_ok_and(unset) {
                    return Some(in_spec(
                        2,
                        "BadValue",
                        "The field 'collation' cannot be an empty object.",
                    ));
                }
                // Its own faults are the outer spec's.
                let refused = index_spec_fields_problem(original).or_else(|| {
                    let nameless = original.contains_key("key") && !original.contains_key("name");
                    if nameless {
                        return Some(in_spec(
                            9,
                            "FailedToParse",
                            "The 'name' field is a required property of an index specification",
                        ));
                    }
                    index_spec_problem(original)
                });
                // (A name that is empty is none of its faults.)
                let refused = refused.filter(|_| original.get_str("name") != Ok(""));
                if let Some(mut e) = refused {
                    let inner = argtypes::render_stage_value(value);
                    e.errmsg = e.errmsg.replacen(
                        &format!("Error in specification {inner} ::"),
                        &format!("Error in specification {text} ::"),
                        1,
                    );
                    return Some(e);
                }
            }
            "unique" | "sparse" | "background" | "prepareUnique" => {
                if let Err(e) = argtypes::require_index_spec_bool(spec, field) {
                    return Some(e);
                }
            }
            "weights" | "partialFilterExpression" | "collation" => {
                // `weights` also takes a string (`"$**"`), which only a text
                // key can use.
                if !matches!(value, Bson::Document(_))
                    && !(field == "weights" && matches!(value, Bson::String(_)))
                {
                    return Some(mismatch(field, "an object", value));
                }
            }
            "default_language" | "language_override" => {
                if !matches!(value, Bson::String(_)) {
                    return Some(mismatch(field, "a string", value));
                }
            }
            "textIndexVersion"
            | "2dsphereIndexVersion"
            | "bits"
            | "min"
            | "max"
            | "bucketSize"
            | "coarsestIndexedLevel"
            | "finestIndexedLevel" => {
                if !is_number(value) {
                    return Some(mismatch(field, "a number", value));
                }
            }
            "wildcardProjection" => {
                let wildcards =
                    key.is_some_and(|k| k.keys().any(|f| f == "$**" || f.ends_with(".$**")));
                if !wildcards {
                    return Some(in_spec(
                        2,
                        "BadValue",
                        "The field 'wildcardProjection' is only allowed in 'wildcard' indexes",
                    ));
                }
                let Bson::Document(projection) = value else {
                    return Some(mismatch(field, "a non-empty object", value));
                };
                if !key.is_some_and(|k| k.contains_key("$**")) {
                    return Some(in_spec(
                        9,
                        "FailedToParse",
                        "The field 'wildcardProjection' is only allowed when 'key' is \
                         {\"$**\": \u{b1}1}",
                    ));
                }
                if projection.is_empty() {
                    return Some(in_spec(
                        9,
                        "FailedToParse",
                        "The 'wildcardProjection' field can't be an empty object",
                    ));
                }
                // A compound key's projection is an inclusion or an exclusion
                // (`_id` apart), told before it is parsed (8.2.11, 2026-12-10).
                if key.is_some_and(|k| k.len() > 1) {
                    let falsy = |v: &Bson| crate::util::truthy_number_or_bool(v) == Some(false);
                    let mut flags = projection
                        .iter()
                        .filter(|(path, _)| *path != "_id")
                        .map(|(_, v)| falsy(v));
                    if let Some(first) = flags.next() {
                        if flags.any(|f| f != first) {
                            return Some(in_spec(
                                7_246_211,
                                "Location7246211",
                                "The wildcardProjection cannot combine inclusion and exclusion \
                                 statements, with the exception that _id may be excluded for \
                                 inclusion projections and included for exclusion projections",
                            ));
                        }
                    }
                }
                // mongod parses it as an aggregation projection that bans
                // computed fields (measured 8.2.11, 2026-11-29, RM-794).
                if let Err(f) = secantus_core::expr_parse::wildcard_projection_spec(projection) {
                    if let Some((code, why)) = f.as_mongo() {
                        let name = crate::mongod_codes::code_name(code)
                            .map_or_else(|| format!("Location{code}"), str::to_string);
                        return Some(CommandError::new(
                            code,
                            name,
                            format!(
                                "Error in specification {text} :: caused by :: Failed to parse \
                                 projection: wildcardProjection :: caused by :: {why}"
                            ),
                        ));
                    }
                }
                // An exclusion on a compound key names every one of the others.
                let excluding = projection
                    .values()
                    .all(|v| crate::util::truthy_number_or_bool(v) == Some(false));
                if excluding && key.is_some_and(|k| k.len() > 1) {
                    let regular = key.iter().flat_map(|k| k.keys()).find(|f| {
                        *f != "$**"
                            && !projection.keys().any(|path| {
                                *f == path
                                    || f.strip_prefix(path.as_str())
                                        .is_some_and(|r| r.starts_with('.'))
                            })
                    });
                    if let Some(field) = regular {
                        // A path below the field excludes part of it only.
                        let code = if projection.keys().any(|p| {
                            p.strip_prefix(field.as_str())
                                .is_some_and(|r| r.starts_with('.'))
                        }) {
                            7_246_209
                        } else {
                            7_246_210
                        };
                        return Some(in_spec(
                            code,
                            &format!("Location{code}"),
                            &format!(
                                "wildcardProjection paths must exclude all regular index \
                                 fields, however '{field}'is not excluded"
                            ),
                        ));
                    }
                }
                // A compound wildcard key's other fields are indexed whole: a
                // projection may not include any of them (or what holds one).
                let included = |v: &Bson| {
                    !matches!(v, Bson::Boolean(false))
                        && crate::util::truthy_number_or_bool(v) != Some(false)
                };
                for field in key.iter().flat_map(|k| k.keys()).filter(|f| *f != "$**") {
                    let overlap = projection.iter().find(|(path, v)| {
                        included(v)
                            && (field == *path
                                || field
                                    .strip_prefix(path.as_str())
                                    .is_some_and(|r| r.starts_with('.')))
                    });
                    if let Some((path, _)) = overlap {
                        return Some(in_spec(
                            7_246_208,
                            "Location7246208",
                            &format!(
                                "Index Key and Wildcard Projection cannot contain overlapping \
                                 fields, however '{field}' index field is overlapping with \
                                 '{path}' wildcardProjection path"
                            ),
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// A spec as mongod has filled it in once it has read the fields: a TTL out
/// of range is the largest one, and the version is there.
fn filled_index_spec(spec: &Document) -> Document {
    let mut filled = spec.clone();
    if let Some(ttl) = filled.get_mut("expireAfterSeconds") {
        if !as_i64(ttl).is_some_and(|n| (0..=i64::from(i32::MAX)).contains(&n)) {
            *ttl = Bson::Int32(i32::MAX);
        }
    }
    if !filled.contains_key("v") {
        filled.insert("v", 2_i32);
    }
    filled
}

/// What mongod refuses in a `create`'s `idIndex`, in its order (measured
/// 8.2.11, 2026-12-28): the fields as `createIndexes` reads them but quoted
/// without the spec, then the options, the key, the collation, the name.
/// `default` is the collection's own collation; `None` when that is refused,
/// which mongod says before it compares the two.
pub(crate) fn id_index_problem(
    spec: &Document,
    default: Option<Option<&secantus_core::collation::Collation>>,
) -> Option<CommandError> {
    let text = argtypes::render_stage_value(&Bson::Document(spec.clone()));
    let refuse =
        |code: i32, name: &str, why: String| Some(CommandError::new(code, name.to_string(), why));
    if !spec.contains_key("clustered") {
        if let Some(unknown) = spec.keys().find(|k| {
            !matches!(k.as_str(), "key" | "name") && !INDEX_SPEC_KNOWN_OPTIONS.contains(&k.as_str())
        }) {
            return refuse(
                197,
                "InvalidIndexSpecificationOption",
                format!(
                    "The field '{unknown}' is not valid for an index specification. \
                     Specification: {text}"
                ),
            );
        }
    }
    if let Some(mut e) = index_spec_fields_problem(spec) {
        let prefix = format!("Error in specification {text} :: caused by :: ");
        if let Some(why) = e.errmsg.strip_prefix(&prefix) {
            e.errmsg = why.to_string();
        }
        return Some(e);
    }
    if matches!(spec.get("collation"), Some(Bson::Document(c)) if c.is_empty()) {
        return refuse(
            2,
            "BadValue",
            "The field 'collation' cannot be an empty object.".into(),
        );
    }
    for field in ["key", "name"] {
        if !spec.contains_key(field) {
            return refuse(
                9,
                "FailedToParse",
                format!("The '{field}' field is a required property of an index specification"),
            );
        }
    }
    let key = spec.get_document("key").ok()?;
    let on = |option: &str| {
        spec.get(option)
            .is_some_and(|v| crate::util::truthy_number_or_bool(v) == Some(true))
    };
    let invalid = if on("unique") && on("prepareUnique") {
        Some("cannot create an index with the 'unique' option and the 'prepareUnique' option")
    } else if spec.contains_key("weights") && !key.values().any(|v| v.as_str() == Some("text")) {
        Some("the field 'weights' can only be specified with text indexes")
    } else {
        None
    };
    if let Some(why) = invalid {
        return refuse(
            67,
            "CannotCreateIndex",
            format!("Invalid index specification {text}; {why}"),
        );
    }
    let mut filled = filled_index_spec(spec);
    if let Some(option) = spec
        .keys()
        .find(|k| !matches!(k.as_str(), "key" | "name" | "v" | "ns" | "collation"))
    {
        return refuse(
            197,
            "InvalidIndexSpecificationOption",
            format!(
                "The field '{option}' is not valid for an _id index specification. \
                 Specification: {}",
                argtypes::render_stage_value(&Bson::Document(filled))
            ),
        );
    }
    if key.len() != 1 || key.get("_id").and_then(as_i64) != Some(1) {
        return refuse(
            2,
            "BadValue",
            format!(
                "The field 'key' for an _id index must be {{_id: 1}}, but got {}",
                crate::ddl_checks::spaced_value(&Bson::Document(key.clone()))
            ),
        );
    }
    let default = default?;
    let own = match crate::util::requested_collation(spec) {
        Ok(requested) => requested.named(),
        Err(e) => return Some(e),
    };
    let same = match (&own, default) {
        (None, _) | (Some(None), None) => true,
        (Some(Some(own)), Some(default)) => own.same(default),
        _ => false,
    };
    if !same {
        return refuse(
            2,
            "BadValue",
            "'idIndex' must have the same collation as the collection.".into(),
        );
    }
    if spec.get_str("name") == Ok("") {
        filled.remove("collation");
        if let Some(default) = default {
            filled.insert("collation", default.spec().clone());
        }
        return refuse(
            67,
            "CannotCreateIndex",
            format!(
                "Error in specification {} :: caused by :: index name cannot be empty",
                argtypes::render_stage_value(&Bson::Document(filled))
            ),
        );
    }
    None
}

/// Why mongod refuses an index spec before building anything, or `None`.
/// Each message is what 8.2.11 answered (2026-10-10); all of these specs
/// used to be accepted and an index built from them.
fn index_spec_problem(spec: &Document) -> Option<CommandError> {
    let text = argtypes::render_stage_value(&Bson::Document(spec.clone()));
    // Some checks run after mongod has filled in the index version.
    let mut versioned = spec.clone();
    if !versioned.contains_key("v") {
        versioned.insert("v", 2_i32);
    }
    let versioned_text = argtypes::render_stage_value(&Bson::Document(versioned));
    let in_spec = |code: i32, name: &str, text: &str, why: &str| {
        CommandError::new(
            code,
            name,
            format!("Error in specification {text} :: caused by :: {why}"),
        )
    };
    let cannot = |why: &str| in_spec(67, "CannotCreateIndex", &text, why);
    let Some(Bson::Document(key)) = spec.get("key") else {
        return spec.get("key").is_none().then(|| {
            in_spec(
                9,
                "FailedToParse",
                &text,
                "The 'key' field is a required property of an index specification",
            )
        });
    };
    if let Some(e) = key_problem(spec) {
        return Some(e);
    }
    // Two options that exclude each other come before every other check on
    // the spec's meaning (8.2.11, 2026-11-24).
    if spec
        .get("unique")
        .is_some_and(|v| crate::util::truthy_number_or_bool(v) == Some(true))
        && spec
            .get("prepareUnique")
            .is_some_and(|v| crate::util::truthy_number_or_bool(v) == Some(true))
    {
        return Some(cannot(&format!(
            "Invalid index specification {text}; cannot create an index with the 'unique' \
             option and the 'prepareUnique' option"
        )));
    }
    let name = spec.get_str("name").ok();
    if name == Some("") {
        return Some(in_spec(
            67,
            "CannotCreateIndex",
            &versioned_text,
            "index name cannot be empty",
        ));
    }
    if name == Some("*") {
        return Some(CommandError::new(
            2,
            "BadValue",
            "The index name '*' is not valid.",
        ));
    }
    // The `_id` index is `{_id: 1}` and takes no options of its own.
    // (A hashed index on `_id` is an index of its own.)
    if key.len() == 1
        && key.contains_key("_id")
        && !secantus_core::hashed::is_hashed_spec(&key["_id"])
    {
        if as_i64(&key["_id"]) != Some(1) {
            return Some(CommandError::new(
                2,
                "BadValue",
                format!(
                    "The field 'key' for an _id index must be {{_id: 1}}, but got {}",
                    argtypes::render_stage_value(&Bson::Document(key.clone()))
                ),
            ));
        }
        if matches!(spec.get("collation"), Some(Bson::Document(c)) if c.is_empty()) {
            return Some(in_spec(
                2,
                "BadValue",
                &text,
                "The field 'collation' cannot be an empty object.",
            ));
        }
        if spec.contains_key("weights") {
            return Some(cannot(&format!(
                "Invalid index specification {text}; the field 'weights' can only be specified \
                 with text indexes"
            )));
        }
        if let Some(option) = spec
            .keys()
            .find(|k| !matches!(k.as_str(), "key" | "name" | "v" | "ns" | "collation"))
        {
            return Some(CommandError::new(
                197,
                "InvalidIndexSpecificationOption",
                format!(
                    "The field '{option}' is not valid for an _id index specification. \
                     Specification: {}",
                    argtypes::render_stage_value(&Bson::Document(filled_index_spec(spec)))
                ),
            ));
        }
    }
    // A compound index on every field (`$**`, not `a.$**`) says which in
    // `wildcardProjection` (measured 8.2.11, 2026-12-10, RM-1111).
    if key.len() > 1 && key.contains_key("$**") && !spec.contains_key("wildcardProjection") {
        return Some(cannot(
            "Compound wildcard indexes on all fields must also specify 'wildcardProjection' option",
        ));
    }
    // A hashed index takes no uniqueness and one hashed field, measured
    // 8.2.11 (2026-11-23); the unique refusal comes first.
    let hashed = key
        .values()
        .filter(|v| secantus_core::hashed::is_hashed_spec(v))
        .count();
    if hashed > 0 {
        let unique = spec.get("unique").is_some_and(|v| {
            matches!(
                v,
                Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_)
            ) && !is_falsy(v)
        });
        if unique {
            return Some(CommandError::new(
                16764,
                "Location16764",
                "Currently hashed indexes cannot guarantee uniqueness. Use a regular index.",
            ));
        }
        if hashed > 1 {
            return Some(CommandError::new(
                31303,
                "Location31303",
                format!(
                    "A maximum of one index field is allowed to be hashed but found {hashed} \
                     for 'key' {}",
                    argtypes::render_stage_value(&Bson::Document(key.clone()))
                ),
            ));
        }
    }
    // A `2dsphere` index is one of three formats.
    if key
        .values()
        .any(|v| matches!(v, Bson::String(p) if p == "2dsphere"))
    {
        // Its covering's levels (RM-149, measured 8.2.11, 2026-10-16): a
        // number exactly representable as an integer, coarsest at least 0,
        // finest at most 30 and not below coarsest. The defaults are the
        // levels of a 2,000 km and a 110 m cell edge (2 and 16), which is why
        // `{finestIndexedLevel: 1}` alone is refused.
        let level = |field: &str, default: i64| -> Result<i64, CommandError> {
            match spec.get(field) {
                None => Ok(default),
                Some(Bson::Int32(n)) => Ok(i64::from(*n)),
                Some(Bson::Int64(n)) => Ok(*n),
                Some(Bson::Double(d)) if d.is_finite() && d.fract() == 0.0 => Ok(*d as i64),
                Some(v @ (Bson::Double(_) | Bson::Decimal128(_))) => Err(CommandError::new(
                    2,
                    "BadValue",
                    format!(
                        "Expected field \"{field}\" to have a value exactly representable as a \
                         64-bit integer, but found {field}: {}",
                        argtypes::render_stage_value(v)
                    ),
                )),
                Some(other) => Err(in_spec(
                    14,
                    "TypeMismatch",
                    &text,
                    &format!(
                        "The field '{field}' must be a number, but got {}",
                        secantus_core::query::bson_type_name(other)
                    ),
                )),
            }
        };
        let radius = secantus_core::geoshape::EARTH_RADIUS_METERS;
        let edge = |metres: f64| {
            i64::from(secantus_core::s2legacy::AVG_EDGE.closest_level(metres / radius))
        };
        let coarsest = match level("coarsestIndexedLevel", edge(2_000_000.0)) {
            Ok(v) => v,
            Err(e) => return Some(e),
        };
        let finest = match level("finestIndexedLevel", edge(110.0)) {
            Ok(v) => v,
            Err(e) => return Some(e),
        };
        let refused = if coarsest < 0 {
            Some((16747, "coarsestIndexedLevel must be >= 0"))
        } else if finest > 30 {
            Some((16748, "finestIndexedLevel must be <= 30"))
        } else if finest < coarsest {
            Some((16749, "finestIndexedLevel must be >= coarsestIndexedLevel"))
        } else {
            None
        };
        if let Some((code, why)) = refused {
            return Some(CommandError::new(code, format!("Location{code}"), why));
        }
        if let Some(version) = spec.get("2dsphereIndexVersion") {
            // Read as a 64-bit integer, a fraction truncated (8.2.11,
            // 2026-10-15: 3.5 passes here, 4.5 is unsupported); a double
            // that is not finite is an invalid value. Whether a fraction is
            // allowed at all is the index builder's question.
            let read = match version {
                Bson::Int32(n) => Some(Some(i64::from(*n))),
                Bson::Int64(n) => Some(Some(*n)),
                Bson::Double(d) if !d.is_finite() => Some(None),
                Bson::Double(d) => Some(Some(d.trunc() as i64)),
                Bson::Decimal128(d) => Some(Some(
                    d.to_string().parse::<f64>().map_or(0, |d| d.trunc() as i64),
                )),
                _ => None,
            };
            let Some(read) = read else {
                return Some(CommandError::new(
                    14,
                    "TypeMismatch",
                    format!(
                        "Error in specification {text} :: caused by :: The field \
                             '2dsphereIndexVersion' must be a number, but got {}",
                        secantus_core::query::bson_type_name(version)
                    ),
                ));
            };
            let why = match read {
                None => Some("Invalid value for"),
                Some(n) if !(1..=3).contains(&n) => Some("unsupported"),
                Some(_) => None,
            };
            if let Some(why) = why {
                // mongod has added the index version to the spec by now.
                let with_v = text
                    .strip_suffix(" }")
                    .map_or(text.clone(), |open| format!("{open}, v: 2 }}"));
                return Some(CommandError::new(
                    67,
                    "CannotCreateIndex",
                    format!(
                        "Error in specification {with_v} :: caused by :: {why} geo index \
                             version {{ 2dsphereIndexVersion : 2dsphereIndexVersion: {} }}, \
                             only versions: [1,2,3] are supported",
                        argtypes::render_stage_value(version)
                    ),
                ));
            }
        }
    }
    // A `2d` index's options are numbers whatever the index (measured
    // 8.2.11, 2026-10-15: `bits: "x"` on `{q: 1}` is refused as well).
    for option in ["bits", "min", "max"] {
        if let Some(v) = spec.get(option) {
            if !matches!(
                v,
                Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
            ) {
                return Some(in_spec(
                    14,
                    "TypeMismatch",
                    &text,
                    &format!(
                        "The field '{option}' must be a number, but got {}",
                        secantus_core::query::bson_type_name(v)
                    ),
                ));
            }
        }
    }
    if spec.contains_key("partialFilterExpression")
        && secantus_core::index_keys::spec_flag(spec, "sparse")
    {
        return Some(in_spec(
            67,
            "CannotCreateIndex",
            &versioned_text,
            "cannot mix \"partialFilterExpression\" and \"sparse\" options",
        ));
    }
    // A partial filter takes a narrow set of operators. The others were
    // accepted and an index built that the planner could never reason about.
    if let Some(Bson::Document(filter)) = spec.get("partialFilterExpression") {
        if let Some(e) = partial_filter_error(spec, filter) {
            return Some(e);
        }
    }
    // What mongod checks once it has read every field, in its order
    // (measured 8.2.11, 2026-11-24): `weights` on a key that is no text key,
    // then the TTL.
    if spec.contains_key("weights") && !key.values().any(|v| v.as_str() == Some("text")) {
        return Some(cannot(&format!(
            "Invalid index specification {text}; the field 'weights' can only be specified \
             with text indexes"
        )));
    }
    None
}

/// The refusal of `spec` for what its partial filter holds; `filter` is that
/// of the index, which on a time-series collection is the one on the buckets.
pub(crate) fn partial_filter_error(spec: &Document, filter: &Document) -> Option<CommandError> {
    let shown = |spec: &Document| argtypes::render_stage_value(&Bson::Document(spec.clone()));
    let text = shown(spec);
    let versioned_text = || {
        let mut versioned = spec.clone();
        if !versioned.contains_key("v") {
            versioned.insert("v", 2_i32);
        }
        shown(&versioned)
    };
    let in_spec = |code: i32, name: &str, text: &str, why: &str| {
        CommandError::new(
            code,
            name,
            format!("Error in specification {text} :: caused by :: {why}"),
        )
    };
    match partial_filter_problem(filter) {
        Some(PartialProblem::NotAllowed(code, name, op)) => Some(in_spec(
            code,
            name,
            &text,
            &format!("{op} is not allowed in this context"),
        )),
        // Parsed whole before what it holds is judged.
        _ if partial_filter_refusal(filter).is_some() => {
            let (code, why) = partial_filter_refusal(filter)?;
            Some(in_spec(
                code,
                &crate::util::error_code_name(code),
                &text,
                &why,
            ))
        }
        Some(PartialProblem::Unsupported(tree)) => Some(in_spec(
            67,
            "CannotCreateIndex",
            &versioned_text(),
            &format!("Expression not supported in partial index: {tree}"),
        )),
        Some(PartialProblem::TooDeep) => Some(in_spec(
            67,
            "CannotCreateIndex",
            &versioned_text(),
            &format!("partialFilterExpression depth may not exceed {MAX_PARTIAL_FILTER_DEPTH}"),
        )),
        None => None,
    }
}

/// What is wrong with a spec's TTL: one field, and a non-negative 32-bit
/// number of seconds. mongod looks at it only once no index of the request
/// conflicts with one the collection has (measured 8.2.11, 2027-01-01).
fn ttl_problem(spec: &Document) -> Option<CommandError> {
    let text = argtypes::render_stage_value(&Bson::Document(spec.clone()));
    let key = spec.get_document("key").ok()?;
    if let Err(e) = argtypes::require_index_spec_ttl(spec, "expireAfterSeconds") {
        return Some(e);
    }
    if let Some(seconds) = spec.get("expireAfterSeconds") {
        let ttl = |why: &str| {
            CommandError::new(
                67,
                "CannotCreateIndex",
                format!(". Index spec: {text} :: caused by :: {why}"),
            )
        };
        if matches!(seconds, Bson::Double(d) if d.is_nan()) {
            return Some(ttl("TTL index 'expireAfterSeconds' option must not be NaN"));
        }
        if let Some(n) = as_i64(seconds) {
            if matches!(
                seconds,
                Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
            ) {
                if n < 0 {
                    return Some(ttl(
                        "TTL index 'expireAfterSeconds' option cannot be less than 0",
                    ));
                }
                if n > i32::MAX as i64 {
                    return Some(ttl(
                        "TTL index 'expireAfterSeconds' must be within the range of a 32-bit \
                         integer",
                    ));
                }
                if key.len() > 1 {
                    return Some(CommandError::new(
                        67,
                        "CannotCreateIndex",
                        format!(
                            "TTL indexes are single-field indexes, compound indexes do not \
                             support TTL. Index spec: {text}"
                        ),
                    ));
                }
            }
        }
    }
    None
}

/// The index plugin names mongod 8.2 recognises in a key pattern.
const KNOWN_INDEX_PLUGINS: &[&str] = &["2d", "2dsphere", "text", "hashed", "2dsphere_bucket"];

/// The fields `collMod` accepts, besides the generic command arguments.
pub(crate) const COLLMOD_FIELDS: &[&str] = &[
    "validator",
    "validationLevel",
    "validationAction",
    "index",
    "viewOn",
    "pipeline",
    "expireAfterSeconds",
    "changeStreamPreAndPostImages",
    "timeseries",
    "cappedSize",
    "cappedMax",
    "dryRun",
    "recordIdsReplicated",
    "timeseriesBucketsMayHaveMixedSchemaData",
];

/// Whether `system.{rest}` is one of the collections mongod keeps its own
/// state in, which a client may write too (measured 8.2.11, 2026-12-29).
fn internal_system_collection(db: &str, rest: &str) -> bool {
    match db {
        "config" => matches!(
            rest,
            "sessions" | "indexBuilds" | "preimages" | "sharding_ddl_coordinators"
        ),
        "local" => matches!(rest, "replset" | "healthlog"),
        _ => false,
    }
}

/// mongod's refusal of a collection name it will not create (measured 8.2.11,
/// 2026-10-01). These used to be created.
fn invalid_collection_name(db: &str, coll: &str) -> Option<CommandError> {
    let err = |m: String| Some(CommandError::new(73, "InvalidNamespace", m));
    if coll.is_empty() {
        return err(format!("Invalid namespace specified: {db}"));
    }
    if coll.contains('\0') && crate::bsondoc::key_bytes(coll).is_none() {
        return err("namespaces cannot have embedded null characters".to_string());
    }
    if coll.starts_with('.') {
        return err(format!("Collection names cannot start with '.': {coll}"));
    }
    if coll.contains('$') {
        return err(format!("Invalid collection name: {coll}"));
    }
    if let Some(rest) = coll.strip_prefix("system.") {
        let allowed = matches!(
            rest,
            "views" | "profile" | "js" | "users" | "roles" | "version"
        ) || rest.starts_with("buckets.")
            || internal_system_collection(db, rest);
        if !allowed {
            return err(format!("Invalid system namespace: {db}.{coll}"));
        }
    }
    None
}

/// mongod's refusal of a namespace a WRITE command (insert, update, delete,
/// findAndModify, createIndexes) may not touch -- measured 8.2.11,
/// 2026-10-05. These were accepted, and an insert created a collection mongod
/// cannot hold (`a$b`, `system.foo`, a 300-character name). Stricter than
/// `create` in two ways: the 255-character namespace limit, and the system
/// collections a client may not write (`system.views` / `system.profile`,
/// and `system.roles` / `system.version` outside `admin`).
/// `system.buckets.*` is left to the existing timeseries handling.
pub(crate) fn invalid_write_namespace(db: &str, coll: &str) -> Option<CommandError> {
    let err = |m: String| Some(CommandError::new(73, "InvalidNamespace", m));
    if let Some(e) = invalid_collection_name(db, coll) {
        if !coll.starts_with("system.") {
            return Some(e);
        }
    }
    if let Some(rest) = coll.strip_prefix("system.") {
        match rest {
            "js" | "users" => {}
            "roles" | "version" if db == "admin" => {}
            "views" | "profile" => return err(format!("cannot write to {db}.{coll}")),
            _ if rest.starts_with("buckets.") || internal_system_collection(db, rest) => {}
            _ => return err(format!("Invalid system namespace: {db}.{coll}")),
        }
    }
    let ns = format!("{db}.{coll}");
    if ns.len() > 255 {
        return err(format!(
            "Fully qualified namespace is too long. Namespace: {ns} Max: 255"
        ));
    }
    None
}

/// A UUID's canonical text from its 16 bytes.
fn uuid_text(bytes: &[u8]) -> Option<String> {
    let b: [u8; 16] = bytes.try_into().ok()?;
    Some(bson::uuid::Uuid::from_bytes(b).to_string())
}

/// mongod's spec rendering for a conflict message: its creation order, `v`,
/// then `unique`, `hidden` and `prepareUnique`, `key`, `name` and the rest
/// as given (measured 8.2.11, 2026-11-24; RM-788 found the options after
/// `name`, where 2026-10-01's probe had only the ones before it).
fn conflict_spec_text(spec: &Document) -> String {
    let skipped =
        |k: &str| matches!(k, "v" | "key" | "name" | "ns") || INDEX_CATALOG_ONLY.contains(&k);
    let before_key = ["unique", "hidden", "prepareUnique"];
    let mut out = Document::new();
    out.insert("v", 2i32);
    for f in before_key {
        if let Some(v) = spec.get(f) {
            out.insert(f, v.clone());
        }
    }
    if let Some(k) = spec.get("key") {
        out.insert("key", k.clone());
    }
    if let Some(n) = spec.get("name") {
        out.insert("name", n.clone());
    }
    for (k, v) in spec {
        if !skipped(k) && !before_key.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    argtypes::render_stage_value(&Bson::Document(out))
}

/// A spec as mongod quotes it for an EQUIVALENT index: the options that do
/// not change which index it is come last, after the name.
fn equivalent_spec_text(spec: &Document) -> String {
    let mut out = Document::new();
    out.insert("v", 2i32);
    let trailing = |k: &str| !IDENTIFYING_OPTIONS.contains(&k) && k != "prepareUnique";
    let listed =
        |k: &str| !matches!(k, "v" | "key" | "name" | "ns") && !INDEX_CATALOG_ONLY.contains(&k);
    for (k, v) in spec.iter().filter(|(k, _)| listed(k) && !trailing(k)) {
        out.insert(k.clone(), v.clone());
    }
    if let Some(k) = spec.get("key") {
        out.insert("key", k.clone());
    }
    if let Some(n) = spec.get("name") {
        out.insert("name", n.clone());
    }
    for (k, v) in spec.iter().filter(|(k, _)| listed(k) && trailing(k)) {
        out.insert(k.clone(), v.clone());
    }
    argtypes::render_stage_value(&Bson::Document(out))
}

/// The options that make two index specs different indexes.
/// Catalog bookkeeping that is not part of an index's options (and that
/// `listIndexes` already hides from clients).
/// The catalog's copy of a time-series index's spec as asked
/// ([`crate::ts_bucket_ns::original_spec`]; RM-548), listed on the buckets as `originalSpec`.
pub(crate) use secantus_core::viewdefs::TS_ORIGINAL_SPEC;

pub(crate) const INDEX_CATALOG_ONLY: &[&str] = &[
    TS_ORIGINAL_SPEC,
    // `createIndexes`'s own mark on an index still being built (RM-187).
    BUILDING_MARK,
    "multikey",
    "collationKeys",
    "buildSeq",
    "binDataOrder",
    "multikeyPaths",
    // The PostgreSQL server's, on its UNIQUE timestamp keys.
    "keyTail",
];

/// The options that, with its key, say which index a spec is: two that
/// differ only in others (`bits`, `hidden`, a TTL, ...) are equivalent, and a
/// collection has one of them (measured 8.2.11, 2027-01-01).
const IDENTIFYING_OPTIONS: &[&str] = &[
    "collation",
    "partialFilterExpression",
    "sparse",
    "unique",
    "wildcardProjection",
];

/// `spec` as mongod quotes one that was asked for: a `2dsphere` index's
/// version is settled by then.
fn with_geo_version(spec: &Document) -> Document {
    let mut spec = spec.clone();
    let geo = spec
        .get_document("key")
        .is_ok_and(|k| k.values().any(|v| v.as_str() == Some("2dsphere")));
    if geo && !spec.contains_key("2dsphereIndexVersion") {
        spec.insert("2dsphereIndexVersion", 3i32);
    }
    spec
}

/// The conflict of any of `specs` with an index the collection has, looked
/// for when one of them has a TTL mongod refuses: it reads that one as the
/// longest there is until it knows none conflicts.
fn conflict_before_ttl(
    storage: &dyn crate::Storage,
    db: &str,
    coll: &str,
    specs: &[Bson],
) -> Result<Option<CommandError>, CommandError> {
    let existing = storage.list_indexes(db, coll).map_err(command_error)?;
    for spec in specs.iter().filter_map(Bson::as_document) {
        let (Ok(key), Ok(name)) = (spec.get_document("key"), spec.get_str("name")) else {
            continue;
        };
        let mut asked = spec.clone();
        if let Some(seconds) = spec.get("expireAfterSeconds") {
            let kept = matches!(
                seconds,
                Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
            )
            .then(|| as_i64(seconds))
            .flatten()
            .and_then(|n| i32::try_from(n).ok())
            .filter(|n| *n >= 0 && !matches!(seconds, Bson::Double(d) if d.is_nan()));
            asked.insert("expireAfterSeconds", kept.unwrap_or(i32::MAX));
        }
        for flag in ["unique", "prepareUnique", "hidden"] {
            match asked.get(flag).and_then(crate::util::truthy_number_or_bool) {
                Some(true) => {
                    asked.insert(flag, true);
                }
                Some(false) => {
                    asked.remove(flag);
                }
                None => {}
            }
        }
        let collation = match spec.get_document("collation") {
            Ok(given) => secantus_core::collation::parse(given),
            Err(_) => crate::util::default_collation(storage, db, coll),
        };
        match collation {
            Some(c) => asked.insert("collation", c.spec().clone()),
            None => asked.remove("collation"),
        };
        if let Some(e) = index_conflict(&existing, name, key, &with_geo_version(&asked), None) {
            return Ok(Some(e));
        }
    }
    Ok(None)
}

fn index_options(spec: &Document) -> Document {
    spec.iter()
        .filter(|(k, _)| {
            !matches!(k.as_str(), "v" | "key" | "name" | "ns")
                && !INDEX_CATALOG_ONLY.contains(&k.as_str())
                // The version an index was built with is not looked at:
                // asking again for a `2dsphere` index creates nothing.
                && !matches!(k.as_str(), "2dsphereIndexVersion" | "textIndexVersion")
                // mongod compares two specs without `background`, and
                // `sparse: false` is no `sparse` (8.2.11, RM-788).
                && k.as_str() != "background"
                && !(k.as_str() == "sparse" && !secantus_core::index_keys::spec_flag(spec, "sparse"))
        })
        // `sparse: 1.0` is the same index as `sparse: true`.
        .map(|(k, v)| match k.as_str() {
            "sparse" => (k.clone(), Bson::Boolean(true)),
            // Two filters that parse alike are one filter: `{a: 1}` and
            // `{$and: [{a: {$eq: 1}}]}` (measured 8.2.11, 2026-12-28).
            "partialFilterExpression" => match v {
                Bson::Document(f) => (
                    k.clone(),
                    Bson::Document(crate::explain::parsed::normalized(f)),
                ),
                _ => (k.clone(), v.clone()),
            },
            _ => (k.clone(), v.clone()),
        })
        .collect()
}

/// Two specs' documents compared as mongod compares them: field order matters,
/// but numbers are equal by VALUE -- a `{filename: 1.0}` index (mongocxx's
/// GridFS creates them that way) is the same index as `{filename: 1}`.
fn docs_equal_by_value(a: &Document, b: &Document) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|((ka, va), (kb, vb))| ka == kb && values_equal_by_value(va, vb))
}

fn values_equal_by_value(a: &Bson, b: &Bson) -> bool {
    let num = |v: &Bson| match v {
        Bson::Int32(n) => Some(*n as f64),
        Bson::Int64(n) => Some(*n as f64),
        Bson::Double(d) => Some(*d),
        _ => None,
    };
    match (a, b) {
        (Bson::Document(x), Bson::Document(y)) => docs_equal_by_value(x, y),
        _ => match (num(a), num(b)) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        },
    }
}

/// mongod's answer when a requested index collides with an existing one
/// (measured 8.2.11, 2026-10-01):
///
/// * same NAME, different key or options -> 86 `IndexKeySpecsConflict`, quoting
///   both specs;
/// * same KEY and options under another name -> 85 `IndexOptionsConflict`.
///   This one used to BUILD a second, duplicate index.
fn index_conflict(
    existing: &[Document],
    name: &str,
    key: &Document,
    spec: &Document,
    buckets: Option<&crate::ts_buckets::Layout>,
) -> Option<CommandError> {
    // mongod compares, and quotes, a time-series collection's indexes as
    // they are on its buckets.
    if let Some(layout) = buckets {
        let on_buckets = |spec: &Document| {
            let mut out = crate::ts_bucket_ns::listed_on_buckets(spec.clone(), layout);
            if let Some(mark) = spec.get(BUILDING_MARK) {
                out.insert(BUILDING_MARK, mark.clone());
            }
            held_spec(out)
        };
        let existing: Vec<Document> = existing.iter().map(on_buckets).collect();
        let spec = on_buckets(spec);
        let key = spec.get_document("key").unwrap_or(key);
        return index_conflict(&existing, name, key, &spec, None);
    }
    let wanted = index_options(spec);
    for idx in existing {
        let same_name = idx.get_str("name").is_ok_and(|n| n == name);
        let same_key = idx
            .get_document("key")
            .is_ok_and(|k| docs_equal_by_value(k, key));
        let same_opts = docs_equal_by_value(&index_options(idx), &wanted);
        // The same name and key with only options that do not say WHICH index
        // it is different is an equivalent index, 85.
        let identity = |d: &Document| -> Document {
            d.iter()
                .filter(|(k, _)| IDENTIFYING_OPTIONS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        if same_name
            && same_key
            && !same_opts
            && docs_equal_by_value(&identity(&index_options(idx)), &identity(&wanted))
        {
            return Some(CommandError::new(
                85,
                "IndexOptionsConflict",
                format!(
                    "An equivalent index already exists with the same name but different \
                     options. Requested index: {}, existing index: {}",
                    conflict_spec_text(spec),
                    equivalent_spec_text(idx),
                ),
            ));
        }
        // The same key under another name, differing only in those options:
        // equivalent, and refused (measured 8.2.11, 2026-11-25).
        if !same_name
            && same_key
            && !same_opts
            && docs_equal_by_value(&identity(&index_options(idx)), &identity(&wanted))
        {
            return Some(CommandError::new(
                85,
                "IndexOptionsConflict",
                format!(
                    "An equivalent index already exists with a different name and options. \
                     Requested index: {}, existing index: {}",
                    conflict_spec_text(spec),
                    conflict_spec_text(idx),
                ),
            ));
        }
        if same_name && !(same_key && same_opts) {
            return Some(CommandError::new(
                86,
                "IndexKeySpecsConflict",
                format!(
                    "An existing index has the same name as the requested index. When index \
                     names are not specified, they are auto generated and can cause conflicts. \
                     Please refer to our documentation. Requested index: {}, existing index: {}",
                    conflict_spec_text(spec),
                    // An index being built is quoted as its build has it:
                    // `v`, `key`, `name`, then the options (mongod 8.2.11).
                    if idx.contains_key(BUILDING_MARK) {
                        let shown: Document = idx
                            .iter()
                            .filter(|(k, _)| k.as_str() != BUILDING_MARK)
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        argtypes::render_stage_value(&Bson::Document(shown))
                    } else {
                        conflict_spec_text(idx)
                    },
                ),
            ));
        }
        if !same_name && same_key && same_opts {
            return Some(CommandError::new(
                85,
                "IndexOptionsConflict",
                format!(
                    "Index already exists with a different name: {}",
                    idx.get_str("name").unwrap_or("")
                ),
            ));
        }
    }
    None
}

/// `dropIndexes` — drop a named index, or all of them with `"*"`.
/// `dropIndexes`'s `index`, parsed as mongod's IDL parses it: before the
/// command's locks, so a request without it takes none (RM-185, measured
/// 8.2.11). Returns the list of names when `index` is one.
pub fn drop_indexes_parse(doc: &Document) -> Result<Option<Vec<String>>, CommandError> {
    // A list of names is a third form `index` takes, beside a name and a key.
    let names: Option<Vec<String>> = match doc.get("index") {
        Some(Bson::Array(a)) => a.iter().map(|v| v.as_str().map(String::from)).collect(),
        _ => None,
    };
    if doc.get("index").is_none() {
        return Err(CommandError::new(
            40414,
            "IDLFailedToParse",
            "BSON field 'dropIndexes.index' is missing but a required field",
        ));
    }
    if names.is_none() {
        argtypes::require_index_name_or_key(doc, "index", "dropIndexes.index")?;
    }
    Ok(names)
}

pub fn drop_indexes(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let reply = drop_indexes_inner(doc, ctx)?;
    let name = doc.keys().next().map_or("dropIndexes", |k| k.as_str());
    sync_bucket_indexes_after(doc, name, ctx, &reply)?;
    Ok(reply)
}

fn drop_indexes_inner(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let names = drop_indexes_parse(doc)?;
    crate::generic::refuse_buckets_flag(doc)?;
    let coll = coll_arg(doc, doc.keys().next().map_or("dropIndexes", |k| k.as_str()))?;
    let storage = ctx.storage()?;
    let exists = storage
        .list_collections(&ctx.db_name)
        .map_err(command_error)?
        .iter()
        .any(|c| c == &coll);
    // `system.views` is what mongod keeps its view definitions in, a
    // collection with an `_id` index and no other. Here they are in the
    // catalog, so it exists while a view does and has only that index to
    // list (RM-588, measured 8.2.11).
    let view_definitions = !exists
        && coll == "system.views"
        && !crate::ts_buckets::view_definitions(storage, &ctx.db_name)?.is_empty();
    if !exists && !view_definitions {
        return Ok(CommandError::new(
            26,
            "NamespaceNotFound",
            format!("ns not found {}.{coll}", ctx.db_name),
        )
        .into_reply());
    }
    let listed = if view_definitions {
        vec![doc! { "v": 2i32, "key": { "_id": 1i32 }, "name": "_id_" }]
    } else {
        storage
            .list_indexes(&ctx.db_name, &coll)
            .map_err(command_error)?
    };
    let is_time_series = storage
        .get_collection_options(&ctx.db_name, &coll)
        .is_ok_and(|o| o.contains_key("timeseries"));
    // A time-series collection lists no `_id` index, so none is counted;
    // nor is a clustered collection's clustered key (measured 8.2.11).
    let clustered = storage
        .get_collection_options(&ctx.db_name, &coll)
        .is_ok_and(|o| o.contains_key("clusteredIndex"));
    // A build this command aborted before its locks (RM-187): its indexes
    // count as there and as dropped, as on mongod 8.2.11.
    let aborted = crate::index_builds::take_aborted();
    let was_building = |name: &str| aborted.iter().any(|(n, _)| n == name);
    let before =
        (listed.len() + aborted.len()).saturating_sub(usize::from(is_time_series || clustered));
    // The `_id` index is never dropped, by name, by key or in a list. By key
    // it used to be: `{dropIndexes: c, index: {_id: 1}}` removed it.
    let id_index = || {
        if is_time_series {
            CommandError::new(
                5979800,
                "Location5979800",
                "It is illegal to drop the clusteredIndex",
            )
            .into_reply()
        } else {
            CommandError::new(72, "InvalidOptions", "cannot drop _id index").into_reply()
        }
    };
    let not_found = |name: &str| {
        CommandError::new(
            27,
            "IndexNotFound",
            format!("index not found with name [{name}]"),
        )
        .into_reply()
    };
    let has =
        |name: &str| listed.iter().any(|ix| ix.get_str("name") == Ok(name)) || was_building(name);

    let mut reply = doc! { "nIndexesWas": before as i32 };
    match (names, doc.get("index")) {
        // Every name is checked before any index is dropped.
        (Some(names), _) => {
            if names.iter().any(|n| n == "_id_") {
                return Ok(id_index());
            }
            if let Some(missing) = names.iter().find(|n| !has(n)) {
                return Ok(not_found(missing));
            }
            for name in &names {
                storage
                    .drop_index(&ctx.db_name, &coll, name)
                    .map_err(command_error)?;
            }
        }
        (None, Some(Bson::String(s))) if s == "*" => {
            if !view_definitions {
                storage
                    .drop_all_indexes(&ctx.db_name, &coll)
                    .map_err(command_error)?;
            }
            reply.insert("msg", "non-_id indexes dropped for collection");
        }
        (None, Some(Bson::String(name))) => {
            if let Some(e) = crate::nul_in_namespace("index name", name) {
                return Ok(e.into_reply());
            }
            if name == "_id_" {
                return Ok(id_index());
            }
            let existed = !view_definitions
                && storage
                    .drop_index(&ctx.db_name, &coll, name)
                    .map_err(command_error)?;
            if !existed && !was_building(name) {
                return Ok(not_found(name));
            }
        }
        (None, Some(Bson::Document(key))) => {
            let same_key: Vec<&Document> = listed
                .iter()
                .filter(|idx| idx.get_document("key").map(|k| k == key).unwrap_or(false))
                .collect();
            // Several indexes can share a key when their collations differ;
            // a key then names none of them.
            if same_key.len() > 1 {
                let shown = |ix: &Document| {
                    let mut out = doc! { "v": 2i32 };
                    for (k, v) in ix {
                        if k != "v" && k != "ns" && !INDEX_CATALOG_ONLY.contains(&k.as_str()) {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                    argtypes::render_stage_value(&Bson::Document(out))
                };
                return Ok(CommandError::new(
                    181,
                    "AmbiguousIndexKeyPattern",
                    format!(
                        "{} indexes found for key: {}, identify by name instead. Conflicting \
                         indexes: {}, {}",
                        same_key.len(),
                        argtypes::render_stage_value(&Bson::Document(key.clone())),
                        shown(same_key[0]),
                        shown(same_key[1]),
                    ),
                )
                .into_reply());
            }
            let named = same_key
                .first()
                .and_then(|idx| idx.get_str("name").ok().map(str::to_string));
            match named {
                Some(name) if name == "_id_" => return Ok(id_index()),
                Some(name) => {
                    storage
                        .drop_index(&ctx.db_name, &coll, &name)
                        .map_err(command_error)?;
                }
                None if aborted.iter().any(|(_, k)| k == key) => {}
                None => {
                    return Ok(CommandError::new(
                        27,
                        "IndexNotFound",
                        format!(
                            "can't find index with key: {}",
                            argtypes::render_stage_value(&Bson::Document(key.clone()))
                        ),
                    )
                    .into_reply());
                }
            }
        }
        _ => {
            return Ok(CommandError::new(
                2,
                "BadValue",
                "dropIndexes requires an index name or '*'",
            )
            .into_reply())
        }
    }
    // A cursor whose plan reads a dropped index ends with it.
    if let Ok(cursors) = ctx.cursors() {
        let now: Vec<String> = storage
            .list_indexes(&ctx.db_name, &coll)
            .unwrap_or_default()
            .iter()
            .filter_map(|ix| ix.get_str("name").ok().map(str::to_string))
            .collect();
        let ns = format!("{}.{coll}", ctx.db_name);
        for gone in listed
            .iter()
            .filter_map(|ix| ix.get_str("name").ok())
            .filter(|name| !now.iter().any(|n| n == name))
        {
            cursors.kill_index(&ns, gone);
        }
    }
    reply.insert("ok", 1.0);
    Ok(reply)
}

pub fn drop_database(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    crate::stats_admin::drop_database_problem(doc)?;
    // mongod keeps `admin`: its users and roles are there (measured 8.2.11,
    // 2026-12-21). This server dropped it, users and all.
    if ctx.db_name == "admin" {
        return Err(CommandError::new(
            20,
            "IllegalOperation",
            "Dropping the 'admin' database is prohibited.",
        ));
    }
    // Dropping `config` drops `config.transactions`, which mongod refuses on
    // a session (RM-1076, measured 8.2.11 on a replica set; every driver
    // sends `dropDatabase` on one). Without a session is not measured.
    if ctx.db_name == "config" && doc.get_document("lsid").is_ok() {
        return Err(CommandError::new(
            40528,
            "Location40528",
            "Direct writes against config.transactions cannot be performed using a \
             transaction or on a session.",
        ));
    }
    let storage = ctx.storage()?;
    // Every cursor open on one of its collections ends with that collection.
    if let Ok(cursors) = ctx.cursors() {
        for coll in storage.list_collections(&ctx.db_name).unwrap_or_default() {
            cursors.kill_namespace(
                &format!("{}.{coll}", ctx.db_name),
                &dropped_reason(storage, &ctx.db_name, &coll),
            );
        }
    }
    // The bucket catalog forgets the database's time-series buckets, in one
    // clear so its state counters move as mongod's do.
    if let Some(catalog) = storage.open_buckets() {
        let uuids: Vec<Vec<u8>> = storage
            .list_collections(&ctx.db_name)
            .unwrap_or_default()
            .into_iter()
            .filter(|coll| coll.starts_with(crate::ts_buckets::BUCKETS_PREFIX))
            .filter_map(|coll| storage.collection_uuid(&ctx.db_name, &coll).ok())
            .collect();
        catalog.forget_database(&uuids);
    }
    let collections: Vec<String> = storage
        .list_collections(&ctx.db_name)
        .map_err(command_error)?
        .into_iter()
        .filter(|coll| !crate::views::is_view(storage, &ctx.db_name, coll))
        .collect();
    storage.drop_database(&ctx.db_name).map_err(command_error)?;
    for coll in &collections {
        crate::topstats::dropped(&ctx.db_name, coll);
    }
    // A replica-set member answers `{ok: 1}` alone (measured 8.2.11,
    // 2026-10-11, for an empty database, one with a collection and one with
    // a view). `dropped` is the standalone reply.
    if ctx.replica_set_name.is_some() {
        return Ok(doc! { "ok": 1.0 });
    }
    Ok(doc! { "dropped": ctx.db_name.clone(), "ok": 1.0 })
}

/// `renameCollection` as mongod's IDL parses it, before the command runs:
/// its fields and their types, on any database. A command refused here
/// never ran -- no `Slow query` line, no profile entry, not a connection's
/// first command (RM-386, measured 8.2.11).
pub(crate) fn rename_collection_parse(doc: &Document) -> Result<(), CommandError> {
    // The fields are PARSED first -- a wrong-typed `to` / `dropTarget` is
    // mongod's 14 / 40414 on any database (measured 8.2.11, 2026-10-07,
    // `arg_types_messages.py`) -- and only then is a non-`admin` database
    // refused (measured 2026-10-01).
    argtypes::require_required_string(doc, "to", "renameCollection.to")?;
    argtypes::require_bool_or_bindata(doc, "dropTarget", "renameCollection.dropTarget")?;
    if let Some(field) = argtypes::unknown_field(
        doc,
        &[
            "renameCollection",
            "to",
            "dropTarget",
            "stayTemp",
            "collectionUUID",
        ],
    ) {
        return Err(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'renameCollection.{field}' is an unknown field."),
        ));
    }
    // Its own argument is looked at last.
    argtypes::require_required_string(doc, "renameCollection", "renameCollection.renameCollection")
}

/// `renameCollection` — rename `renameCollection` (a full `db.coll` ns) to `to`.
pub fn rename_collection(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    rename_collection_parse(doc)?;
    // Only then is a non-`admin` database refused (measured 2026-10-01).
    if ctx.db_name != "admin" {
        return Err(CommandError::new(
            13,
            "Unauthorized",
            "renameCollection may only be run against the admin database.",
        ));
    }
    let src = match doc.get("renameCollection") {
        Some(Bson::String(s)) => s.clone(),
        _ => {
            return Err(CommandError::new(
                2,
                "BadValue",
                "renameCollection requires a string source namespace",
            ))
        }
    };
    let to = match doc.get("to") {
        Some(Bson::String(s)) => s.clone(),
        _ => {
            return Ok(CommandError::new(
                2,
                "BadValue",
                "renameCollection requires a string 'to' namespace",
            )
            .into_reply())
        }
    };
    let drop_target = matches!(
        doc.get("dropTarget"),
        Some(Bson::Boolean(true) | Bson::Binary(_))
    );
    if let Some(refused) = crate::ddl_checks::rename(&src, &to) {
        return Err(refused);
    }
    let (src_db, src_coll) = split_ns(&src);
    let (dst_db, dst_coll) = split_ns(&to);

    let storage = ctx.storage()?;
    if let Some(expected) = crate::collection_uuid::expected(doc) {
        if src_db != dst_db {
            return Err(CommandError::new(
                72,
                "InvalidOptions",
                "Cannot provide an expected collection UUID when renaming across databases",
            ));
        }
        crate::collection_uuid::check(storage, &src_db, &src_coll, expected)?;
    }
    // `dropTarget` may say which collection it expects to drop.
    if let Some(Bson::Binary(expected)) = doc.get("dropTarget") {
        crate::collection_uuid::check(storage, &dst_db, &dst_coll, &expected.bytes)?;
    }
    // A view is neither renamed nor renamed onto, and mongod presents a
    // time-series collection as one. Its namespace was checked first: mongod
    // refuses `<db>.system.views`, which this storage presents as a view, as
    // a write to it (20, measured 8.2.1, RM-482).
    let is_view = |db: &str, coll: &str| {
        storage
            .get_collection_options(db, coll)
            .is_ok_and(|o| o.contains_key("viewOn") || o.contains_key("timeseries"))
    };
    if is_view(&src_db, &src_coll) {
        return Ok(CommandError::new(
            166,
            "CommandNotSupportedOnView",
            format!("cannot rename view: {src}"),
        )
        .into_reply());
    }
    if is_view(&dst_db, &dst_coll) {
        return Ok(CommandError::new(
            48,
            "NamespaceExists",
            format!("a view already exists with that name: {to}"),
        )
        .into_reply());
    }
    // What the cursors open on either collection are told, worked out while
    // both still have their ids.
    let renamed = format!(
        "collection renamed from '{src}' to '{to}'. UUID {}",
        collection_uuid_text(storage, &src_db, &src_coll)
    );
    let replaced = dropped_reason(storage, &dst_db, &dst_coll);
    let (ok_, msg) = storage
        .rename_collection(&src_db, &src_coll, &dst_db, &dst_coll, drop_target)
        .map_err(command_error)?;
    if !ok_ {
        let m = msg.unwrap_or_else(|| "rename failed".to_string());
        // A missing source ("source namespace does not exist") is
        // NamespaceNotFound (26); an existing target ("target namespace exists")
        // is NamespaceExists (48). Check the source-missing phrasing first so a
        // bare "exist" substring doesn't misclassify "does not exist" as 48.
        let lower = m.to_lowercase();
        let (code, name) = if lower.contains("does not exist") || lower.contains("not found") {
            (26, "NamespaceNotFound")
        } else if lower.contains("exists") {
            (48, "NamespaceExists")
        } else {
            (26, "NamespaceNotFound")
        };
        // mongod's wording: no namespace after either, and a missing source
        // in the SAME database is named as a collection.
        let m = match (code, src_db == dst_db) {
            (48, _) => "target namespace exists".to_string(),
            (_, true) if m.to_lowercase().contains("source") => {
                format!("Source collection {src} does not exist")
            }
            (_, false) if m.to_lowercase().contains("source") => {
                "source namespace does not exist".to_string()
            }
            _ => m,
        };
        return Ok(CommandError::new(code, name, m).into_reply());
    }
    crate::explain::plan_cache::renamed(storage, (&src_db, &src_coll), (&dst_db, &dst_coll));
    crate::topstats::dropped(&src_db, &src_coll);
    if drop_target {
        crate::topstats::dropped(&dst_db, &dst_coll);
    }
    // A rename invalidates cursors open on the source (and the dropped target),
    // same as a drop — a later getMore then fails with CursorNotFound. Mirrors
    // commands.py::_rename_collection.
    if let Ok(cursors) = ctx.cursors() {
        cursors.kill_namespace(&src, &renamed);
        if drop_target {
            cursors.kill_namespace(&to, &replaced);
        }
    }
    Ok(doc! { "ok": 1.0 })
}

/// `serverStatus` — the sections this server has true numbers for, in
/// mongod's order (`crate::status` has the counting rules). A section of
/// mongod's whose numbers this server does not keep is absent rather than
/// reported as zeros.
pub fn server_status(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    // Real counts when the server supplied them; zeros off-server (unit tests).
    let conns = ctx.conn_stats.unwrap_or_default();
    // Defaults to persistent when there is no storage (unit-test contexts),
    // matching the Python server's fallback rather than erroring the command.
    let persistent = ctx.storage().map(|s| !s.in_memory()).unwrap_or(true);
    let status = ctx.top_stats.as_ref().map(|s| &s.status);
    let txns = ctx.transactions.as_ref().map(|t| t.counts());
    let mut metrics = Document::new();
    if let Some(status) = status {
        metrics.insert("apiVersions", status.runs.api_versions());
        metrics.insert("aggStageCounters", crate::operator_counters::stages());
        metrics.insert("changeStreams", status.runs.change_streams());
        metrics.insert("commands", status.commands());
    }
    if let Some(cursors) = ctx.cursors.as_ref() {
        metrics.insert("cursor", cursors.server_status());
    }
    if let Some(status) = status {
        metrics.insert("document", status.document());
        metrics.insert("getLastError", status.runs.get_last_error());
        metrics.insert("operation", status.operation());
        metrics.insert("operatorCounters", crate::operator_counters::operators());
        metrics.insert("query", status.query(ctx.storage.as_deref()));
    }
    metrics.insert("queryExecutor", crate::query_executor::document());
    // The query stats store's size and counters (RM-532).
    if let Some(params) = ctx.server_params.as_ref() {
        metrics.insert("queryStats", params.query_stats().server_status());
    }
    metrics.insert("timeseries", crate::run_counts::time_series_section());
    // The TTL monitor's counters. Drivers' and users' tests wait on `passes`
    // to know a sweep has happened instead of sleeping for one.
    if let Some((_, _, passes, deleted)) = ctx.storage().ok().and_then(|s| s.ttl_monitor()) {
        metrics.insert(
            "ttl",
            doc! {
                "deletedDocuments": deleted as i64,
                "invalidTTLIndexSkips": 0i64,
                "passes": passes as i64,
                "subPasses": passes as i64,
            },
        );
    }
    // The process's own numbers: its id, and how long since it first
    // answered a command. Each was a constant 0 before.
    let now = bson::DateTime::now();
    let up_millis =
        (now.timestamp_millis() - crate::handshake::process_started().timestamp_millis()).max(0);
    let host = match ctx.server_address.as_ref() {
        Some((host, port)) => format!("{host}:{port}"),
        None => "secantus".to_string(),
    };
    // Counted per command as mongod counts them; int64, as mongod sends them.
    let counted = ctx
        .top_stats
        .as_ref()
        .map(|s| s.opcounters())
        .unwrap_or_default();
    let opcounters: Document = crate::topstats::OPCOUNTERS
        .iter()
        .zip(counted)
        .map(|(name, n)| (name.to_string(), Bson::Int64(n)))
        .collect();
    let network = ctx
        .top_stats
        .as_ref()
        .map(|s| s.network())
        .unwrap_or_default();
    // mongod's order: the sections by name, then `mem` and `metrics`.
    let mut reply = doc! {
        "host": host,
        "version": crate::SERVER_VERSION,
        "process": "mongod",
        "pid": Bson::Int64(i64::from(std::process::id())),
        "uptime": (up_millis / 1000) as f64,
        "uptimeMillis": Bson::Int64(up_millis),
        "uptimeEstimate": Bson::Int64(up_millis / 1000),
        "localTime": now,
    };
    if let Some(status) = status {
        reply.insert("asserts", status.asserts());
    }
    // The batched deleteMany's counters (RM-803), as mongod's
    // `BatchedDeletesSSS` reports them, after `asserts`.
    if let Some([batches, docs, staged, millis, refetches]) =
        ctx.storage().ok().and_then(|s| s.batched_deletes())
    {
        // An int while it fits one.
        let number = |n: i64| i32::try_from(n).map_or(Bson::Int64(n), Bson::Int32);
        reply.insert(
            "batchedDeletes",
            doc! {
                "batches": number(batches),
                "docs": number(docs),
                "stagedSizeBytes": number(staged),
                "timeInBatchMillis": number(millis),
                "refetchesDueToYield": number(refetches),
            },
        );
    }
    // The time-series bucket catalog (RM-709), once a time-series
    // collection has been written to.
    if let Some(section) = ctx
        .storage()
        .ok()
        .and_then(|s| s.open_buckets())
        .and_then(|c| c.server_section())
    {
        reply.insert("bucketCatalog", section);
    }
    let mut index_stats = None;
    if section_wanted(doc, "catalogStats") || section_wanted(doc, "indexStats") {
        if let Ok(storage) = ctx.storage() {
            let member = ctx.replica_set_name.is_some();
            let (catalog, indexes) =
                crate::catalog_stats::sections(storage, member).map_err(command_error)?;
            reply.insert("catalogStats", catalog);
            index_stats = Some(indexes);
        }
    }
    // mongo-c-driver's `/Client/exhaust_cursor/{single,pool}` read
    // `connections.totalCreated` off serverStatus to check the connection
    // pool wasn't cleared. Omitting the section made those fail with
    // "'connections.totalCreated' field not found" — a serverStatus gap
    // that looked like an exhaust-cursor bug. Mirrors the Python server's
    // zeroed block; SecantusDB keeps no pool counters.
    // Int32, not Int64: libmongoc reads these with `bson_lookup_int32`,
    // which type-checks rather than coercing ("'connections.totalCreated'
    // is not a int32"). The Python server emits plain ints, which encode
    // as Int32, so it never hit this.
    let mut connections = doc! {
        "current": conns.current as i32,
        "available": conns.available as i32,
        "totalCreated": conns.total_created as i32,
        "rejected": conns.rejected as i32,
    };
    // The connections running a command, one that waits for the topology to
    // change included. Each has a thread of its own.
    if let Some(ops) = &ctx.ops {
        let running = ops.snapshot();
        let running = running.iter().filter(|op| op.connection_id != 0).count();
        let active = running as i32 + conns.awaiting_topology_changes as i32;
        connections.insert("active", active);
    }
    // The connection establishment rate limiter's counts (RM-355).
    if let Some(params) = ctx.server_params.as_ref() {
        params
            .establishment_limiter()
            .append_stats_connections(&mut connections);
    }
    if ctx.ops.is_some() {
        connections.insert("threaded", conns.current as i32);
        connections.insert("exhaustIsMaster", conns.exhaust_is_master);
        connections.insert("exhaustHello", conns.exhaust_hello);
        connections.insert("awaitingTopologyChanges", conns.awaiting_topology_changes);
        // None comes through a load balancer: this server takes no such client.
        connections.insert("loadBalanced", 0_i64);
    }
    reply.insert("connections", connections);
    if let Some(defaults) = crate::rwconcern::server_status(ctx) {
        reply.insert("defaultRWConcern", defaults);
    }
    if let Some(extra) = crate::procstats::extra_info() {
        reply.insert("extra_info", extra);
    }
    let fcv = crate::cluster_admin::current_fcv(ctx);
    if let Some((major, minor)) = fcv
        .split_once('.')
        .and_then(|(a, b)| Some((a.parse::<i32>().ok()?, b.parse::<i32>().ok()?)))
    {
        reply.insert(
            "featureCompatibilityVersion",
            doc! { "major": major, "minor": minor, "transitioning": 0_i32 },
        );
    }
    if let Some(status) = status {
        reply.insert("globalLock", global_lock(status, up_millis, ctx));
    }
    reply.insert("indexBuilds", crate::index_build_counts::section());
    if let Some(sorts) = ctx.storage().ok().and_then(|s| s.index_bulk_builder()) {
        reply.insert("indexBulkBuilder", sorts);
    }
    if let Some(indexes) = index_stats {
        reply.insert("indexStats", indexes);
    }
    // mongod's lock manager, counted from real acquisitions (RM-034):
    // per resource kind, per mode. Omitted entirely where no lock manager
    // is wired (unit-test contexts), as the other absent services are.
    if let Some(locks) = &ctx.locks {
        let mut section = Document::new();
        for report in locks.server_status_locks() {
            let mut d = Document::new();
            let mut acquire_count = Document::new();
            for (letter, n) in report.acquire_count {
                acquire_count.insert(letter, n as i64);
            }
            d.insert("acquireCount", acquire_count);
            if !report.acquire_wait_count.is_empty() {
                let mut wait_count = Document::new();
                for (letter, n) in report.acquire_wait_count {
                    wait_count.insert(letter, n as i64);
                }
                d.insert("acquireWaitCount", wait_count);
            }
            if !report.time_acquiring_micros.is_empty() {
                let mut time_micros = Document::new();
                for (letter, n) in report.time_acquiring_micros {
                    time_micros.insert(letter, n as i64);
                }
                d.insert("timeAcquiringMicros", time_micros);
            }
            section.insert(report.kind, d);
        }
        reply.insert("locks", section);
    }
    reply.insert(
        "logicalSessionRecordCache",
        logical_session_record_cache(ctx),
    );
    // What the server has read and written, counted off the sockets, and
    // what each compressor took in and gave out (`compression` follows
    // `numRequests`, as on mongod 8.2.11).
    let compression = ctx
        .top_stats
        .as_ref()
        .map(|s| s.compression())
        .unwrap_or_else(|| crate::topstats::TopStats::new().compression());
    reply.insert(
        "network",
        doc! {
            "bytesIn": Bson::Int64(network[1]),
            "bytesOut": Bson::Int64(network[2]),
            "physicalBytesIn": Bson::Int64(network[3]),
            "physicalBytesOut": Bson::Int64(network[4]),
            "numRequests": Bson::Int64(network[0]),
            "compression": compression,
        },
    );
    if let Some(status) = status {
        let buckets = latency_buckets(doc, ctx);
        reply.insert(
            "opLatencies",
            status.op_latencies(txns.map(|t| t.latency), buckets),
        );
    }
    // This node applies no other member's operations.
    let applied: Document = opcounters
        .keys()
        .map(|name| (name.clone(), Bson::Int64(0)))
        .collect();
    reply.insert("opcounters", opcounters);
    reply.insert("opcountersRepl", applied);
    reply.insert("profiler", crate::profiler::record::server_status());
    reply.insert(
        "querySettings",
        crate::query_settings::server_status_section(ctx),
    );
    reply.insert("queues", queues_section(ctx));
    if let Some(status) = status {
        reply.insert("readConcernCounters", status.read_concern_counters());
        reply.insert("readPreferenceCounters", status.runs.read_preferences());
    }
    if let Some(mut repl) = crate::handshake::member_fields(ctx, "isWritablePrimary") {
        repl.insert("rbid", 1_i32);
        reply.insert("repl", repl);
    }
    if let Some(status) = status {
        reply.insert("security", status.security());
    }
    // Storage-engine identity. Drivers gate real behaviour on this:
    // mongo-php-library's `skipIfTransactionsNotSupported` reads
    // `storageEngine.name` and throws "Could not determine server storage
    // engine" when the key is absent, turning ~27 transaction tests into
    // ERRORs instead of the clean skip the helper intends. Reporting
    // "wiredTiger" is honest — SecantusDB is WiredTiger-backed, the same
    // engine mongod uses. Kept byte-identical to the Python server's
    // `_storage_engine_section`.
    // The spill engine aggregation stages spill to, before `storageEngine`
    // as mongod 8.2 orders it (RM-614).
    if section_wanted(doc, "spillWiredTiger") {
        match ctx.storage().ok().and_then(|s| s.spill_engine_status()) {
            Some(Ok((storage_size, version, stats))) => {
                let mut section = doc! { "storageSize": Bson::Int64(storage_size) };
                section.extend(wired_tiger_section(&version, stats));
                reply.insert("spillWiredTiger", section);
            }
            Some(Err(e)) => return Err(crate::util::command_error(e)),
            None => {}
        }
    }
    reply.insert(
        "storageEngine",
        doc! {
            "name": "wiredTiger",
            "supportsCommittedReads": true,
            "supportsPendingDrops": true,
            "supportsSnapshotReadConcern": true,
            "readOnly": false,
            "persistent": persistent,
            "backupCursorOpen": false,
        },
    );
    if let Some(t) = txns {
        let (retried_commands, retried_statements) =
            status.map(|s| s.retried()).unwrap_or_default();
        reply.insert(
            "transactions",
            doc! {
                "retriedCommandsCount": Bson::Int64(retried_commands),
                "retriedStatementsCount": Bson::Int64(retried_statements),
                "transactionsCollectionWriteCount": crate::run_counts::transaction_rows(),
                "currentActive": Bson::Int64(t.current_active),
                "currentInactive": Bson::Int64(t.current_inactive),
                "currentOpen": Bson::Int64(t.current_active + t.current_inactive),
                "totalAborted": Bson::Int64(t.total_aborted),
                "totalCommitted": Bson::Int64(t.total_committed),
                "totalStarted": Bson::Int64(t.total_started),
            },
        );
    }
    let engine_statistics = if section_wanted(doc, "wiredTiger") {
        ctx.storage().ok().and_then(|s| s.engine_statistics())
    } else {
        None
    };
    // Statistics the engine cannot give (a store opened with
    // `statistics=(none)`) degrade the section, not the command: mongod
    // 8.2.11 answers `ok: 1` with this error triple in their place.
    match engine_statistics {
        Some(Ok((version, stats))) => {
            reply.insert("wiredTiger", wired_tiger_section(&version, stats));
        }
        Some(Err(e)) => {
            reply.insert("wiredTiger", statistics_error("statistics:", e));
        }
        None => {}
    }
    if let Some(mem) = crate::procstats::mem() {
        reply.insert("mem", mem);
    }
    reply.insert("metrics", metrics);
    // Categorical self-identification: real mongod never has this key.
    // Tooling (the conformance-gauge tripwire, ad-hoc smoke scripts)
    // checks it to prove it's talking to SecantusDB rather than an
    // accidental real MongoDB on the same address. The Python server
    // reports `server: "python"`.
    reply.insert(
        "secantus",
        doc! { "server": "rust", "version": env!("CARGO_PKG_VERSION") },
    );
    // A section asked for as `name: 0` (or `false`) is left out, as mongod
    // leaves it out; the process's own fields always stay.
    for (key, _) in doc.iter().skip(1) {
        if !section_wanted(doc, key) && reply.get_document(key).is_ok() && key != "secantus" {
            reply.remove(key);
        }
    }
    reply.insert("ok", 1.0);
    Ok(reply)
}

/// Whether `serverStatus` reports `section`: unless the command turns it off
/// with a false value, `null` included (mongod 8.2.11).
fn section_wanted(doc: &Document, section: &str) -> bool {
    doc.get(section).is_none_or(crate::util::true_value)
}

/// The histograms `serverStatus`'s `opLatencies` asks for: only a document
/// asks, its `histograms` and `slowBuckets` may be of any type, and
/// `slowBuckets` says nothing without `histograms` (mongod 8.2.11).
fn latency_buckets(doc: &Document, ctx: &CommandContext) -> crate::topstats::Buckets {
    use crate::topstats::Buckets;
    let Ok(options) = doc.get_document("opLatencies") else {
        return Buckets::Omitted;
    };
    let asked = |name| options.get(name).is_some_and(crate::util::true_value);
    if !asked("histograms") {
        Buckets::Omitted
    } else if asked("slowBuckets") {
        let slow_ms = ctx.slow_ops.as_ref().map(|s| s.slow_ms());
        Buckets::MergedFrom(slow_ms.unwrap_or(crate::slowop::DEFAULT_SLOW_MS))
    } else {
        Buckets::All
    }
}

/// `queues`: the admission control pools' tickets and queues, as mongod's
/// `AdmissionServerStatusSection` reports them -- execution control's
/// `execution`, `ingress` while ingress admission control is on, and the
/// connection establishment rate limiter's `ingressSessionEstablishment`,
/// which mongod reports whether or not the limiter is on (RM-355).
fn queues_section(ctx: &CommandContext) -> Document {
    let mut out = Document::new();
    // mongod's order: execution control's pools, then ingress's, then the
    // rate limiter's.
    if let Some(execution) = ctx.locks.as_ref().and_then(|l| l.execution()) {
        out.insert("execution", execution.server_status());
    }
    if let Some(params) = ctx.server_params.as_ref() {
        if let Some(ingress) = params.ingress_admission().server_status() {
            out.insert("ingress", ingress);
        }
        out.insert(
            "ingressSessionEstablishment",
            params.establishment_limiter().stats_queues(),
        );
    }
    out
}

/// `globalLock`: how long the server has run, the reads and writes running,
/// and the ones queued: waiting for an execution ticket as they take the
/// global lock, or holding one and waiting for a lock (RM-355).
fn global_lock(
    status: &crate::status::StatusCounters,
    up_millis: i64,
    ctx: &CommandContext,
) -> Document {
    let (readers, writers) = status.active_clients();
    let (queued_readers, queued_writers) = ctx
        .locks
        .as_ref()
        .map(|l| l.current_queue())
        .map(|(r, w)| (r as i32, w as i32))
        .unwrap_or((0, 0));
    doc! {
        "totalTime": Bson::Int64(up_millis.saturating_mul(1000)),
        "currentQueue": {
            "total": queued_readers + queued_writers,
            "readers": queued_readers,
            "writers": queued_writers,
        },
        "activeClients": {
            "total": (readers + writers) as i32,
            "readers": readers as i32,
            "writers": writers as i32,
        },
    }
}

/// `logicalSessionRecordCache`: the sessions in use since the last refresh
/// (what `$listLocalSessions` lists), what the cache's refresh and the
/// transaction reaper last did (`logical_sessions`), and the sessions
/// holding transaction or retryable-write state.
fn logical_session_record_cache(ctx: &CommandContext) -> Document {
    let catalog = ctx.transactions.as_ref().map_or(0, |t| t.session_count());
    match ctx.server_params.as_ref() {
        Some(p) => p
            .logical_sessions()
            .server_status(p.sessions().len(), catalog),
        None => doc! {
            "activeSessionsCount": 0_i32,
            "sessionCatalogSize": catalog as i32,
        },
    }
}

/// What mongod reports in place of the statistics `uri`'s cursor could not
/// give.
pub(crate) fn statistics_error(uri: &str, e: crate::storage::StorageError) -> Document {
    let errmsg = crate::util::command_error(e).errmsg;
    let reason = wired_tiger_reason(&errmsg);
    doc! {
        "error": "unable to retrieve statistics",
        "code": 43_i32,
        "reason": format!("unable to open cursor at URI {uri}. reason: {reason}"),
    }
}

/// WiredTiger's own words for a failure, out of this server's rendering
/// of it (`WtError { code: 22, message: "Invalid argument" }`).
fn wired_tiger_reason(errmsg: &str) -> &str {
    errmsg
        .split_once("message: \"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map_or(errmsg, |(message, _)| message)
}

/// `serverStatus.wiredTiger`, as mongod builds it from the same cursor.
fn wired_tiger_section(version: &str, stats: Vec<(String, i64)>) -> Document {
    let mut out = doc! { "uri": "statistics:", "version": version };
    append_statistics(&mut out, stats);
    out
}

/// Add a statistics cursor's entries to `out`, grouped by the category their
/// description begins with (`"cache: bytes currently in the cache"`), in the
/// engine's order: the connection's in `serverStatus`, a table's in
/// `collStats`.
pub(crate) fn append_statistics(out: &mut Document, stats: Vec<(String, i64)>) {
    for (description, value) in stats {
        let (category, name) = description
            .split_once(": ")
            .unwrap_or(("", description.as_str()));
        let value = i32::try_from(value).map_or(Bson::Int64(value), Bson::Int32);
        match out.get_mut(category) {
            Some(Bson::Document(group)) => {
                group.insert(name, value);
            }
            _ => {
                out.insert(category, doc! { name: value });
            }
        }
    }
}

/// `currentOp` — mongod's in-flight-operation introspection. SecantusDB runs
/// commands synchronously and keeps no per-op registry, so the only operation
/// "in progress" is the `currentOp` request itself. We emit one synthetic
/// `inprog` entry carrying this connection's driver `clientMetadata` (captured
/// from the handshake `client` doc), which is what the drivers' handshake-
/// metadata tests read back. A client filter (e.g. `command.currentOp` /
/// `$ownOps`) lists the caller's operations only.
pub fn current_op(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let client_metadata = ctx
        .conn_auth
        .as_ref()
        .and_then(|a| a.lock().ok())
        .and_then(|g| g.client_metadata.clone());

    // Every running operation, from the registry (RM-216); with none wired
    // in (an off-server context), this request alone.
    let ops: Vec<Document> = match &ctx.ops {
        Some(registry) => {
            let host = match &ctx.server_address {
                Some((h, p)) => format!("{h}:{p}"),
                None => "secantus".to_string(),
            };
            let all = doc.get("$all").is_some_and(crate::util::true_value);
            // `$ownOps` lists the caller's operations only.
            // Read as the privilege check reads it: a value the two read
            // differently would list everyone's to a user without `inprog`.
            let own = crate::ops::own_ops(doc);
            let caller = crate::session::authenticated(ctx);
            let mut rows: Vec<Document> = registry
                .snapshot()
                .iter()
                .filter(|op| !own || op.coauthorized_with(&caller))
                .filter(|op| all || op.active())
                .map(|op| op.describe(&host, ctx.storage().ok()))
                .collect();
            // `$all` lists a connection between its commands too; with
            // access control on, not beside `$ownOps` (measured 8.2.11,
            // 2026-12-20: `crate::ops::current_op_rows` has the detail).
            if all && !(own && ctx.require_auth) {
                let running = registry.snapshot();
                rows.extend(registry.idle_connection_rows(&host, &running));
            }
            // mongod 8.2.11 lists a session whose transaction is idle with or
            // without `$all`.
            if let Some(transactions) = &ctx.transactions {
                // With auth on, `$ownOps` lists only the caller's sessions.
                let owned_by = crate::ops::session_filter(own && ctx.require_auth, &caller);
                rows.extend(transactions.idle_session_rows(&host, owned_by));
            }
            rows
        }
        None => {
            let mut op = doc! {
                "type": "op",
                "host": "secantus",
                "desc": "conn",
                "connectionId": Bson::Int64(ctx.connection_id),
                "active": true,
                "op": "command",
                "ns": format!("{}.$cmd", ctx.db_name),
                "command": doc.clone(),
                "opid": Bson::Int64(ctx.connection_id),
                "secs_running": Bson::Int64(0),
                "microsecs_running": Bson::Int64(0),
            };
            if let Some(meta) = client_metadata {
                op.insert("clientMetadata", meta);
            }
            vec![op]
        }
    };

    // Every field that is not the command's own is a filter over the
    // operations (`{currentOp: 1, op: "query"}`).
    let filter: Document = doc
        .iter()
        .skip(1)
        .filter(|(key, _)| {
            !matches!(key.as_str(), "$all" | "$ownOps" | "$truncateOps")
                && !crate::params::is_generic_arg(key)
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let inprog: Vec<Bson> = ops
        .into_iter()
        .filter(|op| {
            filter.is_empty()
                || secantus_core::query::matches(
                    op,
                    &filter,
                    &secantus_core::vars::Vars::new(),
                    None,
                )
                .unwrap_or(false)
        })
        .map(Bson::Document)
        .collect();
    Ok(doc! { "inprog": inprog, "ok": 1.0 })
}

/// `validate` — a collection checked against its indexes.
///
/// The store reads every document and compares each index with the entries
/// its documents should have, both ways, and the `_id` index with the
/// documents (`Storage::check_collection`). `valid` is false, with the
/// counts in `errors`, when a document cannot be read, an entry is missing
/// or an entry belongs to no document. Until 2026-10-13 this answered
/// `valid: true` without looking and reported one key per document for
/// every index. `full` changes how mongod scans and not the verdict, so it is
/// taken and changes nothing here; nothing is repaired. `background` reads
/// the collection as the last checkpoint holds it, as mongod does
/// (`Storage::check_collection_at_checkpoint`).
pub fn validate(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let coll = match doc.get("validate") {
        Some(Bson::String(s)) => s.clone(),
        _ => {
            return Ok(
                CommandError::new(14, "TypeMismatch", "validate requires a collection name")
                    .into_reply(),
            )
        }
    };
    // An option is on for any value but null, false and zero (a string too).
    let on = |option: &str| match doc.get(option) {
        None | Some(Bson::Null) | Some(Bson::Boolean(false)) => false,
        Some(v @ (Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_))) => crate::util::truthy(v),
        Some(_) => true,
    };
    // The options are checked before the namespace, in mongod's order
    // (measured 8.2.11, standalone and a one-member replica set).
    if on("metadata")
        && ["full", "repair", "background", "checkBSONConformance"]
            .iter()
            .any(|other| on(other))
    {
        return Err(CommandError::new(
            72,
            "InvalidOptions",
            "Running the validate command with { metadata: true } is not supported with any \
             other options",
        ));
    }
    let background = on("background");
    for other in ["full", "repair"] {
        if background && on(other) {
            return Err(CommandError::new(
                72,
                "InvalidOptions",
                format!(
                    "Running the validate command with both {{ background: true }} and \
                     {{ {other}: true }} is not supported."
                ),
            ));
        }
    }
    if on("repair") && ctx.replica_set_name.is_some() {
        return Err(CommandError::new(
            72,
            "InvalidOptions",
            "Running the validate command with { repair: true } can only be performed in \
             standalone mode.",
        ));
    }
    // A background validation reads the last checkpoint, which mongod keeps
    // a timestamp for only as a replica-set member.
    if background && ctx.replica_set_name.is_none() {
        return Err(CommandError::new(
            115,
            "CommandNotSupported",
            "Running the validate command with { background: true } is not supported in \
             standalone mode",
        ));
    }
    // mongod refuses it on a namespace it does not replicate -- anything in
    // `local`, there or not, and `system.profile` -- before it looks for the
    // collection (measured 8.2.11, RM-10033).
    if background && (ctx.db_name == "local" || coll == "system.profile") {
        return Err(CommandError::new(
            115,
            "CommandNotSupported",
            "Running the validate command with { background: true } is not supported on \
             unreplicated collections",
        ));
    }
    // A metadata validation checks the catalog only: mongod reads no record
    // and no index entry (RM-10034).
    let metadata = on("metadata");
    let storage = ctx.storage()?;
    // The oplog has no catalog entry here (the storage serves it as a capped
    // view of its own table), yet it is listed, and mongod validates it as a
    // collection with no index; under `full` it says it skipped WiredTiger's
    // verification of the table, as it does for any oplog (8.2.11,
    // RM-10032).
    if ctx.db_name == "local"
        && coll == "oplog.rs"
        && crate::stats_admin::has_stats(storage, "local", "oplog.rs")
    {
        let warnings: Vec<Bson> = if on("full") {
            vec![Bson::String(
                "Skipping verification of the WiredTiger table for the oplog.".to_string(),
            )]
        } else {
            Vec::new()
        };
        let mut reply = doc! {
            "valid": true,
            "repaired": false,
            "repairMode": "None",
            "ns": "local.oplog.rs",
            "uuid": Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Uuid,
                bytes: crate::serverinfo::oplog_uuid(storage),
            }),
            "warnings": warnings,
            "errors": Bson::Array(vec![]),
            "extraIndexEntries": Bson::Array(vec![]),
            "missingIndexEntries": Bson::Array(vec![]),
        };
        if !metadata {
            let records = storage
                .count_matching("local", "oplog.rs", &Document::new())
                .map_err(command_error)? as i64;
            reply.extend(doc! {
                "nInvalidDocuments": 0_i32,
                "nNonCompliantDocuments": 0_i32,
                "nrecords": int_bson(records),
            });
        }
        reply.extend(doc! {
            "corruptRecords": Bson::Array(vec![]),
            "nIndexes": 0_i32,
            "keysPerIndex": Document::new(),
            "indexDetails": Document::new(),
            "ok": 1.0,
        });
        return Ok(reply);
    }
    // A background validation reads the collection as the last checkpoint
    // holds it (`Storage::check_collection_at_checkpoint`): one created
    // since does not exist to it, and one written since is checked as it
    // was. A store with no checkpoints (one held in memory) cannot.
    let checkpointed = if background {
        match storage
            .check_collection_at_checkpoint(&ctx.db_name, &coll)
            .map_err(command_error)?
        {
            Some(found) => Some(found),
            None => {
                return Err(CommandError::new(
                    115,
                    "CommandNotSupported",
                    "Running the validate command with { background: true } is not supported \
                     by a store that keeps no checkpoints",
                ))
            }
        }
    } else {
        None
    };
    // `system.views` is what mongod keeps its view definitions in. Here they
    // are in the catalog, and it is validated as `find` and `listCollections`
    // show it: one record a definition, under its `_id` index.
    let exists = match &checkpointed {
        Some(found) => found.is_some(),
        None => storage
            .collection_exists(&ctx.db_name, &coll)
            .map_err(command_error)?,
    };
    let view_definitions = if coll == "system.views" && !exists {
        Some(crate::ts_buckets::view_definitions(storage, &ctx.db_name)?)
            .filter(|definitions| !definitions.is_empty())
    } else {
        None
    };
    if !exists && view_definitions.is_none() {
        return Ok(CommandError::new(
            26,
            "NamespaceNotFound",
            format!(
                "Collection '{}.{}' does not exist to validate.",
                ctx.db_name, coll
            ),
        )
        .into_reply());
    }
    let checkpointed = checkpointed.flatten();
    if let Some(definitions) = view_definitions {
        let n = int_bson(definitions.len() as i64);
        return Ok(doc! {
            "valid": true,
            "repaired": false,
            "repairMode": "None",
            "ns": format!("{}.system.views", ctx.db_name),
            "uuid": crate::ts_buckets::derived_uuid(ctx.db_name.as_bytes(), 2),
            "warnings": Bson::Array(vec![]),
            "errors": Bson::Array(vec![]),
            "extraIndexEntries": Bson::Array(vec![]),
            "missingIndexEntries": Bson::Array(vec![]),
            "nInvalidDocuments": 0_i32,
            "nNonCompliantDocuments": 0_i32,
            "nrecords": n.clone(),
            "corruptRecords": Bson::Array(vec![]),
            "nIndexes": 1_i32,
            "keysPerIndex": {"_id_": n},
            "indexDetails": {
                "_id_": {"valid": true, "spec": {"v": 2, "key": {"_id": 1}, "name": "_id_"}},
            },
            "ok": 1.0,
        });
    }
    // A time-series collection is validated as its buckets: mongod counts
    // them, names their namespace and shows each index as it lies on them.
    let options = match &checkpointed {
        Some(found) => found.get_document("options").cloned().unwrap_or_default(),
        None => storage
            .get_collection_options(&ctx.db_name, &coll)
            .map_err(command_error)?,
    };
    let layout = crate::ts_buckets::Layout::of(&options);
    let nrecords = match (&layout, &checkpointed) {
        _ if metadata => 0,
        // The stored buckets, read live, background or not
        // (`tasks/backlog-rust-mongodb.md`, RM-033).
        (Some(_), _) => {
            crate::ts_buckets::of_collection(storage, &ctx.db_name, &coll)?.len() as i64
        }
        (None, Some(found)) => found.get_i64("records").unwrap_or(0),
        (None, None) => storage
            .count_matching(&ctx.db_name, &coll, &Document::new())
            .map_err(command_error)? as i64,
    };
    // The check itself: every document read, and each index compared with
    // the entries its documents should have. A store that cannot check
    // itself (a test double) reports what it is told.
    let check = match &checkpointed {
        _ if metadata => None,
        Some(found) => Some(found.clone()),
        None => storage
            .check_collection(&ctx.db_name, &coll)
            .map_err(command_error)?,
    };
    let checked: std::collections::HashMap<String, Document> = check
        .as_ref()
        .and_then(|c| c.get_array("indexes").ok())
        .into_iter()
        .flatten()
        .filter_map(Bson::as_document)
        .filter_map(|ix| Some((ix.get_str("name").ok()?.to_string(), ix.clone())))
        .collect();
    let count = |ix: &Document, field: &str| ix.get_i64(field).unwrap_or(0);
    let undecodable = check.as_ref().map_or(0, |c| count(c, "undecodable"));
    let missing: i64 = checked.values().map(|ix| count(ix, "missing")).sum();
    let extra: i64 = checked.values().map(|ix| count(ix, "extra")).sum();
    let mut errors: Vec<Bson> = Vec::new();
    if undecodable > 0 {
        // mongod's wording (measured 8.2.11, RM-802): it counts them in
        // `nInvalidDocuments` and names the records in `corruptRecords`.
        errors.push(Bson::String(
            "Detected one or more invalid documents. See logs.".to_string(),
        ));
    }
    if missing > 0 {
        errors.push(Bson::String(format!(
            "Detected {missing} missing index entries."
        )));
    }
    if extra > 0 {
        errors.push(Bson::String(format!(
            "Detected {extra} extra index entries."
        )));
    }
    let mut broken: Vec<&String> = checked
        .iter()
        .filter(|(_, ix)| ix.contains_key("duplicate"))
        .map(|(name, _)| name)
        .collect();
    broken.sort();
    for name in broken {
        errors.push(Bson::String(format!("Found errors in {name}")));
    }
    let indexes = match &checkpointed {
        // The indexes the checkpoint holds: one built since is not there.
        Some(found) => {
            let mut listed = Vec::new();
            if coll != "system.profile" {
                listed.push(doc! { "v": 2, "key": {"_id": 1}, "name": "_id_" });
            }
            listed.extend(
                found
                    .get_array("listed")
                    .into_iter()
                    .flatten()
                    .filter_map(Bson::as_document)
                    .cloned(),
            );
            listed
        }
        None => storage
            .list_indexes(&ctx.db_name, &coll)
            .map_err(command_error)?,
    };
    let mut keys_per_index = Document::new();
    let mut index_details = Document::new();
    let mut n_indexes = 0i32;
    for ix in &indexes {
        let Ok(name) = ix.get_str("name") else {
            continue;
        };
        if layout.is_some() && name == "_id_" {
            continue;
        }
        let mut spec = doc! { "v": 2 };
        if let Ok(key) = ix.get_document("key") {
            spec.insert(
                "key",
                match &layout {
                    Some(l) => crate::ts_buckets::bucket_key(key, l),
                    None => key.clone(),
                },
            );
        }
        spec.insert("name", name);
        for (option, value) in ix {
            if !matches!(option.as_str(), "v" | "key" | "name" | "ns")
                && !INDEX_CATALOG_ONLY.contains(&option.as_str())
            {
                spec.insert(option.clone(), value.clone());
            }
        }
        if let Some(l) = &layout {
            spec = crate::ts_bucket_ns::listed_on_buckets(ix.clone(), l);
        }
        spec = held_spec(spec);
        // The keys mongod holds for these documents (an array gives one
        // per element), and whether the index holds what it should. A
        // time-series collection's are shown as they lie on its buckets.
        let found = checked.get(name);
        let keys = match (found, &layout) {
            _ if metadata => 0,
            (Some(ix), None) => count(ix, "keys"),
            _ => nrecords,
        };
        let sound = found.is_none_or(|ix| count(ix, "missing") == 0 && count(ix, "extra") == 0);
        keys_per_index.insert(name, int_bson(keys));
        // mongod shows no spec when it read only the catalog.
        let spec = if metadata { Document::new() } else { spec };
        let mut detail = doc! { "valid": sound, "spec": spec };
        if let Some(why) = found.and_then(|ix| ix.get_str("duplicate").ok()) {
            detail.insert("valid", false);
            detail.insert("errors", vec![Bson::String(why.to_string())]);
        }
        index_details.insert(name, detail);
        n_indexes += 1;
    }
    let ns = match &layout {
        Some(_) => format!(
            "{}.{}{coll}",
            ctx.db_name,
            crate::ts_buckets::BUCKETS_PREFIX
        ),
        None => format!("{}.{}", ctx.db_name, coll),
    };
    // mongod's field order (measured 8.2.11).
    let mut reply = doc! {
        "valid": errors.is_empty(),
        "repaired": false,
        "repairMode": "None",
    };
    // A background validation names the time it read at: the last
    // operation the checkpoint holds.
    if let Some(Bson::Timestamp(ts)) = checkpointed.as_ref().and_then(|c| c.get("readTimestamp")) {
        reply.insert("readTimestamp", *ts);
    }
    reply.insert("ns", ns);
    // In the background, the checkpoint's own (a collection dropped and made
    // again since has a new one, and one dropped since has none live).
    // A time-series collection validates its bucket collection, and names
    // that collection's UUID.
    let uuid = match (&checkpointed, options.get("uuid"), &layout) {
        (_, _, Some(_)) => storage
            .collection_uuid(&ctx.db_name, &crate::ts_store::buckets_ns(&coll))
            .ok(),
        (Some(_), Some(Bson::Binary(b)), None) => Some(b.bytes.clone()),
        (Some(_), _, None) => None,
        (None, _, None) => storage.collection_uuid(&ctx.db_name, &coll).ok(),
    };
    if let Some(uuid) = uuid {
        if uuid.len() == 16 {
            reply.insert(
                "uuid",
                Bson::Binary(bson::Binary {
                    subtype: bson::spec::BinarySubtype::Uuid,
                    bytes: uuid,
                }),
            );
        }
    }
    reply.extend(doc! {
        "warnings": Bson::Array(vec![]),
        "errors": errors,
        "extraIndexEntries": Bson::Array(vec![]),
        "missingIndexEntries": Bson::Array(vec![]),
    });
    if !metadata {
        reply.extend(doc! {
            "nInvalidDocuments": int_bson(undecodable),
            "nNonCompliantDocuments": 0_i32,
            "nrecords": int_bson(nrecords),
        });
    }
    reply.extend(doc! {
        "corruptRecords": check
            .as_ref()
            .and_then(|c| c.get_array("corrupt").ok())
            .cloned()
            .unwrap_or_default(),
        "nIndexes": n_indexes,
        "keysPerIndex": keys_per_index,
        "indexDetails": index_details,
        "ok": 1.0,
    });
    Ok(reply)
}

/// `profile` -- read or change the database's profiling settings
/// ([`crate::profiler`]). The reply carries the settings as they were:
/// `was` (the level), the server-wide `slowms` and `sampleRate`, the
/// `filter` when one was set, and mongod's `note` whenever a filter was set
/// or is being given.
///
/// mongod's reading of the arguments (8.2.11): the level is any number,
/// truncated; one outside 0..=2 leaves the level alone but still applies
/// `slowms`, `sampleRate` and `filter`. `slowms` is any number, truncated and
/// not range-checked; `sampleRate` is a number from 0 to 1; `filter` is a
/// document or the string "unset" (null is refused). Setting level 1 or 2
/// creates `system.profile` at once.
pub fn profile(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let db = ctx.db_name.clone();
    let profiler = ctx.profiler.get_or_insert_with(Default::default).clone();
    let slow_ops = ctx.slow_ops.get_or_insert_with(Default::default).clone();
    let prev = profiler.settings(&db);
    let number = |field: &str| -> Result<Option<f64>, CommandError> {
        match doc.get(field) {
            None => Ok(None),
            Some(Bson::Null) if field != "profile" => Ok(None),
            Some(Bson::Int32(n)) => Ok(Some(f64::from(*n))),
            Some(Bson::Int64(n)) => Ok(Some(*n as f64)),
            Some(Bson::Double(d)) => Ok(Some(*d)),
            Some(v @ Bson::Decimal128(_)) => Ok(v.to_string().parse::<f64>().ok()),
            Some(Bson::Null) => Err(CommandError::new(
                40414,
                "IDLFailedToParse",
                "BSON field 'profile.profile' is missing but a required field",
            )),
            Some(v) => Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "BSON field 'profile.{field}' is the wrong type '{}', expected types \
                     '[decimal, double, int, long]'",
                    secantus_core::query::bson_type_name(v)
                ),
            )),
        }
    };
    let level = number("profile")?.map_or(-1, |n| n.trunc() as i64);
    let slowms = number("slowms")?.map(|n| n.trunc() as i32);
    let rate = number("sampleRate")?;
    if rate.is_some_and(|r| !(0.0..=1.0).contains(&r)) {
        return Err(CommandError::new(
            2,
            "BadValue",
            "'sampleRate' must be between 0.0 and 1.0 inclusive",
        ));
    }
    let filter = match doc.get("filter") {
        None => None,
        Some(Bson::String(word)) if word == "unset" => Some(None),
        Some(Bson::Document(f)) => Some(Some(std::sync::Arc::new(
            crate::profiler::filter::ProfileFilter::parse(f)?,
        ))),
        Some(_) => {
            return Err(CommandError::new(
                2,
                "BadValue",
                "Expected an object, or the string 'unset'.",
            ));
        }
    };
    let mut was = doc! {
        "was": prev.level,
        "slowms": slow_ops.slow_ms(),
        "sampleRate": slow_ops.sample_rate(),
    };
    if let Some(f) = &prev.filter {
        was.insert("filter", f.serialized().clone());
    }
    if prev.filter.is_some() || filter.is_some() {
        was.insert(
            "note",
            "When a filter expression is set, slowms and sampleRate are not used for \
             profiling and slow-query log lines.",
        );
    }
    was.insert("ok", 1.0);
    let level = (0..=2).contains(&level).then_some(level as i32);
    if slowms.is_some() || rate.is_some() {
        slow_ops.set(
            slowms.unwrap_or_else(|| slow_ops.slow_ms()),
            rate.unwrap_or_else(|| slow_ops.sample_rate()),
        );
    }
    if level.is_some() || filter.is_some() {
        profiler.set(&db, level, filter);
    }
    if level.is_some_and(|l| l > 0) {
        let storage = ctx.storage()?;
        // Not replicated: no entry, and untimestamped (RM-746).
        let _unreplicated = storage.unreplicated();
        if !storage
            .collection_exists(&db, crate::profiler::PROFILE_COLLECTION)
            .map_err(command_error)?
        {
            storage
                .create_collection_with_options(
                    &db,
                    crate::profiler::PROFILE_COLLECTION,
                    &doc! {
                        "capped": true,
                        "size": crate::profiler::PROFILE_COLLECTION_BYTES,
                    },
                )
                .map_err(command_error)?;
        }
    }
    Ok(was)
}

/// Options mongod's index-spec IDL accepts, plus the legacy / deprecated forms
/// drivers still emit. Anything outside this set is an unknown field.
/// Mirrors `commands._INDEX_SPEC_KNOWN_OPTIONS` — keep the two in step.
const INDEX_SPEC_KNOWN_OPTIONS: &[&str] = &[
    "originalSpec",
    // Geometric / vector indexes.
    "2dsphereIndexVersion",
    "coarsestIndexedLevel",
    "finestIndexedLevel",
    "bits",
    "min",
    "max",
    // Wildcard.
    "wildcardProjection",
    // Standard knobs.
    "unique",
    "sparse",
    "hidden",
    "background",
    "expireAfterSeconds",
    "partialFilterExpression",
    "collation",
    "storageEngine",
    // Text — accepted on the wire even though text indexes are unsupported
    // (storage rejects them with CreateIndexUnsupported).
    "prepareUnique",
    "weights",
    "default_language",
    "language_override",
    "textIndexVersion",
    // Index format version + namespace (legacy drivers).
    "v",
    "ns",
    // Haystack (deprecated).
    "bucketSize",
    // Removed in MongoDB 3.0; modern mongod accepts and silently ignores it,
    // so a unique index over duplicate data still fails on the duplicate
    // rather than on an unknown-field error.
    "dropDups",
];

/// Top-level options the `create` command accepts, plus the wire-envelope
/// fields a driver may attach. Mirrors `commands._CREATE_KNOWN_OPTIONS`.
pub(crate) const CREATE_KNOWN_OPTIONS: &[&str] = &[
    "create",
    "capped",
    "size",
    "max",
    "validator",
    "validationAction",
    "validationLevel",
    "viewOn",
    "pipeline",
    "collation",
    "expireAfterSeconds",
    "timeseries",
    "clusteredIndex",
    "changeStreamPreAndPostImages",
    "storageEngine",
    "indexOptionDefaults",
    "writeConcern",
    "comment",
    "maxTimeMS",
    // mongorestore sends the source collection's full `_id_` spec.
    "idIndex",
    // Refused by name (`ddl_checks::create`), not as unknown fields.
    "encryptedFields",
    "recordIdsReplicated",
    "temp",
    // Legacy / deprecated but tolerated.
    "autoIndexId",
    "flags",
    // Non-`$`-prefixed envelope fields ( `$`-prefixed keys are accepted
    // unconditionally by the caller).
    "lsid",
    "txnNumber",
    "autocommit",
    "startTransaction",
    "readConcern",
    "apiVersion",
    "apiStrict",
    "apiDeprecationErrors",
];

/// The first field of `doc` outside `known`, ignoring `$`-prefixed envelope
/// keys. mongod surfaces an unknown field as `Location40415` (IDLUnknownField)
/// rather than ignoring it, and driver suites rely on that: mongo-ruby-driver's
/// "a failed operation using a session" shared specs provoke it deliberately by
/// passing `invalid: true` and asserting an `OperationFailure`.
fn first_unknown_field(doc: &Document, known: &[&str]) -> Option<String> {
    doc.keys()
        .find(|k| {
            !k.starts_with('$')
                && !known.contains(&k.as_str())
                && !crate::generic::GENERIC.contains(&k.as_str())
        })
        .cloned()
}

/// Split a `db.coll` namespace into `(db, coll)`.
fn split_ns(ns: &str) -> (String, String) {
    match ns.split_once('.') {
        Some((d, c)) => (d.to_string(), c.to_string()),
        None => (String::new(), ns.to_string()),
    }
}

/// `createSearchIndexes` / `updateSearchIndex` / `dropSearchIndex` — Atlas Search
/// index management, an Atlas-only feature.
///
/// A real non-Atlas mongod *registers* these commands and fails them at
/// execution with a message naming Atlas; the driver index-management spec
/// tests assert only that the error mentions Atlas. Leaving them unregistered
/// returns `CommandNotFound` (59) instead, which is what
/// mongo-c-driver's `/index-management/{update,drop}SearchIndex` caught. The
/// message is shared with the `$listSearchIndexes` stage so the two stay in
/// lockstep. Mirrors `commands._search_index_not_supported`.
/// mongod 8.2.11 refuses each, `listSearchIndexes` too, with 31082
/// (SearchNotEnabled) when it has no `mongot` (RM-605).
/// The field a search index command cannot do without.
pub(crate) fn search_index_parse(doc: &Document, command: &str) -> Result<(), CommandError> {
    let required = match command {
        "createSearchIndexes" => "indexes",
        _ => "definition",
    };
    match doc.get(required) {
        None | Some(Bson::Null) => Err(CommandError::new(
            40414,
            "IDLFailedToParse",
            format!("BSON field '{command}.{required}' is missing but a required field"),
        )),
        Some(_) => Ok(()),
    }
}

pub fn search_index_not_supported(_doc: &Document, _ctx: &mut CommandContext) -> HandlerResult {
    Ok(crate::aggregate::search_not_enabled(crate::aggregate::SEARCH_INDEX_ATLAS_MSG).into_reply())
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    use bson::doc;

    fn ctx() -> CommandContext {
        let mut c = CommandContext::new(1);
        c.db_name = "testdb".to_string();
        c
    }

    fn err_of(reply: &Document) -> (i32, String, String) {
        (
            reply.get_i32("code").unwrap_or_default(),
            reply.get_str("codeName").unwrap_or_default().to_string(),
            reply.get_str("errmsg").unwrap_or_default().to_string(),
        )
    }

    /// mongo-c-driver's `/index-management/{update,drop}SearchIndex` assert the
    /// error names Atlas. Leaving the commands unregistered returned
    /// `CommandNotFound` (59) instead.
    #[test]
    fn search_index_commands_report_atlas_not_command_not_found() {
        for name in [
            "createSearchIndexes",
            "updateSearchIndex",
            "dropSearchIndex",
            "listSearchIndexes",
        ] {
            assert!(
                crate::lookup_for_test(name).is_some(),
                "{name} must be registered, not CommandNotFound"
            );
        }
        let reply = search_index_not_supported(&doc! {"dropSearchIndex": "c"}, &mut ctx()).unwrap();
        let (code, name, msg) = err_of(&reply);
        assert_eq!((code, name.as_str()), (31082, "SearchNotEnabled"));
        assert!(
            msg.contains("Atlas"),
            "the driver specs assert on 'Atlas': {msg}"
        );
    }

    /// mongo-ruby-driver's "a failed operation using a session" shared specs
    /// pass `invalid: true` and assert an `OperationFailure`; silently
    /// accepting the unknown field made them fail.
    #[test]
    fn create_rejects_an_unknown_top_level_option() {
        // Refused as the command parses (RM-602), so an error, not a reply.
        let e = create(&doc! {"create": "c", "invalid": true}, &mut ctx()).unwrap_err();
        assert_eq!((e.code, e.code_name.as_str()), (40415, "IDLUnknownField"));
        assert!(e.errmsg.contains("create.invalid"), "{}", e.errmsg);
    }

    #[test]
    fn create_still_accepts_every_known_option_and_the_wire_envelope() {
        // A `$`-prefixed envelope key and the non-`$` ones must pass through.
        let d = doc! {
            "create": "c", "capped": true, "size": 4096_i64, "max": 512_i64,
            "lsid": {"id": "x"}, "$db": "testdb", "writeConcern": {"w": 1},
        };
        assert!(
            first_unknown_field(&d, CREATE_KNOWN_OPTIONS).is_none(),
            "known options must not trip the unknown-field check"
        );
    }

    /// End to end through `createIndexes`, which is what the Ruby spec drives:
    /// `view.create_one({random: 1}, invalid: true)`.
    #[test]
    fn create_indexes_rejects_an_unknown_spec_option() {
        let mut c = ctx();
        c = c.with_storage(std::sync::Arc::new(FakeStorage));
        let reply = create_indexes(
            &doc! {
                "createIndexes": "specs",
                "indexes": [{"key": {"random": 1}, "name": "random_1", "invalid": true}],
            },
            &mut c,
        )
        .unwrap();
        let (code, name, msg) = err_of(&reply);
        // mongod 8.2.11 answers 197 (this asserted 40415 until 2026-10-10).
        assert_eq!(
            (code, name.as_str()),
            (197, "InvalidIndexSpecificationOption")
        );
        assert!(msg.contains("invalid"), "{msg}");
    }

    #[test]
    fn create_indexes_accepts_a_valid_spec() {
        let mut c = ctx();
        c = c.with_storage(std::sync::Arc::new(FakeStorage));
        let reply = create_indexes(
            &doc! {
                "createIndexes": "specs",
                "indexes": [{"key": {"a": 1}, "name": "a_1", "unique": true}],
            },
            &mut c,
        )
        .unwrap();
        assert_eq!(reply.get_f64("ok").unwrap_or(0.0), 1.0, "{reply:?}");
    }

    /// mongo-php-library's `skipIfTransactionsNotSupported` reads
    /// `storageEngine.name`, and throws "Could not determine server storage
    /// engine" when it is absent — erroring ~27 transaction tests rather than
    /// skipping them. Must stay byte-identical to the Python server's
    /// `_storage_engine_section`.
    #[test]
    fn server_status_reports_wiredtiger_storage_engine() {
        let mut c = ctx();
        c = c.with_cursors(std::sync::Arc::new(crate::CursorRegistry::new()));
        let reply = server_status(&doc! {"serverStatus": 1}, &mut c).unwrap();
        let engine = reply.get_document("storageEngine").expect("storageEngine");
        assert_eq!(engine.get_str("name").unwrap(), "wiredTiger");
        assert!(engine.get_bool("supportsCommittedReads").unwrap());
        assert!(engine.get_bool("supportsSnapshotReadConcern").unwrap());
        assert!(!engine.get_bool("readOnly").unwrap());
        // No storage attached (unit context) falls back to persistent, matching
        // the Python server rather than failing the command.
        assert!(engine.get_bool("persistent").unwrap());
    }

    /// mongo-c-driver's `/Client/exhaust_cursor/{single,pool}` read
    /// `connections.totalCreated` to check the pool wasn't cleared. Its absence
    /// failed them with "field not found", which read as an exhaust-cursor bug.
    #[test]
    fn server_status_carries_the_sections_drivers_read() {
        let mut c = ctx();
        c = c.with_cursors(std::sync::Arc::new(crate::CursorRegistry::new()));
        let reply = server_status(&doc! {"serverStatus": 1}, &mut c).unwrap();
        let conns = reply.get_document("connections").expect("connections");
        // Int32 specifically — libmongoc type-checks with bson_lookup_int32
        // rather than coercing, so an Int64 zero fails just as hard as a
        // missing field.
        for f in ["totalCreated", "current", "available"] {
            assert!(
                matches!(conns.get(f), Some(bson::Bson::Int32(_))),
                "connections.{f} must be Int32: {conns:?}"
            );
        }

        // With real counters attached, the reported values are those — not
        // zeros. The exhaust tests read `totalCreated` before and after opening
        // a cursor and require it to have risen, so a constant is not enough.
        let mut c2 = ctx();
        c2 = c2
            .with_cursors(std::sync::Arc::new(crate::CursorRegistry::new()))
            .with_conn_stats(crate::ConnStats {
                current: 3,
                available: 97,
                total_created: 7,
                rejected: 2,
                ..Default::default()
            });
        let reply2 = server_status(&doc! {"serverStatus": 1}, &mut c2).unwrap();
        let conns2 = reply2.get_document("connections").unwrap();
        assert_eq!(conns2.get_i32("totalCreated").unwrap(), 7);
        assert_eq!(conns2.get_i32("current").unwrap(), 3);
        assert_eq!(conns2.get_i32("available").unwrap(), 97);
        assert_eq!(conns2.get_i32("rejected").unwrap(), 2);
        assert!(reply.get_document("opcounters").is_ok());
        assert!(reply.get_document("network").is_ok());
    }

    /// mongo-ruby-driver's `Collection#indexes when a session is provided` uses
    /// `batch_size: -100` as its deliberately-failing operation.
    #[test]
    fn list_indexes_rejects_a_negative_batch_size() {
        let mut c = ctx();
        c = c
            .with_storage(std::sync::Arc::new(FakeStorage))
            .with_cursors(std::sync::Arc::new(crate::CursorRegistry::new()));
        let err = list_indexes(
            &doc! {"listIndexes": "specs", "cursor": {"batchSize": -100_i32}},
            &mut c,
        )
        .unwrap_err();
        assert_eq!((err.code, err.code_name.as_str()), (2, "BadValue"));
        assert_eq!(
            err.errmsg,
            "BSON field 'batchSize' value must be >= 0, actual value '-100'"
        );
    }

    #[test]
    fn list_indexes_still_accepts_a_zero_or_positive_batch_size() {
        for bs in [0_i32, 2_i32] {
            let mut c = ctx();
            c = c
                .with_storage(std::sync::Arc::new(FakeStorage))
                .with_cursors(std::sync::Arc::new(crate::CursorRegistry::new()));
            let reply = list_indexes(
                &doc! {"listIndexes": "specs", "cursor": {"batchSize": bs}},
                &mut c,
            )
            .unwrap();
            assert_eq!(
                reply.get_f64("ok").unwrap_or(0.0),
                1.0,
                "batchSize {bs}: {reply:?}"
            );
        }
    }

    #[test]
    fn create_checks_its_storage_engines_as_mongod_does() {
        let code = |d: Document| {
            create_storage_engines_problem(&FakeStorage, &d)
                .err()
                .map(|e| (e.code, e.errmsg))
        };
        let se = |v: Bson| doc! {"create": "c", "storageEngine": v};
        let defaults = |v: Bson| doc! {"create": "c", "indexOptionDefaults": {"storageEngine": v}};
        assert_eq!(code(se(bson::bson!({"nope": {}}))).map(|e| e.0), Some(72));
        // An engine that is no document is 2 before its name is looked at,
        // worded one way for `storageEngine` and another for the defaults.
        assert_eq!(
            code(se(bson::bson!({"x": 1}))),
            Some((
                2,
                "'storageEngine.x' has to be an embedded document.".to_string()
            ))
        );
        assert_eq!(
            code(defaults(bson::bson!({"x": 1}))),
            Some((
                2,
                "'storageEngine.x' must be an embedded document".to_string()
            ))
        );
        assert_eq!(
            code(se(bson::bson!({"wiredTiger": {"configString": 1}}))).map(|e| e.0),
            Some(14)
        );
        assert_eq!(
            code(se(bson::bson!({"wiredTiger": {"x": 1}}))).map(|e| e.0),
            Some(72)
        );
        // Refused by name before WiredTiger's own check, in mongod's order.
        for (config, want) in [
            ("bogus=1\u{0}", 9),
            ("bogus=1,type=lsm", 6_627_201),
            ("bogus=1,encryption=(name=x)", 20),
            ("encryption=(name=x", -1),
            ("block_compressor=zstd", -1),
        ] {
            let got = code(defaults(
                bson::bson!({"wiredTiger": {"configString": config}}),
            ));
            assert_eq!(got.map_or(-1, |e| e.0), want, "{config:?}");
        }
    }

    /// Minimal in-memory `Storage`: only the methods without a default impl.
    struct FakeStorage;

    impl crate::Storage for FakeStorage {
        fn insert(
            &self,
            _db: &str,
            _coll: &str,
            _docs: Vec<Vec<u8>>,
            _ordered: bool,
        ) -> Result<(usize, Vec<Document>), crate::StorageError> {
            Ok((0, Vec::new()))
        }
        fn update_matching(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
            _update: &Document,
            _multi: bool,
            _upsert: bool,
        ) -> Result<crate::UpdateOutcome, crate::StorageError> {
            Ok(crate::UpdateOutcome::default())
        }
        fn delete_matching(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
            _limit: usize,
        ) -> Result<usize, crate::StorageError> {
            Ok(0)
        }
        fn count_matching(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
        ) -> Result<usize, crate::StorageError> {
            Ok(0)
        }
        fn find(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
            _sort: Option<&Document>,
            _hint: Option<crate::storage::RawHint<'_>>,
        ) -> Result<Vec<Vec<u8>>, crate::StorageError> {
            Ok(Vec::new())
        }
        /// A non-empty result is what marks the namespace as existing — an
        /// empty one is how `list_indexes` detects NamespaceNotFound.
        fn list_indexes(
            &self,
            _db: &str,
            _coll: &str,
        ) -> Result<Vec<Document>, crate::StorageError> {
            Ok(vec![doc! {"v": 2, "key": {"_id": 1}, "name": "_id_"}])
        }
    }

    #[test]
    fn index_spec_accepts_the_documented_options() {
        for k in [
            "unique",
            "sparse",
            "hidden",
            "background",
            "expireAfterSeconds",
            "partialFilterExpression",
            "collation",
            "storageEngine",
            "weights",
            "v",
            "ns",
            "bucketSize",
            "dropDups",
            "2dsphereIndexVersion",
            "bits",
            "min",
            "max",
            "wildcardProjection",
        ] {
            let d = doc! { k: 1 };
            assert!(
                first_unknown_field(&d, INDEX_SPEC_KNOWN_OPTIONS).is_none(),
                "{k} is a real mongod index option and must be accepted"
            );
        }
    }
}

/// `invalid_write_namespace`, each answer measured on mongod 8.2.11
/// (2026-10-05) by `tools/probes/write_and_sort_validation.py`.
#[cfg(test)]
mod write_namespace_tests {
    use super::invalid_write_namespace;

    fn msg(db: &str, coll: &str) -> Option<String> {
        invalid_write_namespace(db, coll).map(|e| {
            assert_eq!(e.code, 73);
            e.errmsg
        })
    }

    #[test]
    fn refuses_what_mongod_will_not_write() {
        assert_eq!(
            msg("p", "a$b").as_deref(),
            Some("Invalid collection name: a$b")
        );
        assert_eq!(
            msg("p", ".a").as_deref(),
            Some("Collection names cannot start with '.': .a")
        );
        assert_eq!(
            msg("p", "system.foo").as_deref(),
            Some("Invalid system namespace: p.system.foo")
        );
        assert_eq!(
            msg("p", "system.views").as_deref(),
            Some("cannot write to p.system.views")
        );
        assert_eq!(
            msg("p", "system.profile").as_deref(),
            Some("cannot write to p.system.profile")
        );
        assert_eq!(
            msg("p", "system.roles").as_deref(),
            Some("Invalid system namespace: p.system.roles")
        );
    }

    #[test]
    fn accepts_what_mongod_writes() {
        for coll in [
            "a b",
            "é",
            "a.",
            "a..b",
            "system.js",
            "system.users",
            "system.buckets.x",
        ] {
            assert_eq!(msg("p", coll), None, "{coll}");
        }
        assert_eq!(msg("admin", "system.roles"), None);
        assert_eq!(msg("admin", "system.version"), None);
    }

    #[test]
    fn the_namespace_limit_is_255() {
        assert_eq!(msg("probe", &"x".repeat(249)), None); // probe. + 249 = 255
        let long = "x".repeat(250);
        assert_eq!(
            msg("probe", &long),
            Some(format!(
                "Fully qualified namespace is too long. Namespace: probe.{long} Max: 255"
            ))
        );
    }
}

#[cfg(test)]
mod validator_problem_tests {
    //! A collection validator is parsed when it is set: `create` / `collMod`
    //! used to store one mongod refuses (measured 8.2.11, 2026-10-06).
    use super::validator_problem;
    use bson::doc;

    #[test]
    fn refuses_what_mongod_will_not_parse() {
        let p = |v| validator_problem(&v).map(|e| (e.code, e.errmsg));
        assert_eq!(
            p(doc! {"$jsonSchema": {"type": "integer"}}),
            Some((
                9,
                "$jsonSchema type 'integer' is not currently supported.".into()
            ))
        );
        assert_eq!(
            p(doc! {"$and": [{"$jsonSchema": {"nope": 1}}]}),
            Some((9, "Unknown $jsonSchema keyword: nope".into()))
        );
        assert_eq!(
            p(doc! {"a": {"$nope": 1}}),
            Some((2, "unknown operator: $nope".into()))
        );
        assert_eq!(
            p(doc! {"$jsonSchema": {"required": ["a"]}, "b": {"$gt": 1}}),
            None
        );
    }
}

/// `create_parse` checks the fields in document order, as mongod's IDL
/// parse does (measured 8.2.11, RM-602).
#[cfg(test)]
mod create_parse_tests {
    use super::create_parse;
    use bson::doc;

    fn code(d: bson::Document) -> i32 {
        create_parse(&d).unwrap_err().code
    }

    #[test]
    fn fields_are_checked_in_document_order() {
        assert_eq!(
            code(doc! {"create": "d", "bogus": 1, "storageEngine": 1}),
            40415
        );
        assert_eq!(
            code(doc! {"create": "d", "expireAfterSeconds": "x", "bogus": 1}),
            14
        );
        assert_eq!(code(doc! {"create": "d", "viewOn": 1, "capped": true}), 14);
        assert_eq!(code(doc! {"create": "d", "capped": true, "size": 0}), 2);
        assert_eq!(code(doc! {"create": "d", "autoIndexId": true}), 40415);
        // The capped 72s are the run's, not the parse's.
        assert!(create_parse(&doc! {"create": "d", "capped": true}).is_ok());
    }
}

/// `index_spec_fields_problem` answers as mongod's index-spec parse does:
/// an unknown field first, then the fields in the order the spec gives them
/// (measured 8.2.11, 2026-11-24, RM-771 and RM-791).
#[cfg(test)]
mod index_spec_fields_tests {
    use super::index_spec_fields_problem;
    use bson::doc;

    fn code(d: bson::Document) -> Option<i32> {
        index_spec_fields_problem(&d).map(|e| e.code)
    }

    #[test]
    fn an_unknown_field_answers_before_a_type_does() {
        assert_eq!(
            code(doc! {"key": {"a": 1}, "name": "i", "v": "x", "bogus": 1}),
            Some(197)
        );
    }

    #[test]
    fn the_first_fault_in_document_order_answers() {
        let hidden = |k: bson::Document| code(k);
        assert_eq!(
            hidden(doc! {"key": {"a": 1}, "name": "i", "hidden": 1, "v": 3}),
            Some(14)
        );
        assert_eq!(
            hidden(doc! {"key": {"a": 1}, "name": "i", "v": 3, "hidden": 1}),
            Some(67)
        );
        // A key's own refusal answers where the key stands.
        assert_eq!(code(doc! {"key": {}, "name": "i", "sparse": "x"}), Some(67));
        assert_eq!(code(doc! {"sparse": "x", "key": {}, "name": "i"}), Some(14));
    }

    #[test]
    fn a_flag_is_a_bool_or_a_number_and_hidden_only_a_bool() {
        for flag in ["sparse", "background", "unique", "prepareUnique"] {
            assert_eq!(
                code(doc! {"key": {"a": 1}, "name": "i", flag: 1.0}),
                None,
                "{flag}"
            );
            assert_eq!(
                code(doc! {"key": {"a": 1}, "name": "i", flag: "x"}),
                Some(14),
                "{flag}"
            );
        }
        assert_eq!(
            code(doc! {"key": {"a": 1}, "name": "i", "hidden": 1}),
            Some(14)
        );
    }

    #[test]
    fn a_wildcard_projection_needs_a_top_level_wildcard_key() {
        let wp = |key: bson::Document, value: bson::Bson| {
            code(doc! {"key": key, "name": "i", "wildcardProjection": value})
        };
        assert_eq!(wp(doc! {"a": 1}, 1.into()), Some(2));
        assert_eq!(wp(doc! {"a.$**": 1}, 1.into()), Some(14));
        assert_eq!(wp(doc! {"a.$**": 1}, doc! {}.into()), Some(9));
        assert_eq!(wp(doc! {"$**": 1}, doc! {}.into()), Some(9));
        assert_eq!(wp(doc! {"$**": 1}, doc! {"a": 1}.into()), None);
        // A compound wildcard key takes one.
        assert_eq!(wp(doc! {"a": 1, "$**": 1}, doc! {"b": 1}.into()), None);
        assert_eq!(
            wp(doc! {"a": 1, "$**": 1}, doc! {"a": 1}.into()),
            Some(7_246_208)
        );
        assert_eq!(wp(doc! {"a": 1, "$**": 1}, doc! {"a": 0}.into()), None);
        assert_eq!(
            wp(doc! {"a.b": 1, "$**": 1}, doc! {"a": 1}.into()),
            Some(7_246_208)
        );
        assert_eq!(wp(doc! {"a": 1, "b.$**": 1}, doc! {"b": 1}.into()), Some(9));
        // An exclusion names every regular field, and its path holds it whole.
        assert_eq!(
            wp(doc! {"y": 1, "$**": 1}, doc! {"x": 0}.into()),
            Some(7_246_210)
        );
        assert_eq!(
            wp(doc! {"a": 1, "$**": 1}, doc! {"a.b": 0}.into()),
            Some(7_246_209)
        );
        assert_eq!(wp(doc! {"a.b": 1, "$**": 1}, doc! {"a": 0}.into()), None);
        assert_eq!(wp(doc! {"$**": 1}, doc! {"x": 0}.into()), None);
    }
}

/// A spec holding `clustered` is read as mongod reads a clustered index spec
/// (measured 8.2.11, 2026-11-29, RM-795).
#[cfg(test)]
mod clustered_spec_tests {
    use super::index_spec_fields_problem;
    use bson::doc;

    fn code(d: bson::Document) -> Option<i32> {
        index_spec_fields_problem(&d).map(|e| e.code)
    }

    #[test]
    fn a_clustered_spec_is_checked_in_mongods_order() {
        let k = || doc! {"key": {"a": 1}, "name": "ix"};
        let with = |extra: bson::Document| {
            let mut d = k();
            d.extend(extra);
            code(d)
        };
        assert_eq!(with(doc! {"clustered": true}), Some(67));
        assert_eq!(with(doc! {"clustered": true, "unique": false}), Some(67));
        assert_eq!(with(doc! {"clustered": 0}), Some(6492800));
        assert_eq!(with(doc! {"clustered": "x", "unique": true}), Some(14));
        assert_eq!(with(doc! {"clustered": true, "unique": "q"}), Some(14));
        assert_eq!(with(doc! {"sparse": "y", "clustered": "x"}), Some(197));
        assert_eq!(with(doc! {"clustered": true, "unique": true}), None);
    }
}
