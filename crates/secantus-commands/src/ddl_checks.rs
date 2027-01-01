//! What mongod refuses when it PARSES a DDL command, before it looks at the
//! catalog: a database name it cannot hold, and `create` options of the
//! wrong type or shape. Each answer was measured on mongod 8.2.11 with
//! `tools/probes/ddl_admin_commands.py`.

use crate::util::truthy_number_or_bool;
use crate::CommandError;
use bson::{Bson, Document};
use secantus_core::query::bson_type_name;

fn invalid_namespace(message: String) -> CommandError {
    CommandError::new(73, "InvalidNamespace", message)
}

/// The database a role or user name is of, as mongod reads it: a namespace
/// cut at its first `.`, which may then hold no `.` (measured 8.2.12,
/// 2026-12-29). A name no database can have is not refused here: no role of
/// such a one exists.
pub(crate) fn check_principal_db(db: &str) -> Result<(), CommandError> {
    let (name, rest) = db.split_once('.').unwrap_or((db, ""));
    check_db_length_and_nul(name)?;
    if let Some(e) = crate::nul_in_namespace("collection name", rest) {
        return Err(e);
    }
    if db.contains('.') {
        return Err(invalid_namespace(format!(
            "'.' is an invalid character in a db name: {db}"
        )));
    }
    Ok(())
}

/// The two things mongod asks of any string it takes for a database's name.
pub(crate) fn check_db_length_and_nul(db: &str) -> Result<(), CommandError> {
    let len = crate::bsondoc::key_bytes(db).map_or(db.len(), |b| b.len());
    if len > 63 {
        return Err(invalid_namespace(format!(
            "db name must be at most 63 characters, found: {len}"
        )));
    }
    crate::nul_in_namespace("database name", db).map_or(Ok(()), Err)
}

/// mongod's refusal of a database name, for the command being run.
///
/// Every one of these was accepted, and a write created the database: `a.b`,
/// `a b`, the empty name. mongod words the refusal by what the command names:
/// a collection-scoped command reports the namespace, a database-scoped one
/// the database.
pub(crate) fn invalid_database_name(db: &str, doc: &Document) -> Option<CommandError> {
    // Counted in the name's own bytes: one that is not UTF-8 is held escaped
    // (RM-222).
    let len = crate::bsondoc::key_bytes(db).map_or(db.len(), |b| b.len());
    if len > 63 {
        return Some(invalid_namespace(format!(
            "db name must be at most 63 characters, found: {len}"
        )));
    }
    if db.contains('.') {
        return Some(invalid_namespace(format!(
            "'.' is an invalid character in a db name: {db}"
        )));
    }
    let (name, target) = doc.iter().next()?;
    // A user or role command's first value names no collection.
    let coll = match target {
        Bson::String(coll) if !crate::umc::is_user_or_role_command(name) => Some(coll.as_str()),
        _ => None,
    };
    if db.is_empty() || db.contains(['/', '\\', ' ', '"']) {
        return Some(invalid_namespace(match coll {
            Some(coll) => format!("Invalid namespace specified: {db}.{coll}"),
            None => format!("Invalid database name: '{db}'"),
        }));
    }
    // A `$` is refused only where the command would create the namespace.
    if db.contains('$')
        && matches!(
            name.as_str(),
            "insert"
                | "update"
                | "delete"
                | "findAndModify"
                | "findandmodify"
                | "create"
                | "createIndexes"
        )
    {
        if let Some(coll) = coll {
            return Some(invalid_namespace(format!("Invalid namespace: {db}.{coll}")));
        }
    }
    None
}

/// A document as mongod prints one in a message: `{ a: 1 }`.
/// A value as mongod prints one in a message. An array prints as the
/// document it is in BSON, keyed by position: `{ 0: { $match: {} } }`.
pub(crate) fn spaced_value(v: &Bson) -> String {
    let entries: Vec<(String, &Bson)> = match v {
        Bson::Document(d) => d.iter().map(|(k, x)| (k.clone(), x)).collect(),
        Bson::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, x)| (i.to_string(), x))
            .collect(),
        other => return secantus_core::aggregate::render_value_compact(other),
    };
    if entries.is_empty() {
        return "{}".to_string();
    }
    let parts: Vec<String> = entries
        .iter()
        .map(|(k, x)| format!("{k}: {}", spaced_value(x)))
        .collect();
    format!("{{ {} }}", parts.join(", "))
}

fn wrong_type(path: &str, v: &Bson, expected: &str) -> CommandError {
    CommandError::new(
        14,
        "TypeMismatch",
        format!(
            "BSON field '{path}' is the wrong type '{}', expected type '{expected}'",
            bson_type_name(v)
        ),
    )
}

fn missing(path: &str) -> CommandError {
    CommandError::new(
        40414,
        "IDLFailedToParse",
        format!("BSON field '{path}' is missing but a required field"),
    )
}

fn unknown(path: &str) -> CommandError {
    CommandError::new(
        40415,
        "IDLUnknownField",
        format!("BSON field '{path}' is an unknown field."),
    )
}

/// A field that must be a document when it is given at all.
fn object<'a>(
    doc: &'a Document,
    cmd: &str,
    field: &str,
) -> Result<Option<&'a Document>, CommandError> {
    match doc.get(field) {
        None | Some(Bson::Null) => Ok(None),
        Some(Bson::Document(d)) => Ok(Some(d)),
        Some(other) => Err(wrong_type(&format!("{cmd}.{field}"), other, "object")),
    }
}

/// `changeStreamPreAndPostImages`, on `create` or `collMod`: a document with
/// a boolean `enabled` and nothing else.
pub(crate) fn pre_images(doc: &Document, cmd: &str) -> Result<(), CommandError> {
    let field = "changeStreamPreAndPostImages";
    let Some(spec) = object(doc, cmd, field)? else {
        return Ok(());
    };
    let path = format!("{cmd}.{field}");
    for (key, value) in spec {
        match (key.as_str(), value) {
            ("enabled", Bson::Boolean(_) | Bson::Null) => {}
            ("enabled", other) => {
                return Err(wrong_type(&format!("{path}.enabled"), other, "bool"))
            }
            _ => return Err(unknown(&format!("{path}.{key}"))),
        }
    }
    match spec.get("enabled") {
        None | Some(Bson::Null) => Err(missing(&format!("{path}.enabled"))),
        _ => Ok(()),
    }
}

/// A field that must be a string when it is given at all.
pub(crate) fn string(doc: &Document, cmd: &str, field: &str) -> Result<(), CommandError> {
    match doc.get(field) {
        None | Some(Bson::Null | Bson::String(_)) => Ok(()),
        Some(other) => Err(wrong_type(&format!("{cmd}.{field}"), other, "string")),
    }
}

/// What mongod finds wrong with one option of `create` as it reads it, its
/// inner fields in the order sent: looked at ahead of the fields after it
/// (measured 8.2.12, 2027-01-01).
pub(crate) fn create_field(key: &str, value: &Bson) -> Result<(), CommandError> {
    let path = format!("create.{key}");
    if *value == Bson::Null && key != "clusteredIndex" {
        return Ok(());
    }
    let mut one = Document::new();
    one.insert(key, value.clone());
    let doc = match value {
        Bson::Document(d) => Some(d),
        _ => None,
    };
    let bad = |message: String| Err(CommandError::new(2, "BadValue", message));
    match (key, value, doc) {
        ("timeseries", _, Some(spec)) => crate::timeseries::parse_problem(spec),
        ("collation", _, Some(given)) => {
            let refused = secantus_core::collation::parse_strict(
                given,
                secantus_core::collation::Context::CREATE,
            )
            .map_err(crate::util::collation_error);
            match refused {
                // Whether ICU has the locale is asked as the command runs.
                Err(e) if matches!(e.code, 14 | 40414 | 40415) => Err(e),
                Err(e) if e.errmsg.starts_with("BSON field '") => Err(e),
                Err(e) if e.errmsg.starts_with("Enumeration value") => Err(e),
                _ => Ok(()),
            }
        }
        ("clusteredIndex", _, Some(spec)) => {
            for (k, v) in spec.iter().filter(|(_, v)| **v != Bson::Null) {
                let path = format!("{path}.{k}");
                match (k.as_str(), v) {
                    ("key", Bson::Document(_)) | ("name", Bson::String(_)) => {}
                    ("key", v) => return Err(wrong_type(&path, v, "object")),
                    ("name", v) => return Err(wrong_type(&path, v, "string")),
                    ("unique", _) => crate::argtypes::require_bool_or_number(spec, k, &path)?,
                    ("v", _) => crate::argtypes::require_number(spec, k, &path)?,
                    _ => return Err(unknown(&path)),
                }
            }
            for field in ["key", "unique"] {
                if matches!(spec.get(field), None | Some(Bson::Null)) {
                    return Err(missing(&format!("{path}.{field}")));
                }
            }
            Ok(())
        }
        // The legacy form is a boolean, which a number stands for.
        ("clusteredIndex", v, _) if truthy_number_or_bool(v).is_some() => Ok(()),
        ("clusteredIndex", v, _) => Err(CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field '{path}' is the wrong type '{}', expected types '[bool]'",
                bson_type_name(v)
            ),
        )),
        ("changeStreamPreAndPostImages", ..) => pre_images(&one, "create"),
        ("indexOptionDefaults", _, Some(defaults)) => {
            for (k, v) in defaults {
                match (k.as_str(), v) {
                    ("storageEngine", Bson::Document(engines)) => {
                        if let Some((engine, _)) =
                            engines.iter().find(|(_, v)| v.as_document().is_none())
                        {
                            return bad(format!(
                                "'storageEngine.{engine}' must be an embedded document"
                            ));
                        }
                    }
                    ("storageEngine", Bson::Null) => {}
                    ("storageEngine", v) => {
                        return Err(wrong_type(&format!("{path}.{k}"), v, "object"))
                    }
                    _ => return Err(unknown(&format!("{path}.{k}"))),
                }
            }
            Ok(())
        }
        ("validationLevel", Bson::String(s), _)
            if !matches!(s.as_str(), "off" | "strict" | "moderate") =>
        {
            bad(format!(
                "Enumeration value '{s}' for field '{path}' is not a valid value."
            ))
        }
        ("validationAction", Bson::String(s), _)
            if !matches!(s.as_str(), "error" | "warn" | "errorAndLog") =>
        {
            bad(format!(
                "Enumeration value '{s}' for field '{path}' is not a valid value."
            ))
        }
        ("viewOn", Bson::String(s), _) if s.is_empty() => bad("'viewOn' cannot be empty".into()),
        ("temp" | "recordIdsReplicated", ..) => {
            crate::argtypes::require_bool_or_number(&one, key, &path)
        }
        ("encryptedFields", _, Some(spec)) => encrypted_fields(spec, &path),
        ("encryptedFields", v, None) => Err(wrong_type(&path, v, "object")),
        _ => Ok(()),
    }
}

/// `create`'s `encryptedFields`, whose own fields are checked before the
/// option is refused.
fn encrypted_fields(spec: &Document, path: &str) -> Result<(), CommandError> {
    for (k, v) in spec.iter().filter(|(_, v)| **v != Bson::Null) {
        let path = format!("{path}.{k}");
        match (k.as_str(), v) {
            ("escCollection" | "ecocCollection" | "eccCollection", Bson::String(_)) => {}
            ("escCollection" | "ecocCollection" | "eccCollection", v) => {
                return Err(wrong_type(&path, v, "string"))
            }
            ("strEncodeVersion", Bson::Int32(_)) => {}
            ("strEncodeVersion", v) => return Err(wrong_type(&path, v, "int")),
            ("fields", Bson::Array(fields)) => {
                for (i, field) in fields.iter().enumerate() {
                    let Bson::Document(field) = field else {
                        return Err(wrong_type(&format!("{path}.{i}"), field, "object"));
                    };
                    for (k, v) in field.iter().filter(|(_, v)| **v != Bson::Null) {
                        let path = format!("{path}.{k}");
                        match (k.as_str(), v) {
                            ("keyId", Bson::Binary(_)) | ("path" | "bsonType", Bson::String(_)) => {
                            }
                            ("keyId", v) => return Err(wrong_type(&path, v, "binData")),
                            ("path" | "bsonType", v) => return Err(wrong_type(&path, v, "string")),
                            ("queries", _) => {}
                            _ => return Err(unknown(&path)),
                        }
                    }
                    for wanted in ["keyId", "path"] {
                        if matches!(field.get(wanted), None | Some(Bson::Null)) {
                            return Err(missing(&format!("{path}.{wanted}")));
                        }
                    }
                }
            }
            ("fields", v) => return Err(wrong_type(&path, v, "array")),
            _ => return Err(unknown(&path)),
        }
    }
    if matches!(spec.get("fields"), None | Some(Bson::Null)) {
        return Err(missing(&format!("{path}.fields")));
    }
    Ok(())
}

/// The options of `create` mongod refuses on sight.
pub(crate) fn create(doc: &Document) -> Result<(), CommandError> {
    string(doc, "create", "validationLevel")?;
    string(doc, "create", "validationAction")?;
    pre_images(doc, "create")?;
    crate::argtypes::require_number(doc, "expireAfterSeconds", "create.expireAfterSeconds")?;
    if let Some(defaults) = object(doc, "create", "indexOptionDefaults")? {
        if let Some(extra) = defaults.keys().find(|k| *k != "storageEngine") {
            return Err(unknown(&format!("create.indexOptionDefaults.{extra}")));
        }
        object(defaults, "create.indexOptionDefaults", "storageEngine")?;
    }
    if doc.contains_key("autoIndexId") {
        return Err(unknown("create.autoIndexId"));
    }
    let given = |field: &str| !matches!(doc.get(field), None | Some(Bson::Null));
    if given("temp") {
        return Err(CommandError::new(
            72,
            "InvalidOptions",
            "the 'temp' field is an invalid option",
        ));
    }
    if given("encryptedFields") {
        return Err(CommandError::new(
            115,
            "CommandNotSupported",
            "'encryptedFields' is not supported: this server has no Queryable Encryption",
        ));
    }
    if doc
        .get("recordIdsReplicated")
        .is_some_and(crate::util::truthy)
    {
        return Err(CommandError::new(
            115,
            "CommandNotSupported",
            "'recordIdsReplicated' option may not be run without \
             featureFlagRecordIdsReplicated enabled",
        ));
    }
    if let Some(id_index) = object(doc, "create", "idIndex")? {
        let default = crate::util::requested_collation(doc)
            .ok()
            .map(|given| given.named().flatten());
        let default = default.as_ref().map(Option::as_ref);
        if let Some(problem) = crate::admin::id_index_problem(id_index, default) {
            return Err(problem);
        }
    }
    let given = |field: &str| !matches!(doc.get(field), None | Some(Bson::Null));
    match doc.get("clusteredIndex") {
        None | Some(Bson::Null) => {}
        Some(spec)
            if spec.as_document().is_some() || truthy_number_or_bool(spec) == Some(false) =>
        {
            if spec
                .as_document()
                .is_some_and(|s| !s.contains_key("unique"))
            {
                return Err(missing("create.clusteredIndex.unique"));
            }
            if given("size") {
                return Err(CommandError::new(
                    6_049_200,
                    "Location6049200",
                    "'size' field for capped collections is not allowed on clustered \
                     collections. Did you mean 'capped: true' with 'expireAfterSeconds'?",
                ));
            }
            // `false` asks for an ordinary collection (mongod 8.2.11).
            let refused = match spec {
                Bson::Document(_) => None,
                _ if given("timeseries") => Some(
                    "Invalid option 'clusteredIndex: false': clustered index can't be disabled \
                     for timeseries collection",
                ),
                _ if given("expireAfterSeconds") => Some(
                    "'expireAfterSeconds' can be used only for clustered collections or \
                     timeseries collections",
                ),
                _ => None,
            };
            if let Some(message) = refused {
                return Err(CommandError::new(72, "InvalidOptions", message));
            }
        }
        Some(_) => {
            return Err(CommandError::new(
                5_979_703,
                "Location5979703",
                "The 'clusteredIndex' legacy format {clusteredIndex: <bool>} is only \
                 supported for specific internal collections and vice versa",
            ))
        }
    }
    if let Some(Bson::Array(stages)) = doc.get("pipeline") {
        if let Some((i, other)) = stages
            .iter()
            .enumerate()
            .find(|(_, s)| !matches!(s, Bson::Document(_)))
        {
            return Err(wrong_type(&format!("create.pipeline.{i}"), other, "object"));
        }
    }
    Ok(())
}

/// The options of `collMod` mongod refuses on sight.
pub(crate) fn coll_mod(doc: &Document) -> Result<(), CommandError> {
    string(doc, "collMod", "validationLevel")?;
    string(doc, "collMod", "validationAction")?;
    pre_images(doc, "collMod")?;
    match doc.get("expireAfterSeconds") {
        None
        | Some(
            Bson::Int32(_)
            | Bson::Int64(_)
            | Bson::Double(_)
            | Bson::Decimal128(_)
            | Bson::String(_),
        ) => {}
        Some(other) => {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "BSON field 'collMod.expireAfterSeconds' is the wrong type '{}', expected \
                     types '[long, string]'",
                    bson_type_name(other)
                ),
            ))
        }
    }
    Ok(())
}

/// The fields `collMod.index` takes. Anything else is refused as the command
/// is parsed, before its namespace is looked up (mongod 8.2.11) --
/// `collation` and `sparse` among them: neither can be changed on an index.
pub(crate) fn coll_mod_index_fields(doc: &Document) -> Result<(), CommandError> {
    const KNOWN: &[&str] = &[
        "name",
        "keyPattern",
        "expireAfterSeconds",
        "hidden",
        "unique",
        "prepareUnique",
        "forceNonUnique",
    ];
    let Ok(index) = doc.get_document("index") else {
        return Ok(());
    };
    // mongod's IDL parser walks the fields in the order they were sent and
    // refuses the first unknown or mistyped one; a null is an absent field.
    for (key, value) in index {
        if !KNOWN.contains(&key.as_str()) {
            return Err(CommandError::new(
                40415,
                "IDLUnknownField",
                format!("BSON field 'collMod.index.{key}' is an unknown field."),
            ));
        }
        let expected = match (key.as_str(), value) {
            (_, Bson::Null) => continue,
            ("name", Bson::String(_)) | ("keyPattern", Bson::Document(_)) => continue,
            ("name", _) => "type 'string'",
            ("keyPattern", _) => "type 'object'",
            (
                "expireAfterSeconds",
                Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_),
            ) => continue,
            ("expireAfterSeconds", _) => "types '[long, int, decimal, double]'",
            (
                _,
                Bson::Boolean(_)
                | Bson::Int32(_)
                | Bson::Int64(_)
                | Bson::Double(_)
                | Bson::Decimal128(_),
            ) => continue,
            _ => "types '[double, long, int, bool, decimal]'",
        };
        return Err(CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field 'collMod.index.{key}' is the wrong type '{}', expected {expected}",
                bson_type_name(value)
            ),
        ));
    }
    Ok(())
}

/// What mongod 8.2.11 refuses of a parsed `collMod` before it looks for the
/// namespace, so of any collection, view or missing name: one sent to a
/// buckets collection, then a `timeseries` change beside any other option
/// (RM-905). A `timeseries` that sets nothing is no change, an option given
/// as null is not given, and `dryRun: false` is.
pub(crate) fn coll_mod_time_series_alone(
    doc: &Document,
    coll: &str,
) -> Result<Option<CommandError>, CommandError> {
    let changes = match doc.get_document("timeseries") {
        Ok(change) => {
            crate::timeseries::check_change(change)?;
            change.values().any(|v| !matches!(v, Bson::Null))
        }
        Err(_) => false,
    };
    if coll.starts_with("system.buckets.") {
        return Ok(Some(CommandError::new(
            73,
            "InvalidNamespace",
            "collMod on a time-series collection's underlying buckets collection is not \
             supported.",
        )));
    }
    let beside = doc.iter().any(|(k, v)| {
        k != "timeseries"
            && crate::admin::COLLMOD_FIELDS.contains(&k.as_str())
            && !matches!(v, Bson::Null)
    });
    Ok((changes && beside).then(|| {
        CommandError::new(
            72,
            "InvalidOptions",
            "Cannot combine timeseries option with other modification options in a single \
             collMod command. Send separate collMod commands for timeseries and other options.",
        )
    }))
}

/// What `collMod` refuses once it knows the collection it is changing.
pub(crate) fn coll_mod_on(doc: &Document, options: &Document) -> Option<CommandError> {
    let refused = |m: &str| Some(CommandError::new(72, "InvalidOptions", m));
    let dry = doc.get("dryRun").is_some_and(crate::util::truthy);
    let converts = doc
        .get_document("index")
        .is_ok_and(|i| i.contains_key("unique"));
    if dry && !converts {
        return refused(if doc.get_document("index").is_ok() {
            "dry run mode requires an index modification with unique: true."
        } else {
            "dry run mode requires an valid index modification."
        });
    }
    if let Ok(index) = doc.get_document("index") {
        let given = |f: &str| !matches!(index.get(f), None | Some(Bson::Null));
        if given("name") && given("keyPattern") && !options.contains_key("viewOn") {
            return refused("Cannot specify both key pattern and name.");
        }
        if options.contains_key("timeseries") {
            if !given("name") && !given("keyPattern") {
                return refused("Must specify either index name or key pattern.");
            }
            // Before the index is looked for, and whatever else is asked.
            if given("expireAfterSeconds") {
                return refused(
                    "TTL indexes are not supported for time-series collections. Please refer to \
                     the documentation and use the top-level 'expireAfterSeconds' option instead",
                );
            }
        }
    }
    // A view refuses a TTL as an option no view takes, and a time-series
    // collection checks its own later (mongod 8.2.11, RM-998).
    if options.contains_key("timeseries") || options.contains_key("viewOn") {
        return None;
    }
    match doc.get("expireAfterSeconds") {
        None => None,
        Some(_) if !options.contains_key("clusteredIndex") => {
            refused("'expireAfterSeconds' option is only supported on collections clustered by _id")
        }
        Some(v) if crate::util::as_i64(v).is_some_and(|n| n < 0) => {
            refused("TTL index 'expireAfterSeconds' option cannot be less than 0")
        }
        Some(_) => None,
    }
}

/// What `renameCollection` refuses about its two namespaces before it looks
/// for either. An empty or dotless namespace, a rename onto itself and a
/// rename onto `system.x` all used to be accepted.
pub(crate) fn rename(src: &str, to: &str) -> Option<CommandError> {
    let whole = |ns: &str| {
        ns.split_once('.')
            .is_some_and(|(db, coll)| !db.is_empty() && !coll.is_empty())
    };
    for (which, ns) in [("source", src), ("target", to)] {
        if !whole(ns) {
            let shown = ns.strip_suffix('.').unwrap_or(ns);
            return Some(invalid_namespace(format!(
                "Invalid {which} namespace: {shown}"
            )));
        }
    }
    let illegal = |m: String| Some(CommandError::new(20, "IllegalOperation", m));
    if src == to {
        return illegal("Can't rename a collection to itself".to_string());
    }
    if src == "local.oplog.rs" {
        return illegal("can't rename live oplog while replicating".to_string());
    }
    if to == "local.oplog.rs" {
        return illegal("can't rename to live oplog while replicating".to_string());
    }
    for (which, ns) in [("source", src), ("target", to)] {
        let (db, coll) = ns.split_once('.')?;
        if let Some(e) = crate::admin::invalid_write_namespace(db, coll) {
            return illegal(format!("error with {which} namespace: {}", e.errmsg));
        }
    }
    None
}

/// The whole namespace is held to 255 bytes.
pub(crate) fn namespace_too_long(db: &str, coll: &str) -> Option<CommandError> {
    let ns = format!("{db}.{coll}");
    (ns.len() > 255).then(|| {
        invalid_namespace(format!(
            "Fully qualified namespace is too long. Namespace: {ns} Max: 255"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn refused(db: &str, cmd: Document) -> String {
        invalid_database_name(db, &cmd)
            .map(|e| e.errmsg)
            .unwrap_or_default()
    }

    #[test]
    fn database_names_are_held_to_mongods_rules() {
        let find = doc! {"find": "c"};
        assert_eq!(
            refused("a.b", find.clone()),
            "'.' is an invalid character in a db name: a.b"
        );
        assert_eq!(refused("", find.clone()), "Invalid namespace specified: .c");
        assert_eq!(
            refused("a b", find.clone()),
            "Invalid namespace specified: a b.c"
        );
        assert_eq!(
            refused("a b", doc! {"ping": 1}),
            "Invalid database name: 'a b'"
        );
        assert_eq!(
            refused(&"x".repeat(64), find.clone()),
            "db name must be at most 63 characters, found: 64"
        );
        // A `$` is refused only where the namespace would be created.
        assert_eq!(refused("$x", find), "");
        assert_eq!(
            refused("$x", doc! {"create": "c"}),
            "Invalid namespace: $x.c"
        );
        assert_eq!(refused("ok_name-1", doc! {"create": "c"}), "");
    }

    #[test]
    fn create_options_are_parsed_before_anything_is_created() {
        let code = |d: Document| create(&d).err().map(|e| e.code);
        assert_eq!(code(doc! {"create": "c", "validationLevel": 1}), Some(14));
        assert_eq!(
            code(doc! {"create": "c", "changeStreamPreAndPostImages": {}}),
            Some(40414)
        );
        assert_eq!(
            code(doc! {"create": "c", "changeStreamPreAndPostImages": {"enabled": 1}}),
            Some(14)
        );
        assert_eq!(code(doc! {"create": "c", "autoIndexId": true}), Some(40415));
        assert_eq!(
            code(doc! {"create": "c", "clusteredIndex": true}),
            Some(5_979_703)
        );
        // The engines are checked with the storage's own configuration
        // check (`admin::create_storage_engines_problem`).
        assert_eq!(
            code(doc! {"create": "c", "storageEngine": {"nope": {}}}),
            None
        );
        assert_eq!(
            code(doc! {"create": "c", "indexOptionDefaults": {"foo": 1}}),
            Some(40415)
        );
        assert_eq!(
            code(doc! {"create": "c", "indexOptionDefaults": {"storageEngine": 1}}),
            Some(14)
        );
        assert_eq!(
            code(doc! {"create": "c", "changeStreamPreAndPostImages": {"enabled": true}}),
            None
        );
    }

    #[test]
    fn coll_mod_index_fields_are_typed_in_order() {
        let first = |index: Document| {
            coll_mod_index_fields(&doc! {"collMod": "c", "index": index})
                .err()
                .map(|e| e.errmsg)
        };
        assert_eq!(
            first(doc! {"name": "a", "hidden": 1.5, "keyPattern": Bson::Null}),
            None
        );
        assert_eq!(
            first(doc! {"hidden": "x", "name": 5}).as_deref(),
            Some(
                "BSON field 'collMod.index.hidden' is the wrong type 'string', expected types \
                 '[double, long, int, bool, decimal]'"
            )
        );
        assert_eq!(
            first(doc! {"name": 5, "foo": 1}).as_deref(),
            Some("BSON field 'collMod.index.name' is the wrong type 'int', expected type 'string'")
        );
        assert_eq!(
            first(doc! {"foo": 1, "name": 5}).as_deref(),
            Some("BSON field 'collMod.index.foo' is an unknown field.")
        );
        assert_eq!(
            first(doc! {"keyPattern": [1]}).as_deref(),
            Some(
                "BSON field 'collMod.index.keyPattern' is the wrong type 'array', expected type \
                 'object'"
            )
        );
    }
}
