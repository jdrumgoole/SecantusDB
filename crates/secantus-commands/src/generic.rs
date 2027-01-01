//! The fields every command takes, checked the way mongod's parser checks them.
//!
//! Measured on mongod 8.2.11 with `tools/probes/diagnostic_commands.py`
//! (2026-10-13). Before this, a wrong-typed `$readPreference`, `$clusterTime`
//! or `apiStrict` was read as absent, and a command given a field it does not
//! have (`{ping: 1, bogus: 1}`) ran as though the field were not there.
//!
//! mongod checks these options in two steps, and so does this module
//! (measured 2027-01-01, every option alone and in pairs, on 107 commands):
//!
//! - [`check`]: each field's own shape, in the order the fields were sent.
//!   It runs for every command, `hello` included, and for a command inside
//!   an `explain`. A command refused here never ran: it is not logged.
//! - [`before_auth`] and [`after_auth`]: what the fields mean together, and
//!   what this server cannot do for them, in one fixed order. Only the
//!   command the client sent is checked, not the one an `explain` explains,
//!   and a refusal here is logged as an operation.
//!
//! Most commands refuse a field they do not know (40415). Some do not
//! (`hello`, `serverStatus`, `validate`, ...). The strict ones are listed
//! here by name, so a command nobody measured stays loose.

use bson::{Bson, Document};
use secantus_core::query::bson_type_name;

use crate::{CommandContext, CommandError};

/// The fields mongod's parser takes on any command (`ping` given each name in
/// turn, 8.2.11). `$db` is the wire's own.
pub(crate) const GENERIC: &[&str] = &[
    "$audit",
    "$client",
    "$clusterTime",
    "$configServerState",
    "$configTime",
    "$db",
    "$oplogQueryData",
    "$queryOptions",
    "$readPreference",
    "$replData",
    "$topologyTime",
    "allowImplicitCollectionCreation",
    "apiDeprecationErrors",
    "apiStrict",
    "apiVersion",
    "autocommit",
    "clientOperationKey",
    "comment",
    "coordinator",
    "databaseVersion",
    "expectPrefix",
    "help",
    "lsid",
    "maxTimeMS",
    "maxTimeMSOpOnly",
    "mayBypassWriteBlocking",
    "rawData",
    "readConcern",
    "requestGossipRoutingCache",
    "shardVersion",
    "startOrContinueTransaction",
    "startTransaction",
    "stmtId",
    "tracking_info",
    "txnNumber",
    "txnRetryCounter",
    "usesDefaultMaxTimeMS",
    "versionContext",
    "writeConcern",
];

/// Commands measured to refuse a `$`-field they do not know. Their own
/// handlers already refuse an unknown plain field, or `OWN_FIELDS` does.
const STRICT: &[&str] = &[
    "abortTransaction",
    "aggregate",
    "autoCompact",
    "buildinfo",
    "buildInfo",
    "bulkWrite",
    "collMod",
    "collstats",
    "collStats",
    "commitTransaction",
    "compact",
    "connectionStatus",
    "count",
    "create",
    "createIndexes",
    "createRole",
    "createSearchIndexes",
    "createUser",
    "dataSize",
    "datasize",
    "dbstats",
    "dbStats",
    "delete",
    "deleteIndexes",
    "distinct",
    "drop",
    "dropAllRolesFromDatabase",
    "dropAllUsersFromDatabase",
    "dropConnections",
    "dropDatabase",
    "dropIndexes",
    "dropRole",
    "dropSearchIndex",
    "dropUser",
    "endSessions",
    "explain",
    "features",
    "find",
    "findAndModify",
    "findandmodify",
    "fsync",
    "getCmdLineOpts",
    "getDefaultRWConcern",
    "getLog",
    "getMore",
    "grantPrivilegesToRole",
    "grantRolesToRole",
    "grantRolesToUser",
    "hostInfo",
    "insert",
    "invalidateUserCache",
    "killCursors",
    "listCollections",
    "listDatabases",
    "listIndexes",
    "listSearchIndexes",
    "lockInfo",
    "logout",
    "mapreduce",
    "mapReduce",
    "ping",
    "profile",
    "refreshSessions",
    "releaseMemory",
    "removeQuerySettings",
    "renameCollection",
    "revokePrivilegesFromRole",
    "revokeRolesFromRole",
    "revokeRolesFromUser",
    "rolesInfo",
    "rotateCertificates",
    "setDefaultRWConcern",
    "setQuerySettings",
    "setUserWriteBlockMode",
    "update",
    "updateRole",
    "updateSearchIndex",
    "updateUser",
    "usersInfo",
    "validateDBMetadata",
];

/// The whole field list of the strict commands whose handlers do not check
/// it themselves (each name sent to mongod with a value no field takes).
fn own_fields(command: &str) -> Option<&'static [&'static str]> {
    Some(match command {
        "ping"
        | "buildInfo"
        | "buildinfo"
        | "hostInfo"
        | "getLog"
        | "getCmdLineOpts"
        | "logout"
        | "endSessions"
        | "refreshSessions"
        | "releaseMemory"
        | "lockInfo"
        | "invalidateUserCache" => &[],
        "killCursors" => &["cursors"],
        "commitTransaction" => &["recoveryToken", "commitTimestamp"],
        "abortTransaction" => &["recoveryToken"],
        "setDefaultRWConcern" => &["defaultReadConcern", "defaultWriteConcern"],
        "setQuerySettings" => &["settings"],
        "removeQuerySettings" => &[],
        "setUserWriteBlockMode" => &["global", "reason"],
        "createSearchIndexes" => &["indexes"],
        "updateSearchIndex" => &["id", "name", "definition"],
        "dropSearchIndex" | "listSearchIndexes" => &["id", "name"],
        "explain" => &["verbosity"],
        "getDefaultRWConcern" => &["inMemory"],
        "dropConnections" => &["hostAndPort"],
        "rotateCertificates" => &["message"],
        "connectionStatus" => &["showPrivileges"],
        "fsync" => &["lock", "fsyncLockAcquisitionTimeoutMillis"],
        "profile" => &["slowms", "sampleRate", "filter"],
        "usersInfo" => &[
            "showCredentials",
            "showCustomData",
            "showPrivileges",
            "showAuthenticationRestrictions",
            "filter",
        ],
        "rolesInfo" => &[
            "showPrivileges",
            "showBuiltinRoles",
            "showAuthenticationRestrictions",
        ],
        "dataSize" | "datasize" => &["keyPattern", "min", "max", "estimate"],
        "features" => &["oidReset"],
        "createIndexes" => &[
            "v",
            "indexes",
            "ignoreUnknownIndexOptions",
            "commitQuorum",
            "returnOnStart",
            "collectionUUID",
        ],
        "dropIndexes" | "deleteIndexes" => &["index", "collectionUUID"],
        "mapReduce" | "mapreduce" => &[
            "map",
            "reduce",
            "out",
            "query",
            "sort",
            "collation",
            "limit",
            "finalize",
            "scope",
            "jsMode",
            "verbose",
            "bypassDocumentValidation",
        ],
        "find" => crate::find::FIND_FIELDS,
        "distinct" => crate::distinct::DISTINCT_FIELDS,
        "count" => crate::crud::COUNT_FIELDS,
        "collMod" => crate::admin::COLLMOD_FIELDS,
        "collStats" | "collstats" => &["scale", "verbose"],
        "create" => crate::admin::CREATE_KNOWN_OPTIONS,
        "drop" => &["dropSystemBucketsCollection"],
        "listIndexes" => &["cursor", "includeBuildUUIDs", "includeIndexBuildInfo"],
        "renameCollection" => &["to", "dropTarget", "stayTemp"],
        "compact" => &["force", "freeSpaceTargetMB", "dryRun"],
        "autoCompact" => &["freeSpaceTargetMB", "runOnce"],
        _ => return None,
    })
}

/// A strict command's own field, checked where mongod's parser checks it:
/// in the order the fields were sent, among the unknown-field checks. Only
/// the commands whose handlers rely on this are listed; a null never gets
/// here (it is an absent field).
fn own_field(command: &str, key: &str, value: &Bson) -> Result<(), CommandError> {
    if matches!(command, "mapReduce" | "mapreduce") {
        return crate::mapreduce::field(key, value);
    }
    let typed = |fits: bool, expected: &str| {
        if fits {
            return Ok(());
        }
        Err(wrong_type(&format!("{command}.{key}"), value, expected))
    };
    match (command, key) {
        ("compact", "force" | "dryRun")
        | ("autoCompact", "runOnce")
        | ("setUserWriteBlockMode", "global") => {
            typed(matches!(value, Bson::Boolean(_)), "type 'bool'")
        }
        ("commitTransaction" | "abortTransaction", "recoveryToken")
        | ("updateSearchIndex", "definition") => {
            typed(matches!(value, Bson::Document(_)), "type 'object'")
        }
        // What is inside is looked at with the field, ahead of those after it.
        ("setDefaultRWConcern", "defaultReadConcern" | "defaultWriteConcern") => {
            match value {
                // That it names `w` is checked once every field is read.
                Bson::Document(wc) if key == "defaultWriteConcern" => {
                    crate::rwconcern::parse_write_concern(wc).map(drop)
                }
                _ => {
                    let mut one = Document::new();
                    one.insert(key, value.clone());
                    crate::rwconcern::parse_defaults(&one).map(drop)
                }
            }
        }
        ("setQuerySettings", "settings") => {
            crate::query_settings::parse_settings(Some(value)).map(drop)
        }
        ("dropConnections", "hostAndPort") => {
            let mut one = Document::new();
            one.insert(key, value.clone());
            crate::misc_admin::parse_drop_connections(&one)
        }
        ("createSearchIndexes", "indexes") => search_indexes(value),
        ("profile", "filter")
            if !matches!(value, Bson::Document(_)) && value.as_str() != Some("unset") =>
        {
            Err(CommandError::new(
                2,
                "BadValue",
                "Expected an object, or the string 'unset'.",
            ))
        }
        ("create", _) => crate::ddl_checks::create_field(key, value),
        ("commitTransaction", "commitTimestamp") => {
            typed(matches!(value, Bson::Timestamp(_)), "type 'timestamp'")
        }
        ("updateSearchIndex" | "dropSearchIndex" | "listSearchIndexes", "id" | "name") => {
            typed(matches!(value, Bson::String(_)), "type 'string'")
        }
        ("compact" | "autoCompact", "freeSpaceTargetMB") => {
            free_space_target_mb(command, value).map(|_| ())
        }
        ("collStats" | "collstats", "verbose") => match value {
            Bson::Boolean(_) => Ok(()),
            _ => Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "Field 'verbose' should be a boolean value, but found: {}",
                    bson_type_name(value)
                ),
            )),
        },
        ("collStats" | "collstats", "scale") => match crate::cluster_params::safe_int64(value) {
            Some(n) if n < 1 => Err(CommandError::new(
                2,
                "BadValue",
                format!("BSON field 'scale' value must be >= 1, actual value '{n}'"),
            )),
            Some(_) => Ok(()),
            None => Err(wrong_type(
                "collStats.scale",
                value,
                "types '[decimal, int, long, double]'",
            )),
        },
        ("createIndexes", "commitQuorum") => commit_quorum(value).map(|_| ()),
        ("fsync", "lock") => typed(
            matches!(value, Bson::Boolean(_)) || crate::cluster_params::safe_int64(value).is_some(),
            "types '[long, int, decimal, double, bool]'",
        ),
        ("renameCollection", "to") => typed(matches!(value, Bson::String(_)), "type 'string'"),
        ("renameCollection", "stayTemp") => typed(matches!(value, Bson::Boolean(_)), "type 'bool'"),
        ("renameCollection", "dropTarget") => match value {
            Bson::Boolean(_) => Ok(()),
            Bson::Binary(_) => uuid("renameCollection.dropTarget", value).map(|_| ()),
            _ => typed(false, "types '[bool, binData]'"),
        },
        ("distinct", "key") => {
            distinct_field(key, value, matches!(value, Bson::String(_)), "string")
        }
        ("distinct", "query" | "collation") => {
            distinct_field(key, value, matches!(value, Bson::Document(_)), "object")
        }
        ("distinct", "hint") if !matches!(value, Bson::String(_) | Bson::Document(_)) => Err(
            CommandError::new(9, "FailedToParse", "Hint must be a string or an object"),
        ),
        _ => Ok(()),
    }
}

/// A field of `distinct`, whose parser calls itself by another name.
/// `createSearchIndexes`' `indexes`, each entry's fields with it.
fn search_indexes(value: &Bson) -> Result<(), CommandError> {
    const PATH: &str = "createSearchIndexes.indexes";
    let Bson::Array(indexes) = value else {
        return Err(wrong_type(PATH, value, "type 'array'"));
    };
    for (i, index) in indexes.iter().enumerate() {
        let Bson::Document(index) = index else {
            return Err(wrong_type(&format!("{PATH}.{i}"), index, "type 'object'"));
        };
        for (key, value) in index {
            let (fits, expected) = match key.as_str() {
                "definition" => (matches!(value, Bson::Document(_)), "type 'object'"),
                "name" | "type" => (matches!(value, Bson::String(_)), "type 'string'"),
                _ => return Err(unknown(&format!("{PATH}.{key}"))),
            };
            if !fits && *value != Bson::Null {
                return Err(wrong_type(&format!("{PATH}.{key}"), value, expected));
            }
        }
        if given(index, "definition").is_none() {
            return Err(missing(&format!("{PATH}.definition")));
        }
    }
    Ok(())
}

fn distinct_field(key: &str, value: &Bson, fits: bool, expected: &str) -> Result<(), CommandError> {
    if fits {
        return Ok(());
    }
    Err(wrong_type(
        &format!("distinctCommandRequest.{key}"),
        value,
        &format!("type '{expected}'"),
    ))
}

/// `createIndexes`' `commitQuorum` as mongod parses it: a mode's name or a
/// number of members, truncated (measured 8.2.11).
pub(crate) fn commit_quorum(value: &Bson) -> Result<Bson, CommandError> {
    let bad = |why: &str| Err(CommandError::new(9, "FailedToParse", why));
    if let Bson::String(mode) = value {
        return match mode.as_str() {
            "" => bad("commitQuorum can't be an empty string"),
            _ => Ok(value.clone()),
        };
    }
    match crate::cluster_params::safe_int64(value) {
        Some(n @ 0..=50) => Ok(Bson::Int32(n as i32)),
        Some(_) => bad("commitQuorum has to be a non-negative number and not greater than 50"),
        None => Err(wrong_type(
            "createIndexes.commitQuorum",
            value,
            "types '[string, double, int, long, decimal]'",
        )),
    }
}

/// `freeSpaceTargetMB`, a `safeInt64` of at least 1, as mongod parses it for
/// `compact` and `autoCompact`: any number, a double truncated and NaN 0
/// (measured 8.2.11).
pub(crate) fn free_space_target_mb(command: &str, value: &Bson) -> Result<i64, CommandError> {
    let Some(n) = crate::cluster_params::safe_int64(value) else {
        return Err(wrong_type(
            &format!("{command}.freeSpaceTargetMB"),
            value,
            "types '[int, decimal, double, long]'",
        ));
    };
    if n < 1 {
        return Err(CommandError::new(
            2,
            "BadValue",
            format!("BSON field 'freeSpaceTargetMB' value must be >= 1, actual value '{n}'"),
        ));
    }
    Ok(n)
}

/// The name mongod's parser gives a command in a message about its fields.
pub(crate) fn struct_name(command: &str) -> &str {
    match command {
        "find" => "FindCommandRequest",
        "buildinfo" => "buildInfo",
        "collstats" => "collStats",
        "datasize" => "dataSize",
        "dbstats" => "dbStats",
        "findandmodify" => "findAndModify",
        "deleteIndexes" => "dropIndexes",
        "mapreduce" => "mapReduce",
        other => other,
    }
}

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

/// The options that are bools and nothing else, a null included, and the
/// commands that take each. `rawData` is every command's.
fn strict_bool(key: &str) -> Option<&'static [&'static str]> {
    Some(match key {
        "includeQueryStatsMetrics" => &["aggregate", "count", "distinct", "find", "getMore"],
        "mirrored" => &["count", "distinct", "find"],
        "isTimeseriesNamespace" => &[
            "createIndexes",
            "delete",
            "dropIndexes",
            "findAndModify",
            "insert",
            "listIndexes",
            "update",
        ],
        "bypassEmptyTsReplacement" => &["bulkWrite", "delete", "findAndModify", "insert", "update"],
        _ => return None,
    })
}

/// Whether [`check`] settles `key` for every command, so that a command's
/// own parser passes over it: a generic field, or one only some commands
/// take.
pub(crate) fn is_settled(key: &str) -> bool {
    GENERIC.contains(&key)
        || strict_bool(key).is_some()
        || matches!(
            key,
            "collectionUUID" | "encryptionInformation" | "sampleId" | "stmtIds"
        )
}

/// The commands whose own fields mongod reads only when they run: until then
/// it has looked at the fields every command takes, and nothing else.
fn parses_late(command: &str) -> bool {
    matches!(
        command,
        "compact" | "distinct" | "getLog" | "mapReduce" | "mapreduce" | "profile"
    )
}

/// Check the shape of every option of `doc`, in the order they were sent,
/// and that a strict command was given no field it does not know. An error
/// comes with the position of the field it is about. The fields of a command
/// that [`parses_late`] are left to [`check_late`].
pub(crate) fn check(doc: &Document, command: &str) -> Result<(), (usize, CommandError)> {
    let late = parses_late(command);
    check_fields(doc, command, |key| !late || GENERIC.contains(&key))
}

/// [`check`], and [`check_late`] with it: an explained command is parsed in
/// one go.
pub(crate) fn check_explained(doc: &Document, command: &str) -> Result<(), (usize, CommandError)> {
    // What every command takes is read first there too.
    if parses_late(command) {
        check(doc, command)?;
    }
    check_fields(doc, command, |_| true).map_err(|(at, e)| (at, from_raw_data(doc, command, e)))
}

/// `distinct` reads its fields from under `rawData` when that is asked for.
fn from_raw_data(doc: &Document, command: &str, mut e: CommandError) -> CommandError {
    if command == "distinct" && matches!(e.code, 14 | 40415) && asks_for_raw_data(doc) {
        e.errmsg = e.errmsg.replacen("distinctCommandRequest", "rawData", 1);
    }
    e
}

/// The fields of a command that [`parses_late`], checked as it runs.
pub(crate) fn check_late(doc: &Document, command: &str) -> Result<(), CommandError> {
    if !parses_late(command) {
        return Ok(());
    }
    check_fields(doc, command, |key| !GENERIC.contains(&key))
        .map_err(|(_, e)| from_raw_data(doc, command, e))?;
    if command == "distinct" {
        crate::distinct::key_of(doc)?;
    }
    Ok(())
}

fn check_fields(
    doc: &Document,
    command: &str,
    wanted: impl Fn(&str) -> bool,
) -> Result<(), (usize, CommandError)> {
    for (i, (key, value)) in doc.iter().enumerate().skip(1) {
        if wanted(key) {
            field(command, key, value).map_err(|e| (i, e))?;
        }
    }
    // `autoCompact`'s parameter is its on/off switch, and is looked at once
    // the fields after it are fine.
    if command == "autoCompact" {
        let refused = match doc.values().next() {
            Some(Bson::Boolean(_)) | None => return Ok(()),
            Some(Bson::Null) => missing("autoCompact.autoCompact"),
            Some(v) => wrong_type("autoCompact.autoCompact", v, "type 'bool'"),
        };
        return Err((doc.len(), refused));
    }
    if matches!(command, "mapReduce" | "mapreduce") && wanted("map") {
        for required in ["map", "out", "reduce"] {
            if !doc.contains_key(required) {
                return Err((doc.len(), missing(&format!("mapReduce.{required}"))));
            }
        }
    }
    Ok(())
}

/// Whether `e` is about one field that was sent, and mongod would report it
/// on reaching that field: a wrong type, an unknown name or a value out of
/// its range. Some commands look at their own argument, the first field,
/// once the others are fine, and an `explain` at the command it explains.
fn about_a_field(e: &CommandError, command: &str) -> bool {
    let argument = match struct_name(command) {
        "explain" => return e.errmsg.contains("'explain.verbosity'"),
        c @ ("dataSize"
        | "endSessions"
        | "getMore"
        | "refreshSessions"
        | "releaseMemory"
        | "removeQuerySettings"
        | "renameCollection"
        | "setClusterParameter"
        | "setQuerySettings") => format!("BSON field '{c}.{c}"),
        _ => String::new(),
    };
    let own = !argument.is_empty() && e.errmsg.starts_with(&argument);
    // A field missing from inside one that was sent; one the command itself
    // wants may yet follow.
    let missing_inside = e.code == 40414
        && e.errmsg
            .split('\'')
            .nth(1)
            .is_some_and(|path| path.split('.').count() > 2);
    // A field's own refusals that do not name it.
    let worded = [
        "Hint must be a string or an object",
        "Update argument must be either an object or an array",
        "The limit field in delete objects must be 0 or 1",
        "limit value is not a valid number",
        "'viewOn' cannot be empty",
        "Role name must be either",
        "RoleName must contain",
        "BSON field 'OpTimeBase.ts' is missing",
    ]
    .iter()
    .any(|m| e.errmsg.starts_with(m))
        // There it is the command's own argument, read last.
        && !(command == "rolesInfo" && e.errmsg.starts_with("Role"));
    let of_a_field = matches!(e.code, 14 | 10065 | 40415)
        || worded
        || missing_inside
        || e.code == 2
            && (e.errmsg.starts_with("BSON field '") || e.errmsg.starts_with("Enumeration value"));
    of_a_field && !own
}

/// A command's own parser, `parse`, as mongod's reads the fields: where
/// more than one is wrong, the one sent first is reported.
pub(crate) fn in_order_sent(
    doc: &Document,
    command: &str,
    parse: impl Fn(&Document) -> Result<(), CommandError>,
) -> Result<(), CommandError> {
    let Err(refused) = parse(doc) else {
        return Ok(());
    };
    let mut sent = Document::new();
    for (i, (key, value)) in doc.iter().enumerate() {
        sent.insert(key.clone(), value.clone());
        if i == 0 || i + 1 == doc.len() {
            continue;
        }
        if let Err(e) = parse(&sent) {
            if about_a_field(&e, command) {
                return Err(e);
            }
        }
    }
    Err(refused)
}

/// The error mongod answers for a command refused by [`check`] at field
/// `at`: a command's own parser walks the same fields, so one of its own
/// that is wrong and was sent earlier is the one reported. `parse` is that
/// parser, given the fields sent before the refused one.
pub(crate) fn first_refusal(
    doc: &Document,
    command: &str,
    (at, refused): (usize, CommandError),
    parse: impl Fn(&Document) -> Result<(), CommandError>,
) -> CommandError {
    let before: Document = doc
        .iter()
        .take(at)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    match in_order_sent(&before, command, parse) {
        // Only what is wrong with a field that was sent: a required one may
        // yet follow.
        Err(e) if about_a_field(&e, command) => e,
        _ => refused,
    }
}

fn field(command: &str, key: &str, value: &Bson) -> Result<(), CommandError> {
    let name = struct_name(command);
    let canonical = if command == "find" { command } else { name };
    // `listCommands` is parsed as nothing but the fields every command takes.
    let name = match name {
        "listCommands" => "GenericArguments",
        name => name,
    };
    let strict = STRICT.contains(&command) || STRICT.contains(&name);
    let path = || format!("{name}.{key}");
    let wrong = |expected: &str| Err(wrong_type(&path(), value, expected));
    // `distinct`'s parser calls itself by another name for its own fields.
    let owner = if command == "distinct" {
        "distinctCommandRequest"
    } else {
        name
    };
    let own_path = || format!("{owner}.{key}");
    let unknown_here = || Err(unknown(&own_path()));
    let takes = match key {
        "encryptionInformation" => Some(
            &[
                "aggregate",
                "count",
                "delete",
                "find",
                "findAndModify",
                "insert",
                "update",
            ][..],
        ),
        "stmtIds" => Some(&["bulkWrite", "delete", "insert", "update"][..]),
        "sampleId" => Some(&["aggregate", "count", "distinct", "find", "findAndModify"][..]),
        "collectionUUID" => Some(
            &[
                "aggregate",
                "collMod",
                "createIndexes",
                "delete",
                "drop",
                "dropIndexes",
                "find",
                "insert",
                "renameCollection",
                "update",
            ][..],
        ),
        _ => strict_bool(key),
    };
    if let Some(commands) = takes {
        if !commands.contains(&canonical) {
            return if strict { unknown_here() } else { Ok(()) };
        }
    }
    if key == "rawData" || strict_bool(key).is_some() {
        return match value {
            Bson::Boolean(_) => Ok(()),
            v => Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "Field '{key}' should be a boolean value, but found: {}",
                    bson_type_name(v)
                ),
            )),
        };
    }
    if key == "shardVersion" {
        return shard_version(value);
    }
    if !is_settled(key) {
        if own_fields(command).is_some_and(|fields| !fields.contains(&key))
            || (strict && key.starts_with('$'))
        {
            return unknown_here();
        }
        return match value {
            // These take no null for some of their fields.
            Bson::Null
                if !matches!(
                    (name, key),
                    ("mapReduce", _)
                        | ("create", "clusteredIndex")
                        | ("collStats", "verbose")
                        | ("renameCollection", "dropTarget")
                ) =>
            {
                Ok(())
            }
            v => own_field(command, key, v),
        };
    }
    // A null is an absent field to this parser, for the rest of them.
    if matches!(value, Bson::Null) {
        return Ok(());
    }
    match (key, value) {
        (
            "allowImplicitCollectionCreation"
            | "apiDeprecationErrors"
            | "apiStrict"
            | "autocommit"
            | "coordinator"
            | "expectPrefix"
            | "help"
            | "mayBypassWriteBlocking"
            | "startOrContinueTransaction"
            | "startTransaction"
            | "usesDefaultMaxTimeMS",
            v,
        ) => match v {
            Bson::Boolean(_) => Ok(()),
            _ => wrong("type 'bool'"),
        },
        ("apiVersion", v) => match v {
            Bson::String(_) => Ok(()),
            _ => wrong("type 'string'"),
        },
        ("txnNumber", v) => match v {
            Bson::Int64(_) => Ok(()),
            _ => wrong("type 'long'"),
        },
        ("txnRetryCounter", v) => match v {
            Bson::Int32(_) => Ok(()),
            _ => wrong("type 'int'"),
        },
        ("$configTime" | "$topologyTime", v) => match v {
            Bson::Timestamp(_) => Ok(()),
            _ => wrong("type 'timestamp'"),
        },
        ("requestGossipRoutingCache", v) => match v {
            Bson::Array(_) => Ok(()),
            _ => wrong("type 'array'"),
        },
        ("clientOperationKey", v) => uuid(&path(), v).map(drop),
        ("collectionUUID" | "sampleId", v) => uuid(&own_path(), v).map(drop),
        // Any command takes a `stmtId`; these are the ones that read it.
        ("stmtId", v) => match v {
            Bson::Int32(_) => Ok(()),
            _ if matches!(
                canonical,
                "aggregate" | "bulkWrite" | "delete" | "findAndModify" | "insert" | "update"
            ) =>
            {
                wrong("type 'int'")
            }
            _ => Ok(()),
        },
        ("stmtIds", v) => match v {
            Bson::Array(ids) => ids.iter().enumerate().try_for_each(|(i, id)| match id {
                Bson::Null | Bson::Int32(_) => Ok(()),
                other => Err(wrong_type(&format!("{}.{i}", path()), other, "type 'int'")),
            }),
            _ => wrong("type 'array'"),
        },
        ("maxTimeMS" | "maxTimeMSOpOnly", v) => {
            let command = if name == "GenericArguments" {
                name
            } else {
                command
            };
            crate::argtypes::max_time_ms(key, v, command)
        }
        (
            "$audit"
            | "$client"
            | "$clusterTime"
            | "$configServerState"
            | "$queryOptions"
            | "$readPreference"
            | "databaseVersion"
            | "encryptionInformation"
            | "lsid"
            | "readConcern"
            | "tracking_info"
            | "versionContext"
            | "writeConcern",
            v,
        ) => match v {
            Bson::Document(d) => match key {
                "$audit" => audit(d, &path()),
                "$clusterTime" => cluster_time(d, &path()),
                "$readPreference" => read_preference(d),
                "databaseVersion" => database_version(d),
                "encryptionInformation" => encryption_information(d, &path(), canonical),
                "lsid" => crate::session::session_shape(d, &path()).map(drop),
                "readConcern" => crate::parse_read_concern(d),
                "versionContext" => version_context(d),
                "writeConcern" => crate::parse_write_concern(d),
                _ => Ok(()),
            },
            _ => wrong("type 'object'"),
        },
        _ => Ok(()),
    }
}

/// The 16 bytes of a UUID field.
pub(crate) fn uuid<'a>(path: &str, value: &'a Bson) -> Result<&'a [u8], CommandError> {
    let Bson::Binary(bin) = value else {
        return Err(wrong_type(path, value, "type 'binData'"));
    };
    if bin.subtype != bson::spec::BinarySubtype::Uuid {
        return Err(CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field '{path}' is the wrong binData type '{}', expected type 'UUID'",
                crate::session::binary_subtype_name(bin.subtype)
            ),
        ));
    }
    if bin.bytes.len() != 16 {
        return Err(CommandError::new(
            207,
            "InvalidUUID",
            "uuid must be a 16-byte binary field with UUID (4) subtype",
        ));
    }
    Ok(&bin.bytes)
}

fn cluster_time(time: &Document, path: &str) -> Result<(), CommandError> {
    for (key, value) in time {
        match (key.as_str(), value) {
            ("clusterTime", Bson::Timestamp(_)) | ("signature", Bson::Document(_)) => {}
            ("clusterTime", v) => {
                return Err(wrong_type(
                    &format!("{path}.clusterTime"),
                    v,
                    "type 'timestamp'",
                ))
            }
            ("signature", v) => {
                return Err(wrong_type(&format!("{path}.signature"), v, "type 'object'"))
            }
            _ => {}
        }
    }
    if !time.contains_key("clusterTime") {
        return Err(missing(&format!("{path}.clusterTime")));
    }
    Ok(())
}

/// A `shardVersion`, which is no option of a server that is no shard: its
/// shape is checked, and then it is refused when the command runs. An array
/// is read as the document it is in BSON.
fn shard_version(value: &Bson) -> Result<(), CommandError> {
    let empty = Document::new();
    let version = match value {
        Bson::Document(d) => d,
        Bson::Array(_) => &empty,
        _ => {
            return Err(CommandError::new(
                10065,
                "Location10065",
                "invalid parameter: expected an object (shardVersion)",
            ))
        }
    };
    for (key, value) in version {
        match (key.as_str(), value) {
            ("e", Bson::ObjectId(_)) | ("t" | "v", Bson::Timestamp(_)) => {}
            ("e", v) => return Err(wrong_type("ShardVersion.e", v, "type 'objectId'")),
            ("t" | "v", v) => {
                return Err(wrong_type(
                    &format!("ShardVersion.{key}"),
                    v,
                    "type 'timestamp'",
                ))
            }
            _ => {}
        }
    }
    match ["e", "t", "v"].iter().find(|k| !version.contains_key(*k)) {
        Some(key) => Err(missing(&format!("ShardVersion.{key}"))),
        None => Ok(()),
    }
}

fn database_version(version: &Document) -> Result<(), CommandError> {
    for (key, value) in version {
        match (key.as_str(), value) {
            ("lastMod", Bson::Int32(_)) | ("timestamp", Bson::Timestamp(_)) | (_, Bson::Null) => {}
            ("lastMod", v) => return Err(wrong_type("DatabaseVersion.lastMod", v, "type 'int'")),
            ("timestamp", v) => {
                return Err(wrong_type(
                    "DatabaseVersion.timestamp",
                    v,
                    "type 'timestamp'",
                ))
            }
            ("uuid", v) => {
                uuid("DatabaseVersion.uuid", v)?;
            }
            _ => {}
        }
    }
    for key in ["lastMod", "timestamp"] {
        if matches!(version.get(key), None | Some(Bson::Null)) {
            return Err(missing(&format!("DatabaseVersion.{key}")));
        }
    }
    Ok(())
}

fn version_context(context: &Document) -> Result<(), CommandError> {
    const VERSIONS: [&str; 8] = [
        "8.2",
        "8.1",
        "8.0",
        "upgrading from 8.0 to 8.2",
        "downgrading from 8.2 to 8.0",
        "upgrading from 8.1 to 8.2",
        "downgrading from 8.2 to 8.1",
        "upgrading from 8.0 to 8.1",
    ];
    match context.get("OFCV") {
        None | Some(Bson::Null) => Ok(()),
        Some(Bson::String(v)) if VERSIONS.contains(&v.as_str()) => Ok(()),
        Some(Bson::String(v)) => Err(CommandError::new(
            2,
            "BadValue",
            format!(
                "Invalid feature compatibility version value '{v}'. Expected one of the \
                 following versions: ''{}'",
                VERSIONS.join("', '")
            ),
        )),
        Some(v) => Err(wrong_type(
            "VersionContextMetadata.OFCV",
            v,
            "type 'string'",
        )),
    }
}

/// The user and roles a router names for the audit log. This server keeps
/// no such log, so a well-formed one changes nothing.
fn audit(audit: &Document, path: &str) -> Result<(), CommandError> {
    for (key, value) in audit {
        match (key.as_str(), value) {
            ("$impersonatedRoles", Bson::Null) => {}
            ("$impersonatedRoles", Bson::Array(roles)) => {
                for role in roles {
                    principal(role, "RoleName", "role")?;
                }
            }
            ("$impersonatedRoles", v) => {
                return Err(wrong_type(
                    &format!("{path}.$impersonatedRoles"),
                    v,
                    "type 'array'",
                ))
            }
            ("$impersonatedUser", v) => principal(v, "UserName", "user")?,
            _ => return Err(unknown(&format!("{path}.{key}"))),
        }
    }
    if matches!(audit.get("$impersonatedRoles"), None | Some(Bson::Null)) {
        return Err(missing(&format!("{path}.$impersonatedRoles")));
    }
    Ok(())
}

/// A user or a role as the audit field names one: `"db.name"`, or a
/// document of the two.
fn principal(value: &Bson, what: &str, name: &str) -> Result<(), CommandError> {
    let bad = |message: String| {
        Err(CommandError::new(
            2,
            "BadValue",
            format!("{what} {message}"),
        ))
    };
    match value {
        Bson::String(s) if s.contains('.') => Ok(()),
        Bson::String(_) => bad(format!("must contain a '.' separated database.{name} pair")),
        Bson::Document(d) => {
            if let Some(key) = d.keys().find(|k| *k != name && *k != "db") {
                return bad(format!("contains an unknown field named: '{key}"));
            }
            for key in [name, "db"] {
                match d.get(key) {
                    Some(Bson::String(_)) => {}
                    None => return bad(format!("must contain a field named: {key}")),
                    Some(v) => {
                        return bad(format!(
                            "must contain a string field named: {key}. But, has type {}",
                            bson_type_name(v)
                        ))
                    }
                }
            }
            Ok(())
        }
        _ => bad("must be either a string or an object".into()),
    }
}

fn encryption_information(info: &Document, path: &str, command: &str) -> Result<(), CommandError> {
    for (key, value) in info {
        match (key.as_str(), value) {
            (_, Bson::Null) => {}
            ("schema", Bson::Document(_)) => {}
            ("schema", v) => return Err(wrong_type(&format!("{path}.schema"), v, "type 'object'")),
            ("type", Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)) => {}
            ("type", v) => {
                return Err(wrong_type(
                    &format!("{path}.type"),
                    v,
                    "types '[decimal, int, long, double]'",
                ))
            }
            _ => return Err(unknown(&format!("{path}.{key}"))),
        }
    }
    let Ok(schema) = info.get_document("schema") else {
        return Err(missing(&format!("{path}.schema")));
    };
    // The commands that read through the schema look at its first entry; an
    // aggregation of no stages has nothing to read.
    let unreadable = match schema.values().next() {
        Some(Bson::Document(_)) => false,
        Some(_) => matches!(command, "aggregate" | "count" | "find" | "findAndModify"),
        None => matches!(command, "count" | "find" | "findAndModify"),
    };
    if unreadable {
        return Err(CommandError::new(
            6371205,
            "Location6371205",
            "Expected an object for schema in EncryptionInformation",
        ));
    }
    Ok(())
}

fn invalid_options(message: &str) -> CommandError {
    CommandError::new(72, "InvalidOptions", message)
}

fn not_a_shard(message: &str) -> CommandError {
    CommandError::new(203, "ShardingStateNotInitialized", message)
}

fn given<'a>(doc: &'a Document, key: &str) -> Option<&'a Bson> {
    doc.get(key).filter(|v| !matches!(v, Bson::Null))
}

/// What mongod checks of a parsed command's options before it asks who sent
/// it, in its order (and before a `failCommand` fail point).
pub(crate) fn before_auth(
    doc: &Document,
    command: &str,
    ctx: &CommandContext,
) -> Result<(), CommandError> {
    if let Some(Bson::Document(context)) = doc.get("versionContext") {
        // Only another member of the set may send one, and none logs in here.
        if ctx.require_auth {
            return Err(CommandError::new(
                9955800,
                "Location9955800",
                "Client is not properly authorized to propagate versionContext",
            ));
        }
        if given(context, "OFCV").is_none() {
            return Err(CommandError::new(
                9955801,
                "Location9955801",
                "Expected incoming versionContext to be initialized",
            ));
        }
    }
    if let Some(client @ Bson::Document(_)) = doc.get("$client") {
        crate::handshake::validate_client_metadata(client, false)?;
    }
    if given(doc, "requestGossipRoutingCache").is_some() {
        return Err(not_a_shard(
            "Grid cannot be accessed before it is initialized",
        ));
    }
    crate::session::check(command, doc, ctx)
}

/// `maxTimeMSOpOnly`, which a server sends another: refused after the fail
/// point and before the command's privileges.
pub(crate) fn refuse_op_only_limit(doc: &Document) -> Result<(), CommandError> {
    if given(doc, "maxTimeMSOpOnly").is_some() {
        return Err(invalid_options(
            "Can not specify maxTimeMSOpOnly for non internal clients",
        ));
    }
    Ok(())
}

/// The reply to `help: true`, which every command takes: what the command
/// does, in place of doing it. mongod gives it before it looks at the
/// database, the caller's privileges or the concerns.
pub(crate) fn help_reply(doc: &Document, command: &str) -> Option<Document> {
    if doc.get("help") != Some(&Bson::Boolean(true)) {
        return None;
    }
    let name = match command {
        "find" => "find",
        "ismaster" => "isMaster",
        "dbhash" => "dbHash",
        other => struct_name(other),
    };
    let text = crate::mongod_commands::row(name).map_or("", |(_, _, help)| help);
    Some(bson::doc! { "help": format!("help for: {name} {text}"), "ok": 1.0 })
}

/// `isTimeseriesNamespace: true`, which says that the command was sent to a
/// time-series collection's buckets, on one that was not.
pub(crate) fn refuse_buckets_flag(doc: &Document) -> Result<(), CommandError> {
    if doc.get("isTimeseriesNamespace") == Some(&Bson::Boolean(true)) {
        return Err(CommandError::new(
            5916400,
            "Location5916400",
            "'isTimeseriesNamespace' parameter can only be set when the request is sent on \
             system.buckets namespace",
        ));
    }
    Ok(())
}

/// The commands that take `rawData`, which asks for a time-series
/// collection's buckets in place of its measurements.
fn takes_raw_data(command: &str) -> bool {
    matches!(
        struct_name(command),
        "aggregate"
            | "bulkWrite"
            | "count"
            | "createIndexes"
            | "delete"
            | "distinct"
            | "dropIndexes"
            | "FindCommandRequest"
            | "findAndModify"
            | "insert"
            | "listCollections"
            | "listIndexes"
            | "update"
    )
}

fn asks_for_raw_data(doc: &Document) -> bool {
    doc.get("rawData") == Some(&Bson::Boolean(true))
}

/// `rawData: true` on a command that has no raw data to give.
pub(crate) fn refuse_raw_data(doc: &Document, command: &str) -> Result<(), CommandError> {
    if asks_for_raw_data(doc) && !takes_raw_data(command) {
        return Err(invalid_options(
            "Command does not support the rawData option",
        ));
    }
    Ok(())
}

/// What mongod checks once it knows who sent the command, in its order.
pub(crate) fn after_auth(
    doc: &Document,
    command: &str,
    ctx: &CommandContext,
) -> Result<(), CommandError> {
    crate::read_concern_level_allowed(doc, command, ctx)?;
    refuse_raw_data(doc, command)?;
    crate::read_concern_time_allowed(doc, command, ctx)?;
    // An `explain` runs on the namespace of the command it explains.
    let target = match doc.get(command) {
        Some(Bson::Document(inner)) if command == "explain" => inner.values().next(),
        other => other,
    };
    if doc.contains_key("shardVersion") && !matches!(target, Some(Bson::String(_))) {
        return Err(CommandError::new(
            6300900,
            "Location6300900",
            "Attaching a shard version requires a non db-only namespace",
        ));
    }
    if doc.contains_key("shardVersion") || given(doc, "databaseVersion").is_some() {
        return Err(not_a_shard(
            "Cannot accept sharding commands if sharding state has not been initialized with a \
             shardIdentity document",
        ));
    }
    crate::refuse_write_concern(doc, command)
}

/// `$readPreference`, as mongod reads it on a command sent to itself: the
/// document is parsed and its combinations checked, and then any mode is
/// served, because the node the command reached is the one that answers.
fn read_preference(pref: &Document) -> Result<(), CommandError> {
    let bad_value = |message: &str| CommandError::new(2, "BadValue", message);
    let mut mode = None;
    let mut tagged = false;
    let mut staleness = None;
    for (key, value) in pref {
        let path = format!("readPreference.{key}");
        match (key.as_str(), value) {
            (_, Bson::Null) => {}
            ("mode", Bson::String(name)) => {
                if !matches!(
                    name.as_str(),
                    "primary" | "primaryPreferred" | "secondary" | "secondaryPreferred" | "nearest"
                ) {
                    return Err(bad_value(&format!(
                        "Enumeration value '{name}' for field 'readPreference.mode' is not a \
                         valid value."
                    )));
                }
                mode = Some(name.as_str());
            }
            ("mode", v) => return Err(wrong_type(&path, v, "type 'string'")),
            ("tags", Bson::Array(tags)) => {
                tagged = tags
                    .iter()
                    .any(|tag| tag.as_document().is_none_or(|d| !d.is_empty()));
            }
            ("tags", v) => return Err(wrong_type(&path, v, "type 'array'")),
            ("maxStalenessSeconds", v) => match crate::util::as_i64(v) {
                Some(seconds) => staleness = Some(seconds),
                None => return Err(wrong_type(&path, v, "types '[double, int, long, decimal]'")),
            },
            ("hedge", Bson::Document(_)) => {}
            ("hedge", v) => return Err(wrong_type(&path, v, "type 'object'")),
            _ => {}
        }
    }
    let Some(mode) = mode else {
        return Err(missing("readPreference.mode"));
    };
    if mode == "primary" {
        if tagged {
            return Err(bad_value(
                "Only empty tags are allowed with primary read preference",
            ));
        }
        if staleness.is_some_and(|s| s != 0) {
            return Err(bad_value(
                "maxStalenessSeconds can not be set for the primary mode",
            ));
        }
    } else if staleness.is_some_and(|s| s != 0 && s < 90) {
        return Err(CommandError::new(
            160,
            "MaxStalenessOutOfRange",
            "maxStalenessSeconds value cannot be less than 90",
        ));
    }
    Ok(())
}

/// The reply to an OP_MSG whose `$db` is absent or not a string, or `None`
/// when it is fine. An unknown command is left to say so itself.
pub fn db_field_problem(request: &Document) -> Option<Document> {
    let command = crate::command_name(request);
    crate::lookup(command)?;
    let path = format!("{}.$db", struct_name(command));
    match request.get("$db") {
        Some(Bson::String(_)) => None,
        // A database name that is not UTF-8 is a string (RM-222).
        Some(v) if crate::bsondoc::as_invalid_utf8(v).is_some() => None,
        None | Some(Bson::Null) => Some(missing(&path).into_reply()),
        Some(v) => Some(wrong_type(&path, v, "type 'string'").into_reply()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn refusal(doc: Document) -> (i32, String) {
        let name = doc.keys().next().unwrap().clone();
        let (_, e) = check(&doc, &name).unwrap_err();
        (e.code, e.errmsg)
    }

    #[test]
    fn a_strict_command_refuses_a_field_it_does_not_know() {
        assert_eq!(
            refusal(doc! {"ping": 1, "bogus": 1}),
            (40415, "BSON field 'ping.bogus' is an unknown field.".into())
        );
        assert_eq!(
            refusal(doc! {"find": "c", "$bogus": 1}).1,
            "BSON field 'FindCommandRequest.$bogus' is an unknown field."
        );
        let late = doc! {"distinct": "c", "$bogus": 1};
        assert!(check(&late, "distinct").is_ok());
        assert_eq!(
            check_late(&late, "distinct").unwrap_err().errmsg,
            "BSON field 'distinctCommandRequest.$bogus' is an unknown field."
        );
        // The loose commands take anything, and so does a generic field.
        assert!(check(&doc! {"serverStatus": 1, "$bogus": 1}, "serverStatus").is_ok());
        assert!(check(&doc! {"ping": 1, "comment": 1, "$queryOptions": {}}, "ping").is_ok());
    }

    #[test]
    fn the_api_fields_are_typed() {
        assert_eq!(refusal(doc! {"ping": 1, "apiVersion": 1}).0, 14);
        assert_eq!(
            refusal(doc! {"ping": 1, "apiVersion": "1", "apiStrict": 0}).1,
            "BSON field 'ping.apiStrict' is the wrong type 'int', expected type 'bool'"
        );
        assert!(check(
            &doc! {"ping": 1, "apiVersion": null, "apiStrict": null},
            "ping"
        )
        .is_ok());
    }

    #[test]
    fn a_read_preference_is_parsed_even_though_any_mode_is_served() {
        let with = |pref: Document| refusal(doc! {"find": "c", "$readPreference": pref});
        assert_eq!(with(doc! {}).0, 40414);
        assert_eq!(with(doc! {"mode": "bogus"}).0, 2);
        assert_eq!(with(doc! {"mode": "primary", "tags": [{"a": "b"}]}).0, 2);
        assert_eq!(
            with(doc! {"mode": "secondary", "maxStalenessSeconds": 1}).0,
            160
        );
        assert_eq!(
            with(doc! {"mode": "primary", "maxStalenessSeconds": 90}).0,
            2
        );
        let fine = doc! {"find": "c", "$readPreference": {"mode": "secondary", "tags": [{}]}};
        assert!(check(&fine, "find").is_ok());
        assert_eq!(
            refusal(doc! {"find": "c", "$readPreference": 1}).1,
            "BSON field 'FindCommandRequest.$readPreference' is the wrong type 'int', expected \
             type 'object'"
        );
    }

    #[test]
    fn a_cluster_time_needs_its_timestamp() {
        assert_eq!(refusal(doc! {"ping": 1, "$clusterTime": {}}).0, 40414);
        assert_eq!(refusal(doc! {"hello": 1, "$clusterTime": 1}).0, 14);
    }
}
