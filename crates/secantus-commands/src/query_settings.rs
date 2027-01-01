//! Query settings: `setQuerySettings`, `removeQuerySettings`, the
//! `$querySettings` stage, and the settings a `find`, `distinct` or
//! `aggregate` runs under (RM-219).
//!
//! mongod 8.2 keys a setting by the `queryShapeHash` of a query
//! (`query_shape.rs`) and keeps them all in one cluster parameter document,
//! `config.clusterParameters` `{_id: "querySettings", clusterParameterTime,
//! settingsArray: [{queryShapeHash, settings, representativeQuery}]}`, which
//! `getClusterParameter` does not list. A setting is
//! `{indexHints, queryFramework, reject, comment}`, always in that order; a
//! second `setQuerySettings` for one shape merges into the first, a new
//! `indexHints` replacing the old. Every rule and message below was measured
//! on 8.2.1 and 8.2.11 (one-member replica set and standalone, 2026-11-08).
//!
//! A read whose shape has a setting:
//! - is refused with 411 `QueryRejectedBySettings` under `reject: true` (its
//!   `explain` is not);
//! - plans over the `allowedIndexes` named for its collection, by name or key
//!   pattern, and scans the collection only when `{$natural: 1 | -1}` is
//!   among them; when none of them can serve the query and no `$natural` is
//!   allowed, it plans as if there were no hints. Its own `hint` and any index
//!   filter are ignored, and its `explain` says `querySettings` and
//!   `indexFilterSet: false`.
//!
//! - runs in the engine its `queryFramework` names (`framework`): under
//!   `"classic"` (mongod's `forceClassicEngine`) nothing is pushed into SBE,
//!   and under `"sbe"` (`trySbeEngine`) a `find`, a `distinct` and an
//!   `aggregate`'s query SBE compiles run there (RM-542).
//!
//! A write made to `config.clusterParameters` directly takes effect as it
//! commits, as mongod's op observer makes it (`cluster_params`, RM-418).

use std::cell::RefCell;
use std::rc::Rc;

use bson::{doc, Bson, Document};

use crate::{CommandContext, CommandError, HandlerResult};

const PARAMS_DB: &str = "config";
const PARAMS_COLL: &str = "clusterParameters";
const PARAM: &str = crate::cluster_params::QUERY_SETTINGS;

fn error(code: i32, msg: impl Into<String>) -> CommandError {
    CommandError::new(code, crate::util::error_code_name(code), msg)
}

fn type_name(v: &Bson) -> &'static str {
    secantus_core::query::bson_type_name(v)
}

fn repr(d: &Document) -> String {
    secantus_core::query::bson_object_repr(d)
}

// ------------------------------------------------------------- storage --

/// Whether `row` parses as the parameter's document.
pub(crate) fn is_parameter(row: &Document) -> bool {
    parse_stored(row).is_ok()
}

/// A stored `querySettings` document, parsed as mongod's IDL parses it
/// (`QuerySettingsClusterParameterValue`, measured on 8.2.11, 2026-12-09):
/// the first fault, as `(code, message)`. Fields are taken in document order,
/// a `null` is a missing field, a field of the document's own unknown to the
/// IDL is refused (40415) while one of an entry's is ignored, and what is
/// missing is reported after the last field is read. mongod does not return
/// the fault: it aborts as the write commits (`cluster_params::abort`).
pub(crate) fn parse_stored(row: &Document) -> Result<(), (i32, String)> {
    const ROOT: &str = "querySettingsParameterValue";
    let fault = |e: CommandError| (e.code, e.errmsg);
    let wrong = |path: &str, v: &Bson, expected: &str| {
        (
            14,
            format!(
                "BSON field '{path}' is the wrong type '{}', expected type '{expected}'",
                type_name(v)
            ),
        )
    };
    let missing = |path: &str| {
        (
            40414,
            format!("BSON field '{path}' is missing but a required field"),
        )
    };
    let mut array_seen = false;
    for (key, value) in row {
        match key.as_str() {
            "_id" | "clusterParameterTime" => {}
            "settingsArray" => match value {
                Bson::Null => {}
                Bson::Array(entries) => {
                    array_seen = true;
                    for (at, entry) in entries.iter().enumerate() {
                        let path = format!("{ROOT}.settingsArray");
                        let Bson::Document(entry) = entry else {
                            return Err(wrong(&format!("{path}.{at}"), entry, "object"));
                        };
                        let (mut hash, mut settings) = (false, false);
                        for (k, v) in entry {
                            match (k.as_str(), v) {
                                (_, Bson::Null) => {}
                                ("queryShapeHash", Bson::String(text)) => {
                                    parse_hash(text).map_err(fault)?;
                                    hash = true;
                                }
                                ("queryShapeHash", other) => {
                                    return Err(wrong(&format!("{path}.{k}"), other, "string"))
                                }
                                ("settings", Bson::Document(d)) => {
                                    parse_settings_fields(d, &format!("{path}.settings"))
                                        .map_err(fault)?;
                                    settings = true;
                                }
                                ("settings", other) => {
                                    return Err(wrong(&format!("{path}.{k}"), other, "object"))
                                }
                                ("representativeQuery", Bson::Document(_)) => {}
                                ("representativeQuery", other) => {
                                    return Err(wrong(&format!("{path}.{k}"), other, "object"))
                                }
                                _ => {}
                            }
                        }
                        if !hash {
                            return Err(missing(&format!("{path}.queryShapeHash")));
                        }
                        if !settings {
                            return Err(missing(&format!("{path}.settings")));
                        }
                    }
                }
                other => return Err(wrong(&format!("{ROOT}.settingsArray"), other, "array")),
            },
            other => {
                return Err((
                    40415,
                    format!("BSON field '{ROOT}.{other}' is an unknown field."),
                ))
            }
        }
    }
    if array_seen {
        Ok(())
    } else {
        Err(missing(&format!("{ROOT}.settingsArray")))
    }
}

fn entries_of(row: Option<&Document>) -> Vec<Document> {
    row.and_then(|r| r.get_array("settingsArray").ok())
        .map(|a| a.iter().filter_map(|e| e.as_document().cloned()).collect())
        .unwrap_or_default()
}

/// Every setting, as the server's cluster parameters have them.
fn entries(ctx: &CommandContext) -> Result<Vec<Document>, CommandError> {
    Ok(entries_of(
        crate::cluster_params::current(ctx, PARAM)?.as_deref(),
    ))
}

/// Write `entries` as the parameter document. The server's copy follows from
/// the write's commit (`cluster_params::ClusterParameters`).
fn save(ctx: &CommandContext, entries: Vec<Document>) -> Result<(), CommandError> {
    let storage = ctx.storage()?;
    let row = doc! {
        "_id": PARAM,
        "clusterParameterTime": storage.current_cluster_time(),
        "settingsArray": entries.iter().cloned().map(Bson::Document).collect::<Vec<_>>(),
    };
    storage
        .update_matching(
            PARAMS_DB,
            PARAMS_COLL,
            &doc! {"_id": PARAM},
            &row,
            false,
            true,
        )
        .map_err(crate::util::command_error)?;
    Ok(())
}

/// `serverStatus.querySettings`: how many settings there are, how many
/// reject, and the size of the parameter document that keeps them (0 before
/// the first is set), as of the last time the parameter was set: clearing it
/// leaves them (mongod 8.2.11).
pub(crate) fn server_status_section(ctx: &CommandContext) -> Document {
    let row = crate::cluster_params::last_query_settings(ctx);
    let entries = entries_of(row.as_deref());
    let size = row.as_ref().map_or(0, |r| {
        let kept = doc! {
            "_id": PARAM,
            "clusterParameterTime": r.get("clusterParameterTime").cloned().unwrap_or(Bson::Null),
            "settingsArray": entries.iter().cloned().map(Bson::Document).collect::<Vec<_>>(),
        };
        crate::bsondoc::to_vec(&kept).map_or(0, |b| b.len())
    });
    let rejecting = entries
        .iter()
        .filter(|e| {
            e.get_document("settings")
                .is_ok_and(|s| s.get_bool("reject") == Ok(true))
        })
        .count();
    doc! {
        "count": entries.len() as i32,
        "size": size as i32,
        "rejectCount": rejecting as i32,
    }
}

// -------------------------------------------------------------- parsing --

/// The settings a command sends, parsed as mongod's IDL parses them: types
/// checked, unknown fields dropped, the fields in mongod's order.
pub(crate) fn parse_settings(v: Option<&Bson>) -> Result<Document, CommandError> {
    let settings = match v {
        None | Some(Bson::Null) => {
            return Err(error(
                40414,
                "BSON field 'setQuerySettings.settings' is missing but a required field",
            ))
        }
        Some(Bson::Document(d)) => d,
        Some(other) => {
            return Err(error(
                14,
                format!(
                    "BSON field 'setQuerySettings.settings' is the wrong type '{}', expected \
                     type 'object'",
                    type_name(other)
                ),
            ))
        }
    };
    parse_settings_fields(settings, "setQuerySettings.settings")
}

/// The fields of a `settings` document, whose own path in a type error's
/// message is `path`.
fn parse_settings_fields(settings: &Document, path: &str) -> Result<Document, CommandError> {
    let mut out = Document::new();
    if let Some(hints) = settings.get("indexHints") {
        let specs: Vec<&Bson> = match hints {
            Bson::Document(_) => vec![hints],
            Bson::Array(items) => items.iter().collect(),
            _ => return Err(error(9, "'indexHints' must be an object or an array")),
        };
        let mut parsed = Vec::new();
        for spec in specs {
            if let Some(hint) = parse_index_hint(spec)? {
                parsed.push(Bson::Document(hint));
            }
        }
        out.insert("indexHints", parsed);
    }
    match settings.get("queryFramework") {
        None => {}
        Some(Bson::String(s)) if s == "classic" || s == "sbe" => {
            out.insert("queryFramework", s.clone());
        }
        Some(Bson::String(s)) => {
            return Err(error(
                2,
                format!("Invalid value for 'queryFramework': expected classic or sbe, but got {s}"),
            ))
        }
        Some(other) => {
            return Err(error(
                14,
                format!(
                    "BSON field '{path}.queryFramework' is the wrong type '{}', expected type \
                     'string'",
                    type_name(other)
                ),
            ))
        }
    }
    match settings.get("reject") {
        None => {}
        Some(Bson::Boolean(b)) => {
            out.insert("reject", *b);
        }
        Some(other) => {
            return Err(error(
                14,
                format!(
                    "Field 'reject' should be a boolean value, but found: {}",
                    type_name(other)
                ),
            ))
        }
    }
    if let Some(comment) = settings.get("comment") {
        out.insert("comment", comment.clone());
    }
    Ok(out)
}

/// One `IndexHintSpec`, or `None` for one that allows no index (it is
/// dropped).
fn parse_index_hint(spec: &Bson) -> Result<Option<Document>, CommandError> {
    let Bson::Document(spec) = spec else {
        return Err(error(9, "'indexHints' must be an object or an array"));
    };
    // What is missing is told in this order, once what was sent is fine.
    if !spec.contains_key("ns") && !spec.contains_key("allowedIndexes") {
        return Err(error(
            40414,
            "BSON field 'IndexHintSpec.allowedIndexes' is missing but a required field",
        ));
    }
    let ns = match spec.get("ns") {
        None => {
            return Err(error(
                40414,
                "BSON field 'IndexHintSpec.ns' is missing but a required field",
            ))
        }
        Some(Bson::Document(d)) => d,
        Some(other) => {
            return Err(error(
                14,
                format!(
                    "BSON field 'IndexHintSpec.ns' is the wrong type '{}', expected type 'object'",
                    type_name(other)
                ),
            ))
        }
    };
    let mut namespace = Document::new();
    for (k, v) in ns {
        if k != "db" && k != "coll" {
            return Err(error(
                40415,
                format!("BSON field 'IndexHintSpec.ns.{k}' is an unknown field."),
            ));
        }
        let Bson::String(s) = v else {
            return Err(error(
                14,
                format!(
                    "BSON field 'IndexHintSpec.ns.{k}' is the wrong type '{}', expected type \
                     'string'",
                    type_name(v)
                ),
            ));
        };
        namespace.insert(k, s.clone());
    }
    let allowed = match spec.get("allowedIndexes") {
        None => {
            return Err(error(
                40414,
                "BSON field 'IndexHintSpec.allowedIndexes' is missing but a required field",
            ))
        }
        Some(Bson::Array(a)) => a,
        Some(other) => {
            return Err(error(
                14,
                format!(
                    "BSON field 'IndexHintSpec.allowedIndexes' is the wrong type '{}', expected \
                     type 'array'",
                    type_name(other)
                ),
            ))
        }
    };
    for a in allowed {
        if !matches!(a, Bson::String(_) | Bson::Document(_)) {
            return Err(error(9, "Hint must be a string or an object"));
        }
    }
    if allowed.is_empty() {
        return Ok(None);
    }
    // mongod writes `db` before `coll` whatever order they came in.
    let mut ordered = Document::new();
    for k in ["db", "coll"] {
        if let Some(v) = namespace.get(k) {
            ordered.insert(k, v.clone());
        }
    }
    Ok(Some(
        doc! {"ns": ordered, "allowedIndexes": allowed.clone()},
    ))
}

/// The checks mongod makes of the index hints once the query is known.
fn check_index_hints(settings: &Document) -> Result<(), CommandError> {
    let Ok(hints) = settings.get_array("indexHints") else {
        return Ok(());
    };
    let mut seen: Vec<&Document> = Vec::new();
    for hint in hints.iter().filter_map(Bson::as_document) {
        let ns = hint.get_document("ns").ok();
        if !ns.is_some_and(|n| n.contains_key("db")) {
            return Err(error(
                8727500,
                "invalid index hint: 'ns.db' field is missing",
            ));
        }
        if !ns.is_some_and(|n| n.contains_key("coll")) {
            return Err(error(
                8727501,
                "invalid index hint: 'ns.coll' field is missing",
            ));
        }
        if let Some(first) = seen.iter().find(|s| s.get_document("ns").ok() == ns) {
            return Err(error(
                7746608,
                format!(
                    "Collection '{}' has already index hints specified",
                    repr(first)
                ),
            ));
        }
        seen.push(hint);
    }
    Ok(())
}

/// A hash given as text: 64 hex digits, either case, answered uppercase.
fn parse_hash(text: &str) -> Result<String, CommandError> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error(2, "Hash input is not a hex string"));
    }
    if text.len() != 64 {
        return Err(error(
            16,
            format!("Unsupported SHA256Block hash length: {}", text.len() / 2),
        ));
    }
    Ok(text.to_ascii_uppercase())
}

/// The fields each representative query may carry beside the generic ones.
fn known_fields(command: &str) -> &'static [&'static str] {
    match command {
        "find" => crate::find::FIND_FIELDS,
        "distinct" => crate::distinct::DISTINCT_FIELDS,
        _ => crate::aggregate::AGGREGATE_FIELDS,
    }
}

/// A query given as an instance: its database, and its hash when this
/// server can shape it. Parsed as mongod parses the command it names.
fn parse_query(query: &Document) -> Result<(String, String), CommandError> {
    let name = query.keys().next().map(String::as_str).unwrap_or("");
    if !matches!(name, "find" | "distinct" | "aggregate") {
        return Err(error(
            7746402,
            format!(
                "QueryShape can not be computed for command: {}",
                repr(query)
            ),
        ));
    }
    let idl = match name {
        "find" => "findCommandRequest",
        "distinct" => "distinctCommandRequest",
        _ => "aggregateCommandRequest",
    };
    for key in query.keys().skip(1) {
        if !known_fields(name).contains(&key.as_str())
            && !crate::params::is_generic_arg(key)
            && key != "$db"
        {
            return Err(error(
                40415,
                format!("BSON field '{idl}.{key}' is an unknown field."),
            ));
        }
    }
    let db = match query.get("$db") {
        None => {
            return Err(error(
                40414,
                format!("BSON field '{idl}.$db' is missing but a required field"),
            ))
        }
        Some(Bson::String(s)) => s.clone(),
        Some(other) => {
            return Err(error(
                14,
                format!(
                    "BSON field '{idl}.$db' is the wrong type '{}', expected type 'string'",
                    type_name(other)
                ),
            ))
        }
    };
    let coll = match query.get(name) {
        Some(Bson::String(s)) => s.clone(),
        Some(Bson::Int32(1) | Bson::Int64(1)) if name == "aggregate" => String::new(),
        Some(Bson::Double(d)) if name == "aggregate" && *d == 1.0 => String::new(),
        Some(other) => {
            return Err(error(
                73,
                format!("Collection name has invalid type {}", type_name(other)),
            ))
        }
        None => unreachable!("the command's own field is its first"),
    };
    let filter_key = if name == "distinct" {
        "query"
    } else {
        "filter"
    };
    if let Ok(filter) = query.get_document(filter_key) {
        if let Some(secantus_core::fallback::Fallback::Mongo { code, message, .. }) =
            secantus_core::query::unknown_top_level_refusal(filter)
        {
            return Err(error(code, message));
        }
    }
    Ok((db, coll))
}

/// Whether a setting can exist for a query of `db.coll`.
fn settable(db: &str, coll: &str) -> bool {
    !matches!(db, "admin" | "local" | "config") && !coll.starts_with("system.")
}

/// The query's `queryShapeHash`, or a refusal by name where this server
/// does not shape it (`query_shape.rs`).
fn hash_of(query: &Document, db: &str, cmd: &str) -> Result<String, CommandError> {
    crate::query_shape::hash(db, query).ok_or_else(|| {
        error(
            115,
            format!(
                "{cmd} is not supported by SecantusDB for this query: its query shape \
                 is not computed here"
            ),
        )
    })
}

/// mongod's `isIdHackEligibleQuery` for a representative `find`: a filter
/// that is `{_id: <value>}` alone, with no `skip`, `hint`, `min`, `max`,
/// `showRecordId` or `tailable`.
fn id_hack_eligible(query: &Document) -> bool {
    if query.keys().next().map(String::as_str) != Some("find") {
        return false;
    }
    if ["skip", "hint", "min", "max"]
        .iter()
        .any(|k| query.get(k).is_some_and(|v| !matches!(v, Bson::Null)))
        || query.get_bool("showRecordId") == Ok(true)
        || query.get_bool("tailable") == Ok(true)
    {
        return false;
    }
    let Ok(filter) = query.get_document("filter") else {
        return false;
    };
    if filter.len() != 1 {
        return false;
    }
    match filter.get("_id") {
        Some(Bson::Array(_) | Bson::RegularExpression(_)) | None => false,
        Some(Bson::Document(d)) => match d.iter().next() {
            Some((k, v)) if k == "$eq" => {
                d.len() == 1 && !matches!(v, Bson::Array(_) | Bson::RegularExpression(_))
            }
            Some((k, _)) => !k.starts_with('$'),
            None => true,
        },
        Some(_) => true,
    }
}

/// Whether `settings` holds anything but defaults (`comment` aside).
fn only_defaults(settings: &Document) -> bool {
    !settings.contains_key("indexHints")
        && !settings.contains_key("queryFramework")
        && !settings.contains_key("reject")
}

/// `existing` with `new` merged over it, in mongod's field order; a
/// `reject: false` unsets it.
fn merged(existing: Option<&Document>, new: &Document) -> Document {
    let mut out = Document::new();
    for key in ["indexHints", "queryFramework", "reject", "comment"] {
        let value = new.get(key).or_else(|| existing.and_then(|e| e.get(key)));
        match (key, value) {
            ("indexHints", Some(Bson::Array(a))) if a.is_empty() => {}
            ("reject", Some(Bson::Boolean(false))) => {}
            (_, Some(v)) => {
                out.insert(key, v.clone());
            }
            (_, None) => {}
        }
    }
    out
}

/// The command's argument: a hash, or a query instance.
pub(crate) enum Target {
    Hash(String),
    Query(Document),
}

fn target(doc: &Document, cmd: &str) -> Result<Target, CommandError> {
    match doc.get(cmd) {
        Some(Bson::String(s)) => Ok(Target::Hash(parse_hash(s)?)),
        Some(Bson::Document(d)) => Ok(Target::Query(d.clone())),
        Some(other) => Err(error(
            14,
            format!(
                "BSON field '{cmd}.{cmd}' is the wrong type '{}', expected types '[string, object]'",
                type_name(other)
            ),
        )),
        None => unreachable!("the command's own field is its first"),
    }
}

fn require_replica_set(ctx: &CommandContext, cmd: &str) -> Result<(), CommandError> {
    if ctx.replica_set_name.is_none() {
        return Err(error(
            20,
            format!("{cmd} can only run on replica sets or sharded clusters"),
        ));
    }
    Ok(())
}

// ------------------------------------------------------------- commands --

/// What a `setQuerySettings` sets, and for which query: its first argument
/// is looked at once its other fields are fine.
pub(crate) fn parse_set(doc: &Document) -> Result<(Target, Document), CommandError> {
    let settings = parse_settings(doc.get("settings"))?;
    Ok((target(doc, "setQuerySettings")?, settings))
}

/// The query a `removeQuerySettings` names.
pub(crate) fn parse_remove(doc: &Document) -> Result<Target, CommandError> {
    target(doc, "removeQuerySettings")
}

/// `setQuerySettings`.
pub fn set_query_settings(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    const CMD: &str = "setQuerySettings";
    let (target, settings) = parse_set(doc)?;
    if settings.is_empty() {
        return Err(error(
            8727502,
            "settings field in setQuerySettings command cannot be empty",
        ));
    }
    require_replica_set(ctx, CMD)?;
    let (hash, query) = match target {
        Target::Hash(hash) => (hash, None),
        Target::Query(query) => {
            let (db, coll) = parse_query(&query)?;
            if matches!(db.as_str(), "admin" | "local" | "config") {
                return Err(error(
                    8584900,
                    "setQuerySettings command cannot be used on internal databases",
                ));
            }
            if coll.starts_with("system.") {
                return Err(error(
                    8584901,
                    "setQuerySettings command cannot be used on system collections",
                ));
            }
            if id_hack_eligible(&query) {
                return Err(error(
                    7746606,
                    "setQuerySettings command cannot be used on find queries eligible for IDHACK",
                ));
            }
            (hash_of(&query, &db, CMD)?, Some(query))
        }
    };
    check_index_hints(&settings)?;
    let mut all = entries(ctx)?;
    let position = all
        .iter()
        .position(|e| e.get_str("queryShapeHash") == Ok(hash.as_str()));
    let existing = position.map(|i| all[i].clone());
    let result = merged(
        existing
            .as_ref()
            .and_then(|e| e.get_document("settings").ok()),
        &settings,
    );
    if only_defaults(&result) {
        return Err(error(
            7746604,
            "the resulting settings cannot be empty or contain only default values",
        ));
    }
    let representative = query.or_else(|| {
        existing
            .as_ref()
            .and_then(|e| e.get_document("representativeQuery").ok().cloned())
    });
    let mut entry = doc! {"queryShapeHash": hash, "settings": result};
    if let Some(q) = representative {
        entry.insert("representativeQuery", q);
    }
    match position {
        Some(i) => all[i] = entry.clone(),
        None => all.push(entry.clone()),
    }
    save(ctx, all)?;
    entry.insert("ok", 1.0);
    Ok(entry)
}

/// `removeQuerySettings`: no error for a shape that has none.
pub fn remove_query_settings(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    const CMD: &str = "removeQuerySettings";
    let hash = match parse_remove(doc)? {
        Target::Hash(hash) => hash,
        Target::Query(query) => {
            let (db, coll) = parse_query(&query)?;
            if !settable(&db, &coll) {
                // No setting can be kept for it: nothing to remove.
                require_replica_set(ctx, CMD)?;
                return Ok(doc! {"ok": 1.0});
            }
            hash_of(&query, &db, CMD)?
        }
    };
    require_replica_set(ctx, CMD)?;
    let mut all = entries(ctx)?;
    let before = all.len();
    all.retain(|e| e.get_str("queryShapeHash") != Ok(hash.as_str()));
    if all.len() != before {
        save(ctx, all)?;
    }
    Ok(doc! {"ok": 1.0})
}

/// `$querySettings`'s argument: `{showDebugQueryShape: <bool>}`.
pub(crate) fn validate_stage(spec: Option<&Bson>) -> Result<bool, CommandError> {
    let Some(Bson::Document(spec)) = spec else {
        return Err(error(
            7746800,
            "$querySettings stage expects a document as argument",
        ));
    };
    let mut show = false;
    for (k, v) in spec {
        if k != "showDebugQueryShape" {
            return Err(error(
                40415,
                format!("BSON field '$querySettings.{k}' is an unknown field."),
            ));
        }
        show = match v {
            Bson::Boolean(b) => *b,
            other => {
                return Err(error(
                    14,
                    format!(
                        "BSON field '$querySettings.showDebugQueryShape' is the wrong type \
                         '{}', expected type 'bool'",
                        type_name(other)
                    ),
                ))
            }
        };
    }
    Ok(show)
}

/// `$querySettings`'s documents: every setting. Under
/// `showDebugQueryShape` each one with a `representativeQuery` also
/// carries its `debugQueryShape`: the query's shape with each literal a
/// debug type string (`document_source_query_settings.cpp`).
pub(crate) fn stage_rows(
    storage: &dyn crate::storage::Storage,
    spec: Option<&Bson>,
) -> Result<Vec<Document>, CommandError> {
    let show = validate_stage(spec)?;
    let row = crate::cluster_params::current_of_aggregate(storage, PARAM)?;
    let mut rows = entries_of(row.as_deref());
    if show {
        for row in &mut rows {
            if let Some(shape) = debug_query_shape(row) {
                row.insert("debugQueryShape", shape);
            }
        }
    }
    Ok(rows)
}

/// The debug shape of a setting's `representativeQuery`, run against its
/// `$db`.
fn debug_query_shape(entry: &Document) -> Option<Document> {
    let query = entry.get_document("representativeQuery").ok()?;
    let db = query.get_str("$db").ok()?;
    crate::query_shape::debug_shape(db, query)
}

// ------------------------------------------- the settings a read runs under --

thread_local! {
    /// The settings of the read this thread is running, for the planner.
    static ACTIVE: RefCell<Option<Rc<Document>>> = const { RefCell::new(None) };
}

/// Holds a read's settings in place until the read ends.
pub(crate) struct Scope {
    previous: Option<Rc<Document>>,
}

impl Drop for Scope {
    fn drop(&mut self) {
        let previous = self.previous.take();
        ACTIVE.with(|a| *a.borrow_mut() = previous);
    }
}

/// The read `doc` names, and whether it is explained.
fn read_of(doc: &Document) -> Option<(&Document, bool)> {
    match doc.keys().next().map(String::as_str)? {
        "find" | "distinct" | "aggregate" => Some((doc, false)),
        "explain" => {
            let inner = doc.get_document("explain").ok()?;
            match inner.keys().next().map(String::as_str)? {
                "find" | "distinct" | "aggregate" => Some((inner, true)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Before a command runs: the settings its read's shape has, put in place
/// for its planning, or its refusal under `reject: true`. `None` for a
/// command that is not such a read, or one whose shape has no setting.
/// Also the request as the read is planned: without its own `hint` when
/// index hints apply to its collection.
pub(crate) fn enter(
    doc: &Document,
    ctx: &mut CommandContext,
) -> Result<Option<(Scope, Option<Document>)>, CommandError> {
    let Some((read, explained)) = read_of(doc) else {
        return Ok(None);
    };
    // Nothing to look for on a server with no settings: no hashing.
    if ctx.storage.is_none() || entries(ctx)?.is_empty() {
        return Ok(None);
    }
    let db = ctx.db_name.clone();
    let Some(hash) = crate::query_shape::hash(&db, read) else {
        return Ok(None);
    };
    let Some(entry) = entries(ctx)?
        .into_iter()
        .find(|e| e.get_str("queryShapeHash") == Ok(hash.as_str()))
    else {
        return Ok(None);
    };
    let settings = entry.get_document("settings").cloned().unwrap_or_default();
    if !explained && settings.get_bool("reject") == Ok(true) {
        return Err(error(411, "Query rejected by admin query settings"));
    }
    let name = read.keys().next().map(String::as_str).unwrap_or("");
    let coll = read.get_str(name).unwrap_or("").to_string();
    let rewritten = allowed_for(&settings, &db, &coll).map(|allowed| {
        let mut read = read.clone();
        read.remove("hint");
        // Only `$natural` can serve it: the scan, in its direction.
        if let Some(natural) = natural_only(ctx, &db, &coll, read_filter(&read), &allowed) {
            read.insert("hint", natural);
        }
        if explained {
            let mut outer = doc.clone();
            outer.insert("explain", read);
            outer
        } else {
            read
        }
    });
    let previous = ACTIVE.with(|a| a.borrow_mut().replace(Rc::new(settings)));
    Ok(Some((Scope { previous }, rewritten)))
}

/// The settings `request`'s shape has, put in place again for what is
/// reported of the read after its own scope ended: its `Slow query` line
/// and profile entry, and a `getMore`'s, which report the plan of the
/// command that opened the cursor.
pub(crate) fn reenter(request: &Document, ctx: &CommandContext) -> Option<Scope> {
    let (read, _) = read_of(request)?;
    ctx.storage.as_ref()?;
    let entries = entries(ctx).ok()?;
    if entries.is_empty() {
        return None;
    }
    let hash = crate::query_shape::hash(&ctx.db_name, read)?;
    let entry = entries
        .iter()
        .find(|e| e.get_str("queryShapeHash") == Ok(hash.as_str()))?;
    let settings = entry.get_document("settings").cloned().unwrap_or_default();
    let previous = ACTIVE.with(|a| a.borrow_mut().replace(Rc::new(settings)));
    Some(Scope { previous })
}

fn read_filter(read: &Document) -> Option<&Document> {
    let key = if read.contains_key("distinct") {
        "query"
    } else {
        "filter"
    };
    read.get_document(key).ok()
}

/// The allowed indexes `settings` names for `db.coll`.
fn allowed_for(settings: &Document, db: &str, coll: &str) -> Option<Vec<Bson>> {
    settings
        .get_array("indexHints")
        .ok()?
        .iter()
        .filter_map(Bson::as_document)
        .find(|h| {
            h.get_document("ns")
                .is_ok_and(|n| n.get_str("db") == Ok(db) && n.get_str("coll") == Ok(coll))
        })
        .and_then(|h| h.get_array("allowedIndexes").ok().cloned())
}

/// `{$natural: <direction>}` when `$natural` is allowed and no allowed index
/// can serve the query.
fn natural_only(
    ctx: &CommandContext,
    db: &str,
    coll: &str,
    filter: Option<&Document>,
    allowed: &[Bson],
) -> Option<Document> {
    let natural = allowed
        .iter()
        .filter_map(Bson::as_document)
        .find(|d| d.contains_key("$natural"))?;
    let storage = ctx.storage.as_ref()?;
    let catalog = crate::explain::catalog_of_collection(storage.as_ref(), db, coll).ok()?;
    let restricted = crate::index_filters::restrict(catalog, allowed);
    let empty = Document::new();
    if serves_any(&restricted, filter.unwrap_or(&empty), None) {
        return None;
    }
    Some(natural.clone())
}

/// Whether one of `indexes` can serve the query: its leading field is one
/// the query constrains or sorts on.
fn serves_any(
    indexes: &[std::sync::Arc<crate::explain::IndexInfo>],
    filter: &Document,
    sort: Option<&Document>,
) -> bool {
    let mut fields = Vec::new();
    predicate_paths(filter, &mut fields);
    if let Some(first) = sort.and_then(|s| s.keys().next()) {
        fields.push(first.clone());
    }
    indexes.iter().any(|ix| {
        ix.key
            .keys()
            .next()
            .is_some_and(|lead| fields.iter().any(|f| f == lead))
    })
}

fn predicate_paths(filter: &Document, out: &mut Vec<String>) {
    for (k, v) in filter {
        if k == "$and" || k == "$or" {
            if let Bson::Array(branches) = v {
                for b in branches.iter().filter_map(Bson::as_document) {
                    predicate_paths(b, out);
                }
            }
        } else if !k.starts_with('$') {
            out.push(k.clone());
        }
    }
}

/// `settings` in place for the rest of a test, as a read's.
#[cfg(test)]
pub(crate) fn scoped(settings: Document) -> Scope {
    let previous = ACTIVE.with(|a| a.borrow_mut().replace(Rc::new(settings)));
    Scope { previous }
}

/// The engine a query setting chooses for a read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Framework {
    /// `"classic"`: mongod's `forceClassicEngine`.
    Classic,
    /// `"sbe"`: mongod's `trySbeEngine`.
    Sbe,
}

impl Framework {
    /// `internalQueryFrameworkControl` as the read's `explain` reports it.
    pub(crate) fn control(self) -> &'static str {
        match self {
            Framework::Classic => "forceClassicEngine",
            Framework::Sbe => "trySbeEngine",
        }
    }
}

/// The `queryFramework` of the running read's settings, if they name one.
pub(crate) fn framework() -> Option<Framework> {
    match active()?.get_str("queryFramework").ok()? {
        "classic" => Some(Framework::Classic),
        "sbe" => Some(Framework::Sbe),
        _ => None,
    }
}

/// The settings of the read running on this thread.
pub(crate) fn active() -> Option<Rc<Document>> {
    ACTIVE.with(|a| a.borrow().clone())
}

/// What the running read's settings say about planning a read of
/// `db.coll`: `None` when it has no settings (index filters apply),
/// `Some(None)` when they name no indexes for it, `Some(Some(catalog))` the
/// indexes they leave the planner.
pub(crate) fn restricted_catalog(
    db: &str,
    coll: &str,
    filter: &Document,
    sort: Option<&Document>,
    catalog: &[std::sync::Arc<crate::explain::IndexInfo>],
) -> Option<Option<Vec<std::sync::Arc<crate::explain::IndexInfo>>>> {
    let settings = active()?;
    let Some(allowed) = allowed_for(&settings, db, coll) else {
        return Some(None);
    };
    let restricted = crate::index_filters::restrict(catalog.to_vec(), &allowed);
    let natural = allowed
        .iter()
        .filter_map(Bson::as_document)
        .any(|d| d.contains_key("$natural"));
    if serves_any(&restricted, filter, sort) || natural {
        Some(Some(restricted))
    } else {
        // Nothing allowed can serve it: planned as if without hints.
        Some(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merge_keeps_mongods_order_and_unsets_reject_false() {
        let old = doc! {"reject": true, "queryFramework": "classic"};
        assert_eq!(
            merged(Some(&old), &doc! {"comment": "c"}),
            doc! {"queryFramework": "classic", "reject": true, "comment": "c"}
        );
        assert_eq!(
            merged(Some(&old), &doc! {"reject": false}),
            doc! {"queryFramework": "classic"}
        );
    }

    #[test]
    fn hashes_parse_as_mongods() {
        assert_eq!(parse_hash(&"ab".repeat(32)).unwrap(), "AB".repeat(32));
        assert_eq!(parse_hash("abc").unwrap_err().code, 2);
        assert_eq!(parse_hash("AB").unwrap_err().code, 16);
    }

    #[test]
    fn id_hack_eligibility() {
        assert!(id_hack_eligible(
            &doc! {"find": "a", "filter": {"_id": 1}, "sort": {"a": 1}}
        ));
        assert!(id_hack_eligible(
            &doc! {"find": "a", "filter": {"_id": {"$eq": 1}}}
        ));
        assert!(id_hack_eligible(
            &doc! {"find": "a", "filter": {"_id": {"a": 1}}}
        ));
        assert!(!id_hack_eligible(
            &doc! {"find": "a", "filter": {"_id": {"$gt": 1}}}
        ));
        assert!(!id_hack_eligible(
            &doc! {"find": "a", "filter": {"_id": 1}, "skip": 1}
        ));
        assert!(!id_hack_eligible(
            &doc! {"distinct": "a", "query": {"_id": 1}}
        ));
    }
}
