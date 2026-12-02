//! The builtin type catalog: names, oids, array oids.
//!
//! One table serves three consumers -- `to_regtype()`, the `regtype` cast, and
//! the `pg_type` virtual table -- so they cannot disagree about what a type is
//! called or numbered. Oids are PostgreSQL's own, measured from `pg_type` on
//! PG 14, not invented.

/// (typname, oid, typarray). `typdelim` is `,` for every type here except
/// `box` -- see [`typdelim`].
pub const BUILTIN_TYPES: &[(&str, i64, i64)] = &[
    ("bool", 16, 1000),
    ("bytea", 17, 1001),
    ("char", 18, 1002),
    ("name", 19, 1003),
    ("int8", 20, 1016),
    ("int2", 21, 1005),
    ("int2vector", 22, 1006),
    ("int4", 23, 1007),
    ("regproc", 24, 1008),
    ("text", 25, 1009),
    ("oid", 26, 1028),
    ("oidvector", 30, 1013),
    ("json", 114, 199),
    ("xml", 142, 143),
    ("float4", 700, 1021),
    ("float8", 701, 1022),
    ("aclitem", 1033, 1034),
    ("box", 603, 1020),
    ("point", 600, 1017),
    ("lseg", 601, 1018),
    ("path", 602, 1019),
    ("polygon", 604, 1027),
    ("line", 628, 629),
    ("circle", 718, 719),
    ("bpchar", 1042, 1014),
    ("varchar", 1043, 1015),
    ("date", 1082, 1182),
    ("time", 1083, 1183),
    ("timestamp", 1114, 1115),
    ("timestamptz", 1184, 1185),
    ("interval", 1186, 1187),
    ("timetz", 1266, 1270),
    ("numeric", 1700, 1231),
    ("regclass", 2205, 2210),
    // A catalog's stored expression tree; it has no array type.
    ("pg_node_tree", 194, 0),
    // The extended-statistics and BRIN summary types: a column may be one,
    // but no value is ever accepted for one (their input functions refuse).
    ("pg_ndistinct", 3361, 0),
    ("pg_dependencies", 3402, 0),
    ("pg_brin_bloom_summary", 4600, 0),
    ("pg_brin_minmax_multi_summary", 4601, 0),
    ("pg_mcv_list", 5017, 0),
    ("regprocedure", 2202, 2207),
    ("regoper", 2203, 2208),
    ("regoperator", 2204, 2209),
    ("regnamespace", 4089, 4090),
    ("regrole", 4096, 4097),
    ("regcollation", 4191, 4192),
    ("regtype", 2206, 2211),
    ("uuid", 2950, 2951),
    ("refcursor", 1790, 2201),
    ("money", 790, 791),
    ("inet", 869, 1041),
    ("cidr", 650, 651),
    ("macaddr", 829, 1040),
    ("macaddr8", 774, 775),
    ("pg_lsn", 3220, 3221),
    ("tid", 27, 1010),
    ("txid_snapshot", 2970, 2949),
    ("pg_snapshot", 5038, 5039),
    ("xid", 28, 1011),
    ("xid8", 5069, 271),
    ("cid", 29, 1012),
    ("bit", 1560, 1561),
    ("varbit", 1562, 1563),
    ("tsvector", 3614, 3643),
    ("tsquery", 3615, 3645),
    ("regconfig", 3734, 3735),
    ("regdictionary", 3769, 3770),
    ("jsonpath", 4072, 4073),
    ("jsonb", 3802, 3807),
    ("int4range", 3904, 3905),
    ("numrange", 3906, 3907),
    ("tsrange", 3908, 3909),
    ("tstzrange", 3910, 3911),
    ("daterange", 3912, 3913),
    ("int8range", 3926, 3927),
    ("int4multirange", 4451, 6150),
    ("nummultirange", 4532, 6151),
    ("tsmultirange", 4533, 6152),
    ("tstzmultirange", 4534, 6153),
    ("datemultirange", 4535, 6155),
    ("int8multirange", 4536, 6157),
];

/// The character that separates the elements of an array of this type in its
/// text form: `;` for `box` (whose own text is full of commas), `,` for every
/// other type.
pub fn typdelim(element_type: &str) -> char {
    if element_type == "box" {
        ';'
    } else {
        ','
    }
}

/// The `pg_type` name behind a type spelling the GRAMMAR has and the
/// catalog does not: `int` and `integer` are `int4`, `boolean` is `bool`.
/// None of these is a `pg_type` row (`select typname from pg_type where
/// typname = 'int'` is empty on 15.19), so a user type may take the name.
fn grammar_alias(name: &str) -> Option<&'static str> {
    Some(match name {
        "integer" | "int" => "int4",
        "smallint" => "int2",
        "bigint" => "int8",
        "real" => "float4",
        "double precision" => "float8",
        "boolean" => "bool",
        "character varying" => "varchar",
        "character" => "bpchar",
        "decimal" => "numeric",
        "time without time zone" => "time",
        "timestamp without time zone" => "timestamp",
        "timestamp with time zone" => "timestamptz",
        "time with time zone" => "timetz",
        _ => return None,
    })
}

/// The internal name of a USER type called `name` (as written, unquoted).
/// A grammar spelling (`int`, `integer`, `double precision`) is no
/// `pg_type` row, and PostgreSQL 15.19 creates `public."int"` beside the
/// built-in `int4`; but this code reads the string `int` as `int4`
/// everywhere, so the user type is kept under its QUOTED spelling, `"int"`,
/// the way the one-byte `"char"` is (`QUOTED_CHAR`). That is also how
/// `format_type` and `pg_typeof` print it, every such spelling being a
/// keyword or holding a space. A bare `int` never collides: the grammar makes it
/// `pg_catalog.int4`, so a single-part `int` was written quoted.
pub fn user_type_key(name: &str) -> String {
    if grammar_alias(name).is_some() {
        format!("\"{name}\"")
    } else {
        name.to_string()
    }
}

/// A user type's name as `pg_type.typname` holds it: `int` for the type
/// kept as `"int"` (see `user_type_key`).
pub fn user_type_catalog_name(name: &str) -> &str {
    match name.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(inner) if grammar_alias(inner).is_some() => inner,
        _ => name,
    }
}

/// Is `name` a user type kept under a grammar spelling's quoted form
/// (`"int"`, see `user_type_key`)?
pub fn is_quoted_grammar_name(name: &str) -> bool {
    user_type_catalog_name(name) != name
}

/// The oid for a type NAME as a lookup key holds it, in any spelling
/// PostgreSQL itself accepts -- `int4` and `integer`, `varchar` and
/// `character varying`. `None` for a name this catalog does not have, which
/// is what `to_regtype` answers NULL for.
///
/// A key is the parser's: an unquoted name is already folded, and a quoted
/// one keeps its case with its quotes stripped (`"Date"` is `Date`). Every
/// built-in's name is lower case, so a key with a capital in it is a user
/// type's, never a built-in's (RP-1475). Text a user wrote, which may still
/// need folding (`'Date'::regtype`), goes through [`oid_of_type_text`].
pub fn oid_of_name(name: &str) -> Option<i64> {
    // A QUOTED identifier resolves too -- `to_regtype('"text"')` is 25 on
    // PostgreSQL, and psycopg's `TypeInfo.fetch(conn, sql.Identifier(...))`
    // sends exactly that. Unlike the bare spelling it is CASE-SENSITIVE, so
    // the quotes strip without the lowercasing.
    let trimmed = name.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        return BUILTIN_TYPES
            .iter()
            .find(|(t, _, _)| *t == inner)
            .map(|(_, oid, _)| *oid);
    }
    // An ARRAY name resolves to the element's typarray oid.
    if let Some(element) = trimmed.strip_suffix("[]") {
        let element_oid = oid_of_name(element)?;
        return BUILTIN_TYPES
            .iter()
            .find(|(_, o, _)| *o == element_oid)
            .map(|(_, _, arr)| *arr);
    }
    if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let internal = grammar_alias(trimmed).unwrap_or(trimmed);
    BUILTIN_TYPES
        .iter()
        .find(|(t, _, _)| *t == internal)
        .map(|(_, oid, _)| *oid)
        // An array type's own name is its element's with a leading `_`
        // (`'_timestamp'::regtype` is `timestamp without time zone[]`).
        .or_else(|| {
            let element = internal.strip_prefix('_')?;
            BUILTIN_TYPES
                .iter()
                .find(|(t, _, _)| *t == element)
                .map(|(_, _, arr)| *arr)
                .filter(|a| *a != 0)
        })
}

/// [`oid_of_name`] for a type name written in TEXT (`to_regtype('Date')`,
/// `'INT4[]'::regtype`): unquoted, it folds to lower case first, as the
/// grammar folds an unquoted identifier; a quoted name keeps its case.
pub fn oid_of_type_text(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    if trimmed.contains('"') {
        oid_of_name(trimmed)
    } else {
        oid_of_name(&trimmed.to_ascii_lowercase())
    }
}

/// The internal name for a scalar OR ARRAY type oid (`int4`, `int4[]`).
pub fn type_name_of_oid(oid: i64) -> Option<String> {
    name_of_oid(oid).map(str::to_string).or_else(|| {
        BUILTIN_TYPES
            .iter()
            .find(|(_, _, a)| *a == oid)
            .map(|(t, _, _)| format!("{t}[]"))
    })
}

/// The internal name for an oid, or `None`.
/// PostgreSQL 15.19's pseudo-types (`typtype` `p`), as `regtype` prints
/// them (`"any"` quoted, `_record` as `record[]`).
pub const PSEUDO_TYPES: &[(i64, &str)] = &[
    (32, "pg_ddl_command"),
    (269, "table_am_handler"),
    (325, "index_am_handler"),
    (705, "unknown"),
    (2249, "record"),
    (2275, "cstring"),
    (2276, "\"any\""),
    (2277, "anyarray"),
    (2278, "void"),
    (2279, "trigger"),
    (2280, "language_handler"),
    (2281, "internal"),
    (2283, "anyelement"),
    (2287, "record[]"),
    (2776, "anynonarray"),
    (3115, "fdw_handler"),
    (3310, "tsm_handler"),
    (3500, "anyenum"),
    (3831, "anyrange"),
    (3838, "event_trigger"),
    (4537, "anymultirange"),
    (4538, "anycompatiblemultirange"),
    (5077, "anycompatible"),
    (5078, "anycompatiblearray"),
    (5079, "anycompatiblenonarray"),
    (5080, "anycompatiblerange"),
];

/// A pseudo-type's oid by name (`pg_catalog.` allowed).
pub fn pseudo_type_oid(name: &str) -> Option<i64> {
    let n = name.trim();
    let n = n.strip_prefix("pg_catalog.").unwrap_or(n);
    let lower = n.to_ascii_lowercase();
    PSEUDO_TYPES
        .iter()
        .find(|(_, t)| *t == lower || *t == n)
        .map(|(o, _)| *o)
}

pub fn name_of_oid(oid: i64) -> Option<&'static str> {
    BUILTIN_TYPES
        .iter()
        .find(|(_, o, _)| *o == oid)
        .map(|(t, _, _)| *t)
}

/// Every type name PostgreSQL 14 has in `pg_catalog` (arrays aside, which
/// are `<name>[]` of these), measured from `pg_type`. A column declared with
/// a name that is neither one of these nor a user type is `42704`.
const CATALOG_TYPE_NAMES: &[&str] = &[
    "aclitem",
    "any",
    "anyarray",
    "anycompatible",
    "anycompatiblearray",
    "anycompatiblemultirange",
    "anycompatiblenonarray",
    "anycompatiblerange",
    "anyelement",
    "anyenum",
    "anymultirange",
    "anynonarray",
    "anyrange",
    "bit",
    "bool",
    "box",
    "bpchar",
    "bytea",
    "char",
    "cid",
    "cidr",
    "circle",
    "cstring",
    "date",
    "datemultirange",
    "daterange",
    "event_trigger",
    "fdw_handler",
    "float4",
    "float8",
    "gtsvector",
    "index_am_handler",
    "inet",
    "int2",
    "int2vector",
    "int4",
    "int4multirange",
    "int4range",
    "int8",
    "int8multirange",
    "int8range",
    "internal",
    "interval",
    "json",
    "jsonb",
    "jsonpath",
    "language_handler",
    "line",
    "lseg",
    "macaddr",
    "macaddr8",
    "money",
    "name",
    "numeric",
    "nummultirange",
    "numrange",
    "oid",
    "oidvector",
    "path",
    "pg_lsn",
    "pg_snapshot",
    "point",
    "polygon",
    "record",
    "refcursor",
    "regclass",
    "regcollation",
    "regconfig",
    "regdictionary",
    "regnamespace",
    "regoper",
    "regoperator",
    "regproc",
    "regprocedure",
    "regrole",
    "regtype",
    "table_am_handler",
    "text",
    "tid",
    "time",
    "timestamp",
    "timestamptz",
    "timetz",
    "trigger",
    "tsm_handler",
    "tsmultirange",
    "tsquery",
    "tsrange",
    "tstzmultirange",
    "tstzrange",
    "tsvector",
    "txid_snapshot",
    "unknown",
    "uuid",
    "varbit",
    "varchar",
    "void",
    "xid",
    "xid8",
    "xml",
];

/// Whether a type called `name` in `public` is hidden by `pg_catalog`'s
/// own: PostgreSQL searches `pg_catalog` first, so a bare `tid` is the
/// built-in even when a table `tid` exists, and the table's row type is
/// reached (and printed, by `format_type`) only as `public.tid` (measured on
/// 15.19). Only a real `pg_type` name: `int` is grammar, not a type.
pub fn shadowed_by_catalog(name: &str) -> bool {
    CATALOG_TYPE_NAMES.contains(&name)
}

/// Does `pg_catalog` hold a built-in type whose `typname` is `name`, a
/// system relation's row type included? An array type's name never counts:
/// a new type takes it and the array is renamed (`moveArrayTypeName`).
pub fn catalog_holds_type(name: &str) -> bool {
    shadowed_by_catalog(name)
        || BUILTIN_TYPES.iter().any(|(t, _, _)| *t == name)
        || CATALOG_COMPOSITES.get().is_some_and(|all| {
            all.iter()
                .any(|(_, s, n, _)| s == "pg_catalog" && n == name)
        })
}

/// Does `name`, as a type lookup's key holds it, reach a `pg_catalog`
/// type: a `pg_type` name (`oid`, `pg_node_tree`), its array (`text[]`,
/// `_int4`) or a quoted one (`"char"`)? `pg_catalog` is searched first, so
/// no such name reaches a user type. A key keeps a quoted name's case with
/// its quotes stripped (`"Text"` is `Text`), and an upper-case letter is
/// never a built-in's, so such a key is not one even though `oid_of_name`
/// would fold it.
pub fn is_catalog_type_name(name: &str) -> bool {
    !name.bytes().any(|b| b.is_ascii_uppercase())
        && (shadowed_by_catalog(name) || oid_of_name(name).is_some())
}

/// Whether `name` (an array's element name, or a scalar's) is a built-in
/// type, in any spelling PostgreSQL accepts.
pub fn is_builtin_type(name: &str) -> bool {
    let base = name.trim_end_matches("[]").trim();
    let base = base.strip_prefix("pg_catalog.").unwrap_or(base);
    if is_quoted_grammar_name(base) {
        return false;
    }
    let base = base.trim_matches('"');
    CATALOG_TYPE_NAMES.contains(&base)
        || matches!(base, "bit varying" | "serial" | "bigserial" | "smallserial")
        || oid_of_name(base).is_some()
}

/// PostgreSQL 15.19's built-in types, the system catalogs' and views' row
/// types among them: `(oid, schema, name, array oid)`.
static CATALOG_COMPOSITES: std::sync::OnceLock<Vec<(i64, String, String, i64)>> =
    std::sync::OnceLock::new();

/// Install the built-in composite types, once.
pub fn install_catalog_composites(load: impl FnOnce() -> Vec<(i64, String, String, i64)>) {
    CATALOG_COMPOSITES.get_or_init(load);
}

/// A built-in composite type (or its array) as `regtypeout` prints it:
/// bare in `pg_catalog`, qualified elsewhere unless the path reaches it.
pub(crate) fn catalog_composite_name(oid: i64) -> Option<String> {
    let all = CATALOG_COMPOSITES.get()?;
    let shown = |schema: &str, name: &str| {
        let q = crate::scalar::quote_identifier;
        if schema == "pg_catalog" || crate::schemas::search_path().iter().any(|s| s == schema) {
            q(name)
        } else {
            format!("{}.{}", q(schema), q(name))
        }
    };
    // An array first: its own row is named `_elem`, printed `elem[]`.
    if let Some((_, schema, name, _)) = all.iter().find(|(.., arr)| *arr == oid) {
        return Some(format!("{}[]", shown(schema, name)));
    }
    all.iter()
        .find(|(o, ..)| *o == oid)
        .map(|(_, schema, name, _)| shown(schema, name))
}

/// The built-in type `[schema.]name` names (`[]` for its array): a bare
/// name in `pg_catalog`, or in a schema on the path.
pub(crate) fn catalog_composite_oid(parts: &[String], array: bool) -> Option<i64> {
    let all = CATALOG_COMPOSITES.get()?;
    let found = match parts {
        [schema, name] => all.iter().find(|(_, s, n, _)| s == schema && n == name),
        [name] => all.iter().find(|(_, s, n, _)| {
            n == name && (s == "pg_catalog" || crate::schemas::search_path().iter().any(|p| p == s))
        }),
        _ => None,
    }?;
    Some(if array { found.3 } else { found.0 })
}
