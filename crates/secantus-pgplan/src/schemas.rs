//! Schema-qualified relations.
//!
//! The catalog this server shares with the Python one stores a relation in
//! `public` under its bare name and one in any other schema under
//! `schema.name` -- the catalog key, the backing collection and the
//! sequence / view keys alike (the Python server's `qualified_table_name`).
//! So the planner never has to carry a schema: every `RangeVar` (and every
//! name list a DROP / COMMENT carries) is REWRITTEN to that key before the
//! statement is planned, the same way the Python server rewrites its tree in
//! `qualify_from_search_path`.
//!
//! An unqualified name is resolved through `search_path` the way PostgreSQL
//! does: the first schema on the path holding the relation wins, and a
//! relation in no schema on the path is not found. A CREATE target lands in
//! the first schema on the path that exists (3F000 when none does).

use super::*;
use pg_query::protobuf::{Alias, RangeVar};

thread_local! {
    /// The user schemas (`CREATE SCHEMA`), installed per statement.
    static USER_SCHEMAS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Every table's and view's catalog key, installed per statement: a
    /// table the Python server created carries no row-type entry, so the
    /// regclass list alone does not see it.
    static RELATION_KEYS: std::cell::RefCell<RelationKeys> =
        std::cell::RefCell::new(RelationKeys::default());
    /// The session's own temporary schema (`pg_temp_N`), installed per
    /// statement. A TEMP relation is stored under `pg_temp_N.name`, so two
    /// sessions' same-named temp tables are distinct relations -- as they
    /// are in PostgreSQL, where every backend has its own temp namespace.
    static TEMP_SCHEMA: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    /// The serial `TEMP_SCHEMA` is known to name, while it does: checked
    /// before the name is read back (every statement installs it, RP-014).
    static TEMP_SCHEMA_SERIAL: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// The schemas the current role holds no `USAGE` on, installed per
    /// statement: PostgreSQL drops them from the active search path, so an
    /// unqualified name never resolves into one and nothing is created there.
    static UNUSABLE_SCHEMAS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The names of the user types `pg_catalog` holds (a range's multirange
    /// among them), installed per catalog version. Almost always empty, so a
    /// statement's type names cost nothing more to resolve.
    static CATALOG_USER_TYPES: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Install the names of the user types made in `pg_catalog`.
pub fn set_catalog_user_types(names: std::collections::HashSet<String>) {
    bump_resolve_epoch();
    CATALOG_USER_TYPES.with(|t| *t.borrow_mut() = names);
}

/// Does `pg_catalog` hold any user type?
pub fn has_catalog_user_types() -> bool {
    CATALOG_USER_TYPES.with(|t| !t.borrow().is_empty())
}

/// Does `information_schema` hold anything a user made there -- a table, a
/// view, a sequence, a domain -- whose key carries the schema? Almost never,
/// so a catalog read splits no key by it.
pub fn information_schema_holds_user_objects() -> bool {
    const PREFIX: &str = "information_schema.";
    RELATION_KEYS.with(|k| k.borrow().any_with_prefix(PREFIX))
        || crate::domains::any_domain_with_prefix(PREFIX)
}

/// Does `pg_catalog` hold a user type called `name`?
pub(crate) fn catalog_user_type(name: &str) -> bool {
    CATALOG_USER_TYPES.with(|t| {
        let t = t.borrow();
        !t.is_empty() && t.contains(crate::pgtypes::user_type_catalog_name(name))
    })
}

/// Install the schemas the current role cannot use (no `USAGE`).
pub fn set_unusable_schemas(schemas: Vec<String>) {
    bump_resolve_epoch();
    UNUSABLE_SCHEMAS.with(|s| *s.borrow_mut() = schemas);
}

thread_local! {
    /// Moves whenever anything a name's resolution reads is installed
    /// anew on this thread (the search path, the user, the schemas, the
    /// relations, the temp schema): what may be remembered under it.
    static RESOLVE_EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Note that name resolution's inputs changed on this thread.
pub(crate) fn bump_resolve_epoch() {
    RESOLVE_EPOCH.with(|e| e.set(e.get().wrapping_add(1)));
}

/// The current resolution epoch (see `RESOLVE_EPOCH`).
pub(crate) fn resolve_epoch() -> u64 {
    RESOLVE_EPOCH.with(std::cell::Cell::get)
}

fn schema_usable(schema: &str) -> bool {
    UNUSABLE_SCHEMAS.with(|s| !s.borrow().iter().any(|n| n == schema))
}

/// Install the session's temporary schema for the statements that follow.
pub fn set_temp_schema(schema: Option<String>) {
    bump_resolve_epoch();
    TEMP_SCHEMA_SERIAL.with(|s| s.set(None));
    TEMP_SCHEMA.with(|t| *t.borrow_mut() = schema);
}

/// Install the session's temporary schema `pg_temp_<serial>`, allocating
/// only when another session's is installed (every statement installs it).
pub fn set_temp_schema_serial(serial: u64) {
    if TEMP_SCHEMA_SERIAL.with(std::cell::Cell::get) == Some(serial) {
        return;
    }
    TEMP_SCHEMA_SERIAL.with(|s| s.set(Some(serial)));
    TEMP_SCHEMA.with(|t| {
        let mut t = t.borrow_mut();
        let same = t
            .as_deref()
            .and_then(|s| s.strip_prefix("pg_temp_"))
            .is_some_and(|n| n.parse::<u64>().ok() == Some(serial));
        if !same {
            bump_resolve_epoch();
            *t = Some(format!("pg_temp_{serial}"));
        }
    });
}

/// The session's temporary schema, when one is installed.
pub fn temp_schema() -> Option<String> {
    TEMP_SCHEMA.with(|t| t.borrow().clone())
}

/// Does `schema` name the session's temp schema (`pg_temp`, its alias, or
/// `pg_temp_N` itself)?
fn names_temp_schema(schema: &str) -> Option<String> {
    let t = temp_schema()?;
    (schema == "pg_temp" || schema == t).then_some(t)
}

thread_local! {
    /// The session's temp namespace has been made (`myTempNamespace`),
    /// installed per statement by the executor, which keeps it.
    static TEMP_NAMESPACE_MADE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Install whether the session's temp namespace has been made.
pub fn set_temp_namespace_made(made: bool) {
    TEMP_NAMESPACE_MADE.with(|m| m.set(made));
}

/// The session's temporary schema once it exists: what an explicit
/// `pg_temp` qualifier finds (`LookupExplicitNamespace`). PostgreSQL makes
/// it with the session's first temporary object (a relation, a function)
/// and keeps it after the last one is dropped; before that `pg_temp` is
/// no schema (3F000).
pub(crate) fn temp_schema_in_use() -> Option<String> {
    temp_schema().filter(|_| TEMP_NAMESPACE_MADE.with(std::cell::Cell::get) || session_holds_temp())
}

/// Does the session hold a temporary object -- a relation, a function or
/// a procedure -- among those installed for this statement?
pub fn session_holds_temp() -> bool {
    session_has_temp() || crate::correlated::temp_routine_exists()
}

/// Does the session have a temporary relation?
fn session_has_temp() -> bool {
    thread_local! {
        /// The answer, for the resolve epoch it was computed at: every
        /// input bumps the epoch, and a scan of every relation's key per
        /// call grew each statement's cost with the catalog (RP-014).
        static MEMO: std::cell::Cell<Option<(u64, bool)>> = const { std::cell::Cell::new(None) };
    }
    let epoch = resolve_epoch();
    if let Some((e, has)) = MEMO.with(std::cell::Cell::get) {
        if e == epoch {
            return has;
        }
    }
    let has = temp_schema().is_some_and(|t| {
        let prefix = format!("{t}.");
        TEMP_OUTSIDE_KEYS.with(std::cell::Cell::get)
            || RELATION_KEYS.with(|k| k.borrow().any_with_prefix(&prefix))
    });
    MEMO.with(|m| m.set(Some((epoch, has))));
    has
}

thread_local! {
    /// Whether a relation in the temp schema is published that the
    /// relation keys do not hold (see `defer_user_relations`).
    static TEMP_OUTSIDE_KEYS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Record whether a temp relation lies outside the relation keys.
pub(crate) fn set_temp_outside_keys(has: bool) {
    bump_resolve_epoch();
    TEMP_OUTSIDE_KEYS.with(|t| t.set(has));
}

/// The relation keys [`relation_exists`] and [`session_has_temp`] ask
/// about: the catalog version's table definitions as the server shares
/// them, the views' keys and the keys noted part-way through a statement.
///
/// The definitions are held, not copied into a set: a set of every
/// table's name, built for each catalog version, made the first statement
/// after any DDL grow with the schema (RP-1073), where PostgreSQL's
/// `get_relname_relid` reads one `pg_class` row through its name index.
/// When the server shares the version's sorted index of the tables' names
/// (`sorted`), a name is found by a binary search over it; otherwise the
/// set of the tables' names is built at the first lookup.
#[derive(Default)]
struct RelationKeys {
    tables: std::sync::Arc<Vec<std::sync::Arc<TableDef>>>,
    sorted: Option<std::sync::Arc<Vec<String>>>,
    views: Vec<String>,
    noted: std::collections::HashSet<String>,
    names: std::cell::OnceCell<std::collections::HashSet<String>>,
}

impl RelationKeys {
    /// Is `key` a table's or a view's, or one noted since the install?
    fn contains(&self, key: &str) -> bool {
        self.noted.contains(key)
            || self.views.iter().any(|v| v == key)
            || match &self.sorted {
                Some(sorted) => sorted.binary_search_by(|n| n.as_str().cmp(key)).is_ok(),
                None => self
                    .names
                    .get_or_init(|| self.tables.iter().map(|t| t.name.clone()).collect())
                    .contains(key),
            }
    }

    /// Does any key start with `prefix`?
    fn any_with_prefix(&self, prefix: &str) -> bool {
        self.noted.iter().any(|n| n.starts_with(prefix))
            || self.views.iter().any(|v| v.starts_with(prefix))
            || match &self.sorted {
                // The names under the prefix are one run, from the first
                // name not below it.
                Some(sorted) => {
                    let at = sorted.partition_point(|n| n.as_str() < prefix);
                    sorted.get(at).is_some_and(|n| n.starts_with(prefix))
                }
                None => self.tables.iter().any(|t| t.name.starts_with(prefix)),
            }
    }
}

/// Install every table's and view's catalog key for the statements that
/// follow: `tables` is the catalog version's shared list of definitions,
/// `sorted` the version's sorted list of their names when the server
/// keeps one.
pub fn set_relation_keys(
    tables: std::sync::Arc<Vec<std::sync::Arc<TableDef>>>,
    sorted: Option<std::sync::Arc<Vec<String>>>,
    views: Vec<String>,
) {
    bump_resolve_epoch();
    RELATION_KEYS.with(|k| {
        *k.borrow_mut() = RelationKeys {
            tables,
            sorted,
            views,
            ..RelationKeys::default()
        }
    });
}

/// The installed definition of the user table `key`.
pub(crate) fn table_def(key: &str) -> Option<std::sync::Arc<TableDef>> {
    RELATION_KEYS.with(|k| k.borrow().tables.iter().find(|t| t.name == key).cloned())
}

/// Add one relation key to the installed set: a TEMP table a statement
/// created part-way through a larger one (a trigger's transition table, a
/// function body's own temp table), which the next statement inside it must
/// already resolve to.
pub fn note_relation_key(key: &str) {
    bump_resolve_epoch();
    RELATION_KEYS.with(|k| {
        k.borrow_mut().noted.insert(key.to_string());
    });
}

/// Install the database's user schemas for the statements that follow.
pub fn set_user_schemas(schemas: Vec<String>) {
    bump_resolve_epoch();
    USER_SCHEMAS.with(|s| *s.borrow_mut() = schemas);
}

/// Schemas every database has, which hold no user relation of their own
/// (`public` holds them under their bare name).
fn is_builtin(schema: &str) -> bool {
    matches!(
        schema,
        "public" | "pg_catalog" | "information_schema" | "pg_toast"
    ) || schema == "pg_temp"
        || schema.starts_with("pg_temp_")
}

/// Is `name` a `pg_catalog` relation's, so that a `public` relation of the
/// name cannot take the bare key the catalog is found under?
pub fn public_shadows_catalog(name: &str) -> bool {
    crate::system_relation("pg_catalog", name).is_some()
}

thread_local! {
    /// `DROP SCHEMA public` took it: unlike the others every database is
    /// made with, it is a schema a user may drop and make again.
    static PUBLIC_DROPPED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Install whether the database has a `public` schema.
pub fn set_public_exists(exists: bool) {
    if PUBLIC_DROPPED.with(|d| d.replace(!exists)) == exists {
        bump_resolve_epoch();
    }
}

/// Does `schema` exist?
pub fn schema_exists(schema: &str) -> bool {
    if schema == "public" {
        return !PUBLIC_DROPPED.with(std::cell::Cell::get);
    }
    is_builtin(schema) || USER_SCHEMAS.with(|s| s.borrow().iter().any(|n| n == schema))
}

/// Does a schema a name is explicitly qualified with exist
/// (`LookupExplicitNamespace`)? `pg_temp` is the session's temp schema,
/// which is no schema until the session makes it (RP-1037).
pub fn explicit_schema_exists(schema: &str) -> bool {
    if schema == "pg_temp" {
        return temp_schema_in_use().is_some();
    }
    schema_exists(schema)
}

fn is_user_schema(schema: &str) -> bool {
    !is_builtin(schema) && USER_SCHEMAS.with(|s| s.borrow().iter().any(|n| n == schema))
}

/// The catalog key of `name` in `schema`: bare in `public`, else
/// `schema.name`. A `public` relation named as a `pg_catalog` relation is
/// keyed `public.name`, since the bare key is the catalog's: PostgreSQL
/// keeps the two apart by namespace (RP-1657).
pub fn relation_key(schema: &str, name: &str) -> String {
    if schema == "public" && !public_shadows_catalog(name) {
        name.to_string()
    } else {
        format!("{schema}.{name}")
    }
}

/// A relation's catalog key as a statement the server runs itself names
/// it. Such a statement means the stored relation (PostgreSQL has its oid),
/// and a `public` one's bare key would be looked up through the session's
/// search path: not found with `public` off it, and another schema's
/// relation of the name where one is searched first.
pub fn key_sql(key: &str) -> String {
    let quoted = crate::scalar::quote_identifier(key);
    if key.contains('.') {
        quoted
    } else {
        format!("public.{quoted}")
    }
}

/// A routine named by its parts (`[schema.]name`): `schema.name` as
/// written -- `public`, a user schema, or one that does not exist (3F000
/// once looked up) -- and the bare name for a built-in reached through
/// `pg_catalog` and for an `information_schema` built-in (its `_pg_*`
/// helpers, RP-143); a user routine of `information_schema` keeps the
/// qualifier (RP-1874). Any other name qualified with `pg_catalog` keeps the
/// qualifier: `LookupExplicitNamespace` searches that schema alone, so it
/// reaches a user routine made there (RP-1222) and never one of `public`
/// (RP-1403).
pub fn routine_name<'a>(parts: impl DoubleEndedIterator<Item = &'a str>) -> Option<String> {
    let mut parts = parts.rev();
    let name = parts.next()?;
    Some(match parts.next() {
        Some("pg_catalog") if !crate::funcsig::is_builtin_function_name(name) => {
            format!("pg_catalog.{name}")
        }
        // `information_schema`'s own built-ins are its `_pg_*` helpers;
        // any other name there is a user routine made in that schema.
        Some("information_schema")
            if !crate::schema_functions::is_information_schema_builtin(name) =>
        {
            format!("information_schema.{name}")
        }
        Some(schema) if !matches!(schema, "pg_catalog" | "information_schema") => {
            format!("{schema}.{name}")
        }
        _ => name.to_string(),
    })
}

/// A routine name as `routine_name` writes it, split: the schema it is
/// qualified with, if any, and the bare name.
pub fn split_routine_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once('.') {
        Some((s, n)) => (Some(s), n),
        None => (None, name),
    }
}

/// Whether a routine `bare` in `schema` answers to `written` (a name as
/// `routine_name` writes it), and how early: 0 for a qualified match, else
/// its schema's place on `path` (the search path) -- PostgreSQL's
/// `FuncnameGetCandidates`, where an earlier schema's routine hides a later
/// one's of the same signature.
pub fn routine_rank(written: &str, schema: &str, bare: &str, path: &[String]) -> Option<usize> {
    match split_routine_name(written) {
        (Some(s), n) => (s == schema && n == bare).then_some(0),
        (None, n) if n == bare => path.iter().position(|p| p == schema),
        _ => None,
    }
}

/// A relation's storage key as `(namespace, name)`, the relation's own
/// namespace (`get_rel_namespace`): [`split_key`]'s, but a bare key naming
/// a `pg_catalog` relation is the catalog, whose namespace is `pg_catalog`
/// -- a `public` relation of the name is keyed `public.name` (RP-1657,
/// RP-2007).
pub fn relation_namespace(key: &str) -> (String, String) {
    let (schema, bare) = split_key(key);
    if key == bare && public_shadows_catalog(&bare) {
        return ("pg_catalog".to_string(), bare);
    }
    (schema, bare)
}

/// Split a catalog key into `(schema, name)`: `schema.name` when the prefix
/// is a user schema, `pg_catalog` or `information_schema`, else `public`.
pub fn split_key(key: &str) -> (String, String) {
    if let Some(n) = key.strip_prefix("public.") {
        if public_shadows_catalog(n) {
            return ("public".to_string(), n.to_string());
        }
    }
    if let Some((s, n)) = key.split_once('.') {
        if is_user_schema(s)
            || matches!(s, "pg_catalog" | "information_schema" | "pg_toast")
            || s.starts_with("pg_temp_")
            || s.starts_with("pg_toast_temp_")
        {
            return (s.to_string(), n.to_string());
        }
    }
    ("public".to_string(), key.to_string())
}

/// Split a user TYPE's key into `(schema, name)`, as [`split_key`] splits a
/// relation's: one in `public` sharing a built-in's name is kept as
/// `public.uuid`, `pg_catalog` being searched first.
pub fn split_type_key(key: &str) -> (String, String) {
    match key.strip_prefix("public.") {
        Some(n) => ("public".to_string(), n.to_string()),
        None => split_key(key),
    }
}

/// The session's `search_path`, as the schema names it lists (`"$user"`
/// expanded to the session user when a schema of that name exists, dropped
/// otherwise; quotes removed).
pub fn search_path() -> Vec<String> {
    let raw = session_setting("search_path").unwrap_or_else(|| "\"$user\", public".into());
    let user = session_user();
    raw.split(',')
        .filter_map(|p| {
            let p = p.trim();
            let p = if p.len() >= 2 && p.starts_with('"') && p.ends_with('"') {
                p[1..p.len() - 1].replace("\"\"", "\"")
            } else {
                p.to_ascii_lowercase()
            };
            if p == "$user" {
                return user
                    .clone()
                    .filter(|u| is_user_schema(u) && schema_usable(u));
            }
            (!p.is_empty() && schema_usable(&p)).then_some(p)
        })
        .collect()
}

/// The search path a routine is looked up on: `pg_catalog` is searched
/// first unless the path places it (`recomputeNamespacePath`). The
/// temporary schema is never searched for one (`FuncnameGetCandidates`).
pub fn routine_search_path() -> Vec<String> {
    let mut path = search_path();
    if !path.iter().any(|s| s == "pg_catalog") {
        path.insert(0, "pg_catalog".into());
    }
    path
}

/// `schema.name` as `quote_qualified_identifier` prints it.
pub fn dotted(schema: &str, name: &str) -> String {
    let quote = crate::scalar::quote_identifier;
    format!("{}.{}", quote(schema), quote(name))
}

/// A relation's catalog key as `generate_qualified_relation_name` prints it.
pub fn qualified_relation(key: &str) -> String {
    let (schema, name) = split_key(key);
    dotted(&schema, &name)
}

/// A relation's catalog key as `generate_relation_name` prints it: bare
/// where the search path finds it by its name alone.
pub fn shown_relation(key: &str) -> String {
    let (schema, name) = split_key(key);
    if resolve_unqualified(&name) == key {
        crate::scalar::quote_identifier(&name)
    } else {
        dotted(&schema, &name)
    }
}

/// A stored name (`name` for `public`'s, `schema.name` for another schema's)
/// as PostgreSQL prints an object: bare while the current `search_path`
/// reaches its schema (`pg_catalog` always), qualified otherwise -- the rule
/// of `generate_relation_name`, `TypeIsVisible` and `FunctionIsVisible`
/// (short of an earlier schema holding the same name). Unquoted.
pub fn visible_name(stored: &str) -> String {
    let (schema, bare) = match stored.split_once('.') {
        Some((s, b)) => (s.to_string(), b),
        None => ("public".to_string(), stored),
    };
    // A `public` relation a `pg_catalog` one's name hides (RP-1657).
    let hidden =
        schema == "public" && public_shadows_catalog(bare) && resolve_unqualified(bare) != stored;
    // The session's temp schema is searched first, written on the path
    // or not (`recomputeNamespacePath`), so its relations are visible.
    let own_temp = temp_schema().is_some_and(|t| t == schema);
    if !hidden && (schema == "pg_catalog" || own_temp || search_path().contains(&schema)) {
        bare.to_string()
    } else {
        format!("{schema}.{bare}")
    }
}

/// Is the path one that can only ever resolve to `public` -- nothing to
/// rewrite?
fn path_is_trivial(path: &[String]) -> bool {
    path.iter().all(|s| !is_user_schema(s))
        && path.iter().any(|s| s == "public")
        // `public` searched before `pg_catalog` reaches a `public` relation
        // a catalog's name would otherwise find (RP-1657).
        && path.iter().position(|s| s == "pg_catalog") < path.iter().position(|s| s == "public")
        && !path.iter().any(|s| s == "information_schema")
        && !session_has_temp()
        && !catalog_holds_user_relations()
}

/// Has a user moved a relation into `pg_catalog` (RP-1853)? A bare name
/// may then be one, found there before `public`, so no path is trivial.
fn catalog_holds_user_relations() -> bool {
    thread_local! {
        /// The answer for the resolve epoch it was computed at, as
        /// [`session_has_temp`] keeps its own.
        static MEMO: std::cell::Cell<Option<(u64, bool)>> = const { std::cell::Cell::new(None) };
    }
    let epoch = resolve_epoch();
    if let Some((e, has)) = MEMO.with(std::cell::Cell::get) {
        if e == epoch {
            return has;
        }
    }
    let has = RELATION_KEYS.with(|k| k.borrow().any_with_prefix("pg_catalog."));
    MEMO.with(|m| m.set(Some((epoch, has))));
    has
}

/// Is a bare `name` one of `information_schema`'s own views, reached on the
/// path before any relation of the name (`RelnameGetRelid` walks the path
/// in order; the session's temp schema first)? Those views keep the
/// qualifier and are found as system relations, not under a stored key.
fn information_schema_view_first(name: &str) -> bool {
    if crate::system_relation("information_schema", name).is_none() {
        return false;
    }
    if let Some(t) = temp_schema() {
        if relation_exists(&relation_key(&t, name)) {
            return false;
        }
    }
    for schema in search_path() {
        if schema == "information_schema" {
            return true;
        }
        if schema_exists(schema.as_str())
            && schema != "pg_catalog"
            && relation_exists(&relation_key(&schema, name))
        {
            return false;
        }
    }
    false
}

thread_local! {
    /// Set while the statement being rewritten is one a client sent, not a
    /// stored definition the server is reading back.
    pub(crate) static AS_SENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Is `name` a relation of `public` that the path does not reach? `public`
/// keeps its relations under their bare names, so with `public` off the
/// path the bare name would still find one PostgreSQL does not see.
fn hidden_in_public(name: &str, path: &[String]) -> bool {
    AS_SENT.with(std::cell::Cell::get)
        && !path.iter().any(|s| s == "public")
        && !name.contains('.')
        && relation_exists(name)
        && resolve_unqualified(name) == name
}

/// A DROP's key for a relation or index `schema.name` whose written
/// schema does not exist. NULs, which no identifier holds, keep it apart
/// from any stored key: a `public` table may be named `"s.t"`.
pub fn missing_schema_key(schema: &str, name: &str) -> String {
    format!("\0{schema}\0{name}")
}

/// The `(schema, name)` a [`missing_schema_key`] was made of.
pub fn missing_schema_of(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix('\0')?.split_once('\0')
}

/// A relation's own name (`RangeVar.relname`), from its key or from the
/// name as written a missing `public` relation has for one.
pub fn relname_of(key: &str) -> String {
    match key.strip_prefix("public.") {
        Some(name) => name.to_string(),
        None => split_key(key).1,
    }
}

/// Is `schema.name` a reference to something a user made in
/// `information_schema` -- any name there that is not one of its own views,
/// which keep the qualifier and are found as system relations? A user's is
/// stored under its key, `information_schema.name`, as a user schema's is.
pub fn user_in_information_schema(schema: &str, name: &str) -> bool {
    schema == "information_schema" && crate::system_relation("information_schema", name).is_none()
}

/// Is `schema.name`, in a builtin schema, stored under its `schema.name`
/// key: what a user made in `information_schema`, or a `public` relation
/// named as a `pg_catalog` one (RP-1657)?
fn keyed_in_builtin(schema: &str, name: &str) -> bool {
    user_in_information_schema(schema, name)
        || (schema == "public" && public_shadows_catalog(name))
        || user_in_pg_catalog(name)
}

/// Is `pg_catalog.name` a relation a user moved into `pg_catalog`
/// (`ALTER ... SET SCHEMA pg_catalog`, RP-1853)? It is stored under its
/// `pg_catalog.name` key, as a user schema's relation is; a system
/// catalog of the name keeps the bare key and wins.
pub fn user_in_pg_catalog(name: &str) -> bool {
    crate::system_relation("pg_catalog", name).is_none()
        && relation_exists(&format!("pg_catalog.{name}"))
}

/// Is `schema.name` a `public` relation the client named and `public` does
/// not hold? Its key is then the name as written (`public.name`), which no
/// relation is stored under, so the lookup that misses reports it as
/// `RangeVarGetRelidExtended` does (RP-1363). The bare key would also find
/// a system catalog, which `public` does not hold either.
/// So is a `pg_catalog` relation PostgreSQL does not have: its lookup by
/// the bare name would report `relation "name"` where PostgreSQL reports
/// `relation "pg_catalog.name"` (RP-1669).
fn missing_in_public(schema: &str, name: &str) -> bool {
    AS_SENT.with(std::cell::Cell::get)
        && match schema {
            "public" => !relation_exists(&relation_key("public", name)),
            "pg_catalog" => crate::not_a_pg_catalog_relation(name) && !user_in_pg_catalog(name),
            _ => false,
        }
}

/// Resolve each bare call of a built-in's name that a user function of
/// the same name could also answer, as PostgreSQL resolves it over every
/// candidate on the path (`pg_catalog` first): a call the user function
/// wins is rewritten to its qualified name, which is the only one it
/// answers to (`UserFn::answers_to`). A call whose argument types are not
/// known before planning (a column) is given to the user function, as
/// every bare call of it was before.
pub fn resolve_shadowed_calls(
    node: &mut N,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> crate::Result<()> {
    let user = crate::correlated::user_functions();
    if !user
        .iter()
        .any(|u| crate::funcsig::is_builtin_function_name(&u.name))
    {
        return Ok(());
    }
    // A walk of the whole statement: a cancellation point first and every
    // so many nodes, as between every pass (a 200,000-item `IN` list walks
    // for a while).
    crate::cancel::check()?;
    let path = search_path();
    // `pg_catalog` is searched first unless the path places it.
    let catalog_at = path.iter().position(|p| p == "pg_catalog");
    // The tables the statement reads, for a column argument's type.
    let tables: Vec<TableDef> = node
        .nodes()
        .into_iter()
        .filter_map(|(n, _, _, _)| match n {
            pg_query::NodeRef::RangeVar(r) => lookup(&r.relname),
            _ => None,
        })
        .collect();
    let column_type = |c: &pg_query::protobuf::ColumnRef| -> Option<String> {
        let name = match c.fields.last()?.node.as_ref()? {
            N::String(s) => s.sval.clone(),
            _ => return None,
        };
        let mut types = tables
            .iter()
            .filter_map(|t| t.columns.iter().find(|col| col.name == name))
            .map(|col| col.pg_type.clone());
        let first = types.next()?;
        types.all(|t| t == first).then_some(first)
    };
    // SAFETY: the pointers `nodes_mut` hands out point into `node`, which
    // outlives the loop and is not otherwise touched while they are used.
    let nodes = unsafe { node.nodes_mut() };
    crate::cancel::check()?;
    unsafe {
        for (i, (n, _, _)) in nodes.into_iter().enumerate() {
            if i % 4096 == 0 {
                crate::cancel::check()?;
            }
            let pg_query::NodeMut::FuncCall(f) = n else {
                continue;
            };
            let f = &mut *f;
            let [only] = f.funcname.as_slice() else {
                continue;
            };
            let Some(N::String(name)) = only.node.as_ref() else {
                continue;
            };
            let name = name.sval.clone();
            if !crate::funcsig::is_builtin_function_name(&name) {
                continue;
            }
            // The user functions of the name, earliest schema on the path.
            let mut candidates: Vec<&crate::correlated::UserFn> = user
                .iter()
                .filter(|u| u.name == name && path.contains(&u.schema))
                .collect();
            candidates.sort_by_key(|u| path.iter().position(|p| *p == u.schema));
            let Some(u) = candidates
                .iter()
                .find(|u| u.arg_types.len() == f.args.len() || u.variadic)
            else {
                continue;
            };
            let args: Option<Vec<String>> = f
                .args
                .iter()
                .map(|a| match a.node.as_ref() {
                    Some(N::AConst(c))
                        if c.isnull
                            || matches!(c.val, Some(pg_query::protobuf::a_const::Val::Sval(_))) =>
                    {
                        Some("unknown".to_string())
                    }
                    Some(N::ColumnRef(c)) => column_type(c),
                    Some(N::ParamRef(_)) => None,
                    _ => {
                        let t = crate::static_type(a, &bson::Bson::Null);
                        (!t.is_empty() && t != "unknown").then_some(t)
                    }
                })
                .collect();
            let catalog_first = match (catalog_at, path.iter().position(|p| *p == u.schema)) {
                (Some(c), Some(s)) => c < s,
                _ => true,
            };
            let user_wins = match &args {
                Some(args) => {
                    !crate::funcsig::builtin_beats(&name, args, &u.arg_types, catalog_first)
                }
                None => true,
            };
            if user_wins {
                f.funcname.insert(0, string_node(u.schema.clone()));
            }
        }
    }
    Ok(())
}

/// The catalog key of the user type a statement names by `parts`: a
/// qualified name's own, an unqualified one's through the search path (the
/// first schema holding it, else `public`'s).
pub fn type_key(parts: &[String]) -> String {
    match parts {
        [bare] => {
            let key = crate::pgtypes::user_type_key(bare);
            match type_schema_of(&key) {
                Some(schema) => relation_key(&schema, &key),
                None => key,
            }
        }
        [schema, bare] if schema == "public" => crate::pgtypes::user_type_key(bare),
        [schema, bare] if schema == "pg_temp" => match temp_schema() {
            Some(t) => relation_key(&t, bare),
            None => parts.join("."),
        },
        _ => parts.join("."),
    }
}

/// The schemas an unqualified user type name is looked up in, in
/// `activeSearchPath`'s order (`recomputeNamespacePath`): the session's
/// temporary schema first, once it exists, unless the path names
/// `pg_temp` itself, which puts it there; then `pg_catalog`, unless the
/// path names that; then the path. Only `pg_catalog`'s user types are
/// looked for there ([`type_in`]): [`resolve_type_names`] checks a
/// temporary type ahead of the built-ins, and every other after. Relations
/// and types are found in the temporary schema; functions and operators
/// never are (`FuncnameGetCandidates`).
pub(crate) fn type_search_order() -> Vec<String> {
    let temp = temp_schema_in_use();
    let path = search_path();
    let explicit = |name: &str| path.iter().any(|s| s == name);
    let mut out: Vec<String> = Vec::with_capacity(path.len() + 2);
    if !explicit("pg_temp") {
        out.extend(temp.clone());
    }
    if !explicit("pg_catalog") {
        out.push("pg_catalog".into());
    }
    for s in path {
        match s.as_str() {
            "pg_temp" => out.extend(temp.clone()),
            _ => out.push(s),
        }
    }
    out
}

/// The schema holding the user type an unqualified `name` (a catalog key's
/// last part) names, as `TypenameGetTypid` finds it: the first in
/// [`type_search_order`] that has one.
pub fn type_schema_of(name: &str) -> Option<String> {
    type_search_order().into_iter().find(|s| type_in(s, name))
}

/// Does `schema` hold the user type `name`? A built-in's name is one of
/// `pg_catalog`'s, which is not asked here.
fn type_in(schema: &str, name: &str) -> bool {
    if schema == "pg_catalog" {
        catalog_user_type(name)
    } else {
        crate::column_type_exists(&relation_key(schema, name))
    }
}

/// A stored user type's name (`name` for `public`'s, `schema.name`
/// otherwise) as `format_type_be` prints it: bare when `TypeIsVisible`,
/// that is when looking the bare name up finds this very type
/// ([`type_schema_of`]: the session's temporary schema first, then the
/// path), qualified otherwise. So a temporary table's row type prints
/// bare, and a `public` type a temporary one of its name hides prints
/// `public.t`.
pub fn type_visible_name(stored: &str) -> String {
    let (schema, bare) = match stored.split_once('.') {
        Some((s, b)) => (s, b),
        None => ("public", stored),
    };
    if type_schema_of(bare).as_deref() == Some(schema) {
        bare.to_string()
    } else {
        format!("{schema}.{bare}")
    }
}

/// A relation's catalog key as `getRelationDescription` prints it: bare
/// when `RelationIsVisible`, that is when [`resolve_unqualified`] of the
/// bare name finds this relation (a temporary one included), qualified
/// otherwise.
pub fn relation_visible_name(key: &str) -> String {
    let (schema, bare) = match key.split_once('.') {
        Some((s, b)) => (s, b),
        None => ("public", key),
    };
    // The session's temp schema is searched first: all of it is visible.
    if resolve_unqualified(bare) == key || temp_schema().is_some_and(|t| t == schema) {
        bare.to_string()
    } else {
        format!("{schema}.{bare}")
    }
}

/// Resolve each unqualified user type name through the search path, as
/// PostgreSQL's `TypenameGetTypid` does: `mood` is the first schema's on
/// the path that has one (`pg_catalog`'s built-ins first), so it is
/// rewritten to `s.mood` when that is another schema's than `public`; and a
/// `public` type the path does not reach is 42704, as a client wrote it.
pub fn resolve_type_names(node: &mut N) -> Result<()> {
    let path = search_path();
    let public_on_path = path.iter().any(|s| s == "public");
    let temp = temp_schema_in_use();
    // A `database.schema.type` naming the current database (checked by
    // `check_type_schemas`) is looked up as `schema.type`.
    let strip_db = |tn: &mut pg_query::protobuf::TypeName| {
        if tn.names.len() == 3 && crate::db_qualified(tn.location) {
            tn.names.remove(0);
        }
    };
    if public_on_path
        && temp.is_none()
        && path.iter().all(|s| !is_user_schema(s))
        && !has_catalog_user_types()
        && !crate::any_db_qualified()
    {
        return Ok(());
    }
    let schema_node = |schema: &str| pg_query::protobuf::Node {
        node: Some(N::String(pg_query::protobuf::String {
            sval: schema.to_string(),
        })),
    };
    let temp_before_catalog = {
        let at = |n: &str| path.iter().position(|s| s == n);
        match (at("pg_temp"), at("pg_catalog")) {
            (Some(t), Some(c)) => t < c,
            (Some(_), None) => false,
            (None, _) => true,
        }
    };
    // `hidden_is_error`: a `public` type the path does not reach is 42704 at
    // its name (a column's, a cast's), or with no position (a DDL
    // statement's object, which otherwise only takes the schema the path
    // finds, leaving "does not exist" to the statement). A DROP's
    // IF EXISTS turns the 42704 into its notice, below.
    let resolve_with =
        |tn: &mut pg_query::protobuf::TypeName, hidden_is_error: bool| -> Result<()> {
            if tn.pct_type {
                return Ok(());
            }
            if hidden_is_error {
                strip_db(tn);
            }
            // `pg_temp.t` is the session's temporary schema's `t`
            // (`LookupExplicitNamespace`), keyed under the schema's own name.
            if let (Some(t), [first, _]) = (temp.as_deref(), tn.names.as_slice()) {
                if matches!(first.node.as_ref(), Some(N::String(s)) if s.sval == "pg_temp") {
                    tn.names[0] = schema_node(t);
                }
                return Ok(());
            }
            if tn.names.len() != 1 {
                return Ok(());
            }
            let Some(N::String(name)) = tn.names[0].node.as_ref() else {
                return Ok(());
            };
            let name = name.sval.clone();
            // The temporary schema is searched ahead of `pg_catalog` unless the
            // path places `pg_temp` after it (`recomputeNamespacePath`), so a
            // temporary row type hides a built-in of its name.
            if let Some(t) = temp.as_deref() {
                if temp_before_catalog && crate::column_type_exists(&relation_key(t, &name)) {
                    tn.names.insert(0, schema_node(t));
                    return Ok(());
                }
            }
            if crate::pgtypes::is_builtin_type(&name) {
                return Ok(());
            }
            if let Some(schema) = type_schema_of(&name) {
                if schema != "public" {
                    tn.names.insert(0, schema_node(&schema));
                }
                return Ok(());
            }
            // A `public` type the path does not reach: `public` keeps its
            // types under their bare names, so the bare key would still
            // find one `LookupTypeName`, searching only the path, does not.
            if !public_on_path && type_hidden_in_public(&name) {
                let at = hidden_is_error.then_some(tn.location);
                return Err(type_not_on_path(&name, at));
            }
            Ok(())
        };
    let resolve = |tn: &mut pg_query::protobuf::TypeName| resolve_with(tn, true);
    let object = |tn: &mut pg_query::protobuf::TypeName| resolve_with(tn, false);
    // The walk does not reach a CREATE / ALTER TABLE's own columns.
    let columns = |elts: &mut [pg_query::protobuf::Node]| -> Result<()> {
        for e in elts {
            if let Some(N::ColumnDef(cd)) = e.node.as_mut() {
                if let Some(tn) = cd.type_name.as_mut() {
                    resolve(tn)?;
                }
            }
        }
        Ok(())
    };
    match node {
        N::CreateStmt(c) => columns(&mut c.table_elts)?,
        // Nor the type a domain is made over.
        N::CreateDomainStmt(d) => {
            if let Some(tn) = d.type_name.as_mut() {
                resolve(tn)?;
            }
        }
        // Nor a routine's signature: each parameter's type (a RETURNS TABLE
        // column's too) and the result's, which `ProcedureCreate` records
        // by oid, so as the path finds them when the routine is made.
        N::CreateFunctionStmt(f) => {
            for p in &mut f.parameters {
                if let Some(N::FunctionParameter(fp)) = p.node.as_mut() {
                    if let Some(tn) = fp.arg_type.as_mut() {
                        resolve(tn)?;
                    }
                }
            }
            if let Some(tn) = f.return_type.as_mut() {
                resolve(tn)?;
            }
        }
        N::AlterTableStmt(a) => {
            for cmd in &mut a.cmds {
                if let Some(N::AlterTableCmd(c)) = cmd.node.as_mut() {
                    if let Some(def) = c.def.as_deref_mut() {
                        columns(std::slice::from_mut(def))?;
                    }
                }
            }
        }
        // Nor the type a DROP / ALTER / COMMENT names, which `LookupTypeName`
        // finds through the path as it does a column's: after `set
        // search_path = s`, `drop type t` drops `s.t`. A `public` type the
        // path does not reach is not found (RP-1219): it stays in the list
        // as written, and the DROP's lookup of each name in turn
        // (`find_drop_targets`, as `RemoveObjects`) raises its 42704, or
        // under IF EXISTS its notice, in the statement's order (RP-1371).
        N::DropStmt(d) if names_type(d.remove_type) => {
            let mut kept = Vec::with_capacity(d.objects.len());
            for mut o in std::mem::take(&mut d.objects) {
                let sent = match o.node.as_ref() {
                    Some(N::TypeName(tn)) => Some((tn.clone(), crate::type_name_to_string(tn))),
                    _ => None,
                };
                match type_object(&mut o, &object) {
                    // Errors and notices print the name as written, so a
                    // rewritten one carries it (`drop_type_target`).
                    Ok(()) => kept.push(match sent {
                        Some((tn, written)) if o.node != Some(N::TypeName(tn.clone())) => {
                            pg_query::protobuf::Node {
                                node: Some(N::List(pg_query::protobuf::List {
                                    items: vec![o, schema_node(&written)],
                                })),
                            }
                        }
                        _ => o,
                    }),
                    Err(Error::UndefinedObject(m)) => match sent {
                        Some((_, written)) => kept.push(pg_query::protobuf::Node {
                            node: Some(N::List(pg_query::protobuf::List {
                                items: vec![o, schema_node(&written), schema_node(UNREACHABLE)],
                            })),
                        }),
                        None => return Err(Error::UndefinedObject(m)),
                    },
                    Err(e) => return Err(e),
                }
            }
            d.objects = kept;
        }
        N::RenameStmt(r) if names_type(r.rename_type) => {
            if let Some(o) = r.object.as_deref_mut() {
                type_object(o, &object)?;
            }
        }
        N::AlterOwnerStmt(a) if names_type(a.object_type) => {
            if let Some(o) = a.object.as_deref_mut() {
                type_object(o, &object)?;
            }
        }
        N::AlterObjectSchemaStmt(a) if names_type(a.object_type) => {
            if let Some(o) = a.object.as_deref_mut() {
                type_object(o, &object)?;
            }
        }
        N::CommentStmt(c) if names_type(c.objtype) => {
            if let Some(o) = c.object.as_deref_mut() {
                type_object(o, &object)?;
            }
        }
        // Nor a routine's signature, whose argument types
        // `LookupFuncWithArgs` looks up with `LookupTypeName`, through the
        // path, as CREATE FUNCTION recorded them (RP-1396). A `public` type
        // the path does not reach is 42704 with no position; a DROP's IF
        // EXISTS makes that its notice and skips the routine
        // (`does_not_exist_skipping`).
        N::DropStmt(d)
            if crate::routine_object_type(d.remove_type) || signed_object(d.remove_type) =>
        {
            let mut kept = Vec::with_capacity(d.objects.len());
            for mut o in std::mem::take(&mut d.objects) {
                match routine_signature(&mut o, &object) {
                    Ok(()) => kept.push(o),
                    Err(Error::UndefinedObject(m)) if d.missing_ok => {
                        crate::fts::planner_notice(&format!("{m}, skipping"));
                    }
                    Err(e) => return Err(e),
                }
            }
            d.objects = kept;
        }
        N::RenameStmt(r) if crate::routine_object_type(r.rename_type) => {
            if let Some(o) = r.object.as_deref_mut() {
                routine_signature(o, &object)?;
            }
        }
        N::AlterOwnerStmt(a) if crate::routine_object_type(a.object_type) => {
            if let Some(o) = a.object.as_deref_mut() {
                routine_signature(o, &object)?;
            }
        }
        N::AlterObjectSchemaStmt(a) if crate::routine_object_type(a.object_type) => {
            if let Some(o) = a.object.as_deref_mut() {
                routine_signature(o, &object)?;
            }
        }
        N::CommentStmt(c) if crate::routine_object_type(c.objtype) => {
            if let Some(o) = c.object.as_deref_mut() {
                routine_signature(o, &object)?;
            }
        }
        N::AlterFunctionStmt(a) if crate::routine_object_type(a.objtype) => {
            if let Some(f) = a.func.as_mut() {
                routine_args(f, &object)?;
            }
        }
        N::GrantStmt(g) if crate::routine_object_type(g.objtype) => {
            for o in &mut g.objects {
                routine_signature(o, &object)?;
            }
        }
        // Nor CREATE OPERATOR's operand types or CREATE AGGREGATE's
        // argument and state types, which `DefineOperator` /
        // `DefineAggregate` look up with `typenameTypeId`, through the path
        // (RP-1927). The support functions are then found by those types.
        N::DefineStmt(d) => {
            for a in &mut d.args {
                match a.node.as_mut() {
                    Some(N::List(l)) => {
                        for p in &mut l.items {
                            if let Some(N::FunctionParameter(fp)) = p.node.as_mut() {
                                if let Some(tn) = fp.arg_type.as_mut() {
                                    resolve(tn)?;
                                }
                            }
                        }
                    }
                    Some(N::FunctionParameter(fp)) => {
                        if let Some(tn) = fp.arg_type.as_mut() {
                            resolve(tn)?;
                        }
                    }
                    _ => {}
                }
            }
            for e in &mut d.definition {
                if let Some(N::DefElem(de)) = e.node.as_mut() {
                    if let Some(N::TypeName(tn)) =
                        de.arg.as_deref_mut().and_then(|a| a.node.as_mut())
                    {
                        resolve(tn)?;
                    }
                }
            }
        }
        N::AlterDomainStmt(a) => type_name_list(&mut a.type_name, &object)?,
        N::AlterEnumStmt(a) => type_name_list(&mut a.type_name, &object)?,
        N::AlterTypeStmt(a) => type_name_list(&mut a.type_name, &object)?,
        _ => {}
    }
    // Nor an expression a definition keeps: a default, a check, a trigger's
    // WHEN.
    crate::stored_names::each_expression(node, &mut |n| resolve_expr_types(n, &resolve))?;
    resolve_tree_types(node, &resolve)
}

/// Resolve every type name in `node`'s tree with `resolve`. `nodes_mut` is
/// pg_query's walk for the relations a statement names: it does not descend
/// into an `ARRAY[...]`'s elements, a COLLATE's, IS TRUE's, a named
/// argument's or an indirection's argument, an aggregate's FILTER / ORDER
/// BY or a window's PARTITION BY / ORDER BY, a CASE's operand, an
/// `x IN (subquery)`'s tested expression, XML arguments, a VALUES list,
/// LIMIT / OFFSET, a WINDOW clause or RETURNING (RP-1396). Each of those
/// ([`unwalked_children`]) is walked here as an expression
/// ([`resolve_expr_types`]). Resolving a name
/// twice leaves it as the first pass did.
fn resolve_tree_types(
    node: &mut N,
    resolve: &dyn Fn(&mut pg_query::protobuf::TypeName) -> Result<()>,
) -> Result<()> {
    use pg_query::NodeMut as M;
    let mut expr = |n: &mut pg_query::protobuf::Node| resolve_expr_types(n, resolve);
    // SAFETY: the pointers `nodes_mut` hands out point into `node`, which
    // outlives the loop and is not otherwise touched while they are used.
    unsafe {
        for (n, _, _) in node.nodes_mut() {
            match &n {
                M::TypeName(tn) => resolve(&mut **tn)?,
                M::TypeCast(tc) => {
                    if let Some(tn) = (**tc).type_name.as_mut() {
                        resolve(tn)?;
                    }
                }
                M::ColumnDef(cd) => {
                    if let Some(tn) = (**cd).type_name.as_mut() {
                        resolve(tn)?;
                    }
                }
                M::XmlSerialize(x) => {
                    if let Some(tn) = (**x).type_name.as_mut() {
                        resolve(tn)?;
                    }
                }
                _ => {}
            }
            unwalked_children(n, &mut expr)?;
        }
    }
    Ok(())
}

/// Each child of `n` that `nodes_mut`, whose node it is, does not descend
/// into (listed at [`resolve_tree_types`]).
///
/// # Safety
/// `n` points into a tree that outlives the call and that nothing else
/// touches meanwhile.
unsafe fn unwalked_children(
    n: pg_query::NodeMut,
    visit: &mut dyn FnMut(&mut pg_query::protobuf::Node) -> Result<()>,
) -> Result<()> {
    use pg_query::protobuf::Node;
    use pg_query::NodeMut as M;
    let mut found: Vec<&mut Node> = Vec::new();
    unsafe {
        match n {
            // `(row(1)::t).a`, `(array['a'::e])[1]`, and a subscript's
            // bounds.
            M::AIndirection(a) => {
                let a = &mut *a;
                found.extend(a.arg.as_deref_mut());
                for ind in &mut a.indirection {
                    if let Some(N::AIndices(idx)) = ind.node.as_mut() {
                        found.extend(idx.lidx.as_deref_mut());
                        found.extend(idx.uidx.as_deref_mut());
                    }
                }
            }
            M::AArrayExpr(a) => found.extend(&mut (*a).elements),
            M::CollateClause(c) => found.extend((*c).arg.as_deref_mut()),
            M::BooleanTest(t) => found.extend((*t).arg.as_deref_mut()),
            M::NamedArgExpr(a) => found.extend((*a).arg.as_deref_mut()),
            M::GroupingFunc(g) => found.extend(&mut (*g).args),
            M::XmlExpr(x) => {
                let x = &mut *x;
                found.extend(&mut x.named_args);
                found.extend(&mut x.args);
            }
            M::XmlSerialize(x) => found.extend((*x).expr.as_deref_mut()),
            M::FuncCall(f) => {
                let f = &mut *f;
                found.extend(&mut f.agg_order);
                found.extend(f.agg_filter.as_deref_mut());
                if let Some(w) = f.over.as_deref_mut() {
                    found.extend(&mut w.partition_clause);
                    found.extend(&mut w.order_clause);
                }
            }
            M::CaseExpr(c) => found.extend((*c).arg.as_deref_mut()),
            M::SubLink(l) => found.extend((*l).testexpr.as_deref_mut()),
            M::SelectStmt(s) => {
                let s = &mut *s;
                found.extend(&mut s.values_lists);
                found.extend(s.limit_count.as_deref_mut());
                found.extend(s.limit_offset.as_deref_mut());
                found.extend(&mut s.window_clause);
            }
            M::InsertStmt(s) => found.extend(&mut (*s).returning_list),
            M::UpdateStmt(s) => found.extend(&mut (*s).returning_list),
            M::DeleteStmt(s) => found.extend(&mut (*s).returning_list),
            _ => {}
        }
    }
    found.into_iter().try_for_each(visit)
}

/// The subqueries of `node`'s tree its own walk does not reach -- one in a
/// VALUES list, `insert into t values ((select max(id) + 1 from t))` -- and
/// theirs: each a statement `nodes_mut` walks. Pointers into `node`.
fn unwalked_subqueries(node: &mut N) -> Result<Vec<*mut N>> {
    let mut found: Vec<*mut N> = Vec::new();
    let mut at = 0;
    let subquery = |n: &mut pg_query::protobuf::Node, found: &mut Vec<*mut N>| {
        crate::walk_expr(n, &mut |n| {
            if let Some(N::SubLink(sl)) = n.node.as_mut() {
                found.extend(
                    sl.subselect
                        .as_deref_mut()
                        .and_then(|s| s.node.as_mut())
                        .map(|s| s as *mut N),
                );
            }
            Ok(())
        })
    };
    // SAFETY: every pointer points into `node`, which outlives the loop and
    // is changed by nothing meanwhile.
    unsafe {
        for (n, _, _) in node.nodes_mut() {
            unwalked_children(n, &mut |c| subquery(c, &mut found))?;
        }
        while let Some(&root) = found.get(at) {
            at += 1;
            for (n, _, _) in (*root).nodes_mut() {
                unwalked_children(n, &mut |c| subquery(c, &mut found))?;
            }
        }
    }
    Ok(found)
}

/// Resolve the type names in an expression: each cast's, and a subquery's
/// through the statement walk ([`resolve_tree_types`]), which
/// `walk_expr` does not enter.
fn resolve_expr_types(
    node: &mut pg_query::protobuf::Node,
    resolve: &dyn Fn(&mut pg_query::protobuf::TypeName) -> Result<()>,
) -> Result<()> {
    crate::walk_expr(node, &mut |n| {
        match n.node.as_mut() {
            Some(N::TypeCast(tc)) => {
                if let Some(tn) = tc.type_name.as_mut() {
                    resolve(tn)?;
                }
            }
            Some(N::SubLink(sl)) => {
                if let Some(sub) = sl.subselect.as_deref_mut().and_then(|s| s.node.as_mut()) {
                    resolve_tree_types(sub, resolve)?;
                }
            }
            _ => {}
        }
        Ok(())
    })
}

/// Does `public` hold a type named `name` (a type the path's own schemas
/// do not), in a statement as its client sent it?
fn type_hidden_in_public(name: &str) -> bool {
    AS_SENT.with(std::cell::Cell::get) && crate::column_type_exists(name)
}

/// The third item of a DROP TYPE object `[TypeName, written, mark]` whose
/// type only `public` holds, with `public` off the path: `LookupTypeName`
/// does not find it, and `drop_type_target` marks it unreachable. A NUL,
/// which no identifier holds.
pub(crate) const UNREACHABLE: &str = "\0unreachable";

/// PostgreSQL's 42704 for a type the path does not reach: at the name's
/// `location`, or with none for a DDL statement's object, which
/// `get_object_address_type` looks up outside any expression.
fn type_not_on_path(name: &str, location: Option<i32>) -> Error {
    match location {
        Some(l) => crate::set_error_location(l),
        None => crate::set_error_unpositioned(),
    }
    Error::UndefinedObject(format!("type \"{name}\" does not exist"))
}

/// Does a DDL statement's object type name a type (`TYPE` or `DOMAIN`)?
fn names_type(object_type: i32) -> bool {
    use pg_query::protobuf::ObjectType;
    matches!(
        ObjectType::try_from(object_type),
        Ok(ObjectType::ObjectType | ObjectType::ObjectDomain)
    )
}

/// Resolve a DDL statement's type object: a `TypeName` (`DROP TYPE`,
/// `COMMENT ON TYPE`) or the `any_name` list the grammar keeps for
/// `ALTER TYPE ... RENAME` / `OWNER TO` / `SET SCHEMA`.
fn type_object(
    o: &mut pg_query::protobuf::Node,
    resolve: &dyn Fn(&mut pg_query::protobuf::TypeName) -> Result<()>,
) -> Result<()> {
    match o.node.as_mut() {
        Some(N::TypeName(tn)) => resolve(tn),
        Some(N::List(l)) => type_name_list(&mut l.items, resolve),
        _ => Ok(()),
    }
}

/// Resolve the argument types of a statement's routine object (an
/// `ObjectWithArgs`), as `LookupFuncWithArgs` looks each up.
/// An operator or an aggregate, named with its argument types as a routine
/// is (`ObjectWithArgs`).
fn signed_object(t: i32) -> bool {
    use pg_query::protobuf::ObjectType;
    matches!(
        ObjectType::try_from(t),
        Ok(ObjectType::ObjectOperator | ObjectType::ObjectAggregate)
    )
}

fn routine_signature(
    o: &mut pg_query::protobuf::Node,
    resolve: &dyn Fn(&mut pg_query::protobuf::TypeName) -> Result<()>,
) -> Result<()> {
    match o.node.as_mut() {
        Some(N::ObjectWithArgs(ow)) => routine_args(ow, resolve),
        _ => Ok(()),
    }
}

fn routine_args(
    ow: &mut pg_query::protobuf::ObjectWithArgs,
    resolve: &dyn Fn(&mut pg_query::protobuf::TypeName) -> Result<()>,
) -> Result<()> {
    if ow.args_unspecified {
        return Ok(());
    }
    for a in &mut ow.objargs {
        if let Some(N::TypeName(tn)) = a.node.as_mut() {
            resolve(tn)?;
        }
    }
    Ok(())
}

/// Resolve an `any_name` list naming a type, as its `TypeName` would be.
fn type_name_list(
    names: &mut Vec<pg_query::protobuf::Node>,
    resolve: &dyn Fn(&mut pg_query::protobuf::TypeName) -> Result<()>,
) -> Result<()> {
    let mut tn = pg_query::protobuf::TypeName {
        names: std::mem::take(names),
        location: -1,
        ..Default::default()
    };
    let resolved = resolve(&mut tn);
    *names = tn.names;
    resolved
}

/// A bare relation name in a string literal the statement turns into a
/// `regclass`:a `::regclass` cast of one, or the first argument of the
/// sequence functions, which take a regclass. With its location.
///
/// # Safety
/// `n` must point at a live node, as `nodes_mut` hands out.
unsafe fn regclass_literal(n: &pg_query::NodeMut) -> Option<(String, i32)> {
    use pg_query::protobuf::a_const::Val;
    let literal = |c: &pg_query::protobuf::Node| match c.node.as_ref() {
        Some(N::AConst(a)) => match a.val.as_ref() {
            Some(Val::Sval(s)) if !s.sval.contains('.') && !s.sval.contains('"') => {
                Some((s.sval.trim().to_ascii_lowercase(), a.location))
            }
            _ => None,
        },
        _ => None,
    };
    match n {
        pg_query::NodeMut::TypeCast(tc) => {
            // SAFETY: the caller's contract -- `tc` points at a live node.
            let tc = unsafe { &**tc };
            let names: Vec<&str> = tc
                .type_name
                .as_ref()?
                .names
                .iter()
                .filter_map(|n| match n.node.as_ref() {
                    Some(N::String(s)) => Some(s.sval.as_str()),
                    _ => None,
                })
                .collect();
            if !matches!(names.as_slice(), ["regclass"] | ["pg_catalog", "regclass"]) {
                return None;
            }
            literal(tc.arg.as_deref()?)
        }
        pg_query::NodeMut::FuncCall(f) => {
            // SAFETY: as above.
            let f = unsafe { &**f };
            let name = match f.funcname.as_slice() {
                [n] | [_, n] => match n.node.as_ref() {
                    Some(N::String(s)) => s.sval.as_str(),
                    _ => return None,
                },
                _ => return None,
            };
            if !matches!(name, "nextval" | "currval" | "setval") {
                return None;
            }
            literal(f.args.first()?)
        }
        _ => None,
    }
}

/// A statement whose expressions this server keeps as text and evaluates
/// later -- an index or statistics key, a trigger's WHEN, a publication's
/// or COPY FROM's WHERE -- is analysed by PostgreSQL as it runs, where
/// `regclassin` looks a `'name'::regclass` literal up: a missing relation
/// is 42P01 at the literal, whether or not any row is ever evaluated.
pub(crate) fn resolve_analysed_regclass_literals(node: &mut N) -> Result<()> {
    if !matches!(
        &*node,
        N::IndexStmt(_)
            | N::CreateStatsStmt(_)
            | N::CreateTrigStmt(_)
            | N::CopyStmt(_)
            | N::CreatePublicationStmt(_)
            | N::AlterPublicationStmt(_)
    ) {
        return Ok(());
    }
    resolve_regclass_literals_in(node)
}

/// Look up every `'name'::regclass` literal (and sequence function's
/// argument) under `node`, as `regclassin` does at analysis: the first
/// missing relation is 42P01 at its literal.
pub(crate) fn resolve_regclass_literals_in(node: &mut N) -> Result<()> {
    // SAFETY: the pointers `nodes_mut` hands out point into `node`, which
    // outlives the loop and is not otherwise touched while they are used.
    unsafe {
        for (n, _, _) in node.nodes_mut() {
            if let Some((name, location)) = regclass_literal(&n) {
                if let Err(e) = crate::resolve_regclass(&name) {
                    crate::set_regclass_literal_location(location);
                    if location >= 0 {
                        crate::set_error_location(location);
                    }
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

/// Is `name` a TOAST table's, `pg_toast_<oid>`?
fn is_toast_table_name(name: &str) -> bool {
    name.strip_prefix("pg_toast_")
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// PostgreSQL's answer for a relation no schema on the path holds.
fn not_on_path(name: &str, location: i32) -> Error {
    if location >= 0 {
        crate::set_error_location(location);
    }
    Error::NotOnPath(name.to_string())
}

/// `RangeVarGetRelid`'s `LookupExplicitNamespace`: a by-name lookup
/// without `missing_ok` whose schema does not exist is 3F000 with no
/// position, before the relation is looked for (RP-1683). Under
/// `missing_ok` the namespace lookup does not raise, and the statement
/// skips the relation as missing.
fn missing_schema_first(r: &RangeVar, missing_ok: bool) -> Result<()> {
    if !missing_ok
        && !r.schemaname.is_empty()
        && !r.schemaname.starts_with("pg_temp")
        && r.catalogname.is_empty()
        && !explicit_schema_exists(&r.schemaname)
    {
        return Err(Error::Sqlstate(
            "3F000",
            format!("schema \"{}\" does not exist", r.schemaname),
        ));
    }
    Ok(())
}

/// Rewrite the relation a utility statement finds by name
/// (`RangeVarGetRelid`), where the general walk does not reach it. One
/// `public` holds and the path does not reach is not found: 42P01, or under
/// IF EXISTS the name as written (`public.t`), which no relation is stored
/// under, so the statement skips it with its notice.
fn qualify_by_name(
    r: &mut RangeVar,
    ctes: &[String],
    path: &[String],
    missing_ok: bool,
) -> Result<()> {
    missing_schema_first(r, missing_ok)?;
    if r.schemaname.is_empty() && hidden_in_public(&r.relname, path) {
        if !missing_ok {
            return Err(not_on_path(&r.relname, r.location));
        }
        r.relname = format!("public.{}", r.relname);
        return Ok(());
    }
    qualify_reference(r, ctes, path_is_trivial(path));
    drop_added_alias(r);
    Ok(())
}

pub(crate) fn relation_exists(key: &str) -> bool {
    // Every unqualified name is looked for in the temp schema first, and
    // nothing is there while the session holds no temp relation: answered
    // without the lookups below, which a miss makes walk every relation.
    if let Some(t) = temp_schema() {
        if key.len() > t.len()
            && key.starts_with(t.as_str())
            && key.as_bytes()[t.len()] == b'.'
            && !session_has_temp()
        {
            return false;
        }
    }
    RELATION_KEYS.with(|k| k.borrow().contains(key)) || crate::user_relation_named(key)
}

/// The key an UNQUALIFIED reference resolves to: the first schema on the path
/// holding it, else the bare name (whose lookup then fails as PostgreSQL's
/// does, naming what the user wrote).
pub fn resolve_unqualified(name: &str) -> String {
    resolve_beside(name, None)
}

/// [`resolve_unqualified`] while a table is made, whose key is `making`: its
/// own constraints find it as if it were there already.
fn resolve_beside(name: &str, making: Option<&str>) -> String {
    let relation_exists = |key: &str| making == Some(key) || relation_exists(key);
    // The session may have no temp schema until this table makes it.
    if let Some(key) = making.filter(|k| k.starts_with("pg_temp_") && split_key(k).1 == name) {
        return key.to_string();
    }
    // The session's temp schema is searched first for relations, as
    // PostgreSQL's implicit `pg_temp` is.
    if let Some(t) = temp_schema() {
        let key = relation_key(&t, name);
        if relation_exists(&key) {
            return key;
        }
    }
    let mut path = search_path();
    if !path.iter().any(|s| s == "pg_catalog") {
        path.insert(0, "pg_catalog".into());
    }
    for schema in path {
        if schema == "pg_catalog" {
            // Where the path reaches `pg_catalog` (first, unless it is
            // named later), its relation wins a `public` one of the name.
            if public_shadows_catalog(name) {
                return name.to_string();
            }
            if user_in_pg_catalog(name) {
                return format!("pg_catalog.{name}");
            }
            continue;
        }
        if !schema_exists(schema.as_str()) {
            continue;
        }
        let key = relation_key(&schema, name);
        if relation_exists(&key) {
            return key;
        }
    }
    name.to_string()
}

/// The schema an unqualified CREATE lands in: the first the path names that
/// exists (`recomputeNamespacePath`'s `activeCreationNamespace`). That may be
/// `pg_catalog`, which is skipped only where it is implicit, so not in
/// [`search_path`]. `information_schema` is a schema like any other here.
pub fn creation_schema() -> Result<String> {
    creation_schema_on(search_path())
        .ok_or_else(|| Error::Sqlstate("3F000", "no schema has been selected to create in".into()))
}

/// `current_schema()`: the first schema of the path that exists
/// (`fetch_search_path(false)`), `None` when none does.
pub fn current_schema() -> Option<String> {
    search_path().into_iter().find_map(|s| match s.as_str() {
        "pg_temp" => temp_schema_in_use(),
        _ => schema_exists(&s).then_some(s),
    })
}

fn creation_schema_on(path: Vec<String>) -> Option<String> {
    path.into_iter().find(|s| schema_exists(s))
}

/// The key of a relation to be made in `pg_catalog`. One a system relation
/// has keeps its bare name, which finds it (42P07); any other is refused
/// once its name is known to be free, under its own key (`heap_create`).
fn catalog_target_key(name: &str) -> String {
    if crate::system_relation("pg_catalog", name).is_some() {
        name.to_string()
    } else {
        relation_key("pg_catalog", name)
    }
}

/// The key of a relation to be made in `information_schema`, a schema like
/// any other to a CREATE: `information_schema.name`, unless one of its own
/// views already has the name (`heap_create_with_catalog`'s 42P07).
fn information_schema_target_key(name: &str) -> Result<String> {
    if crate::system_relation("information_schema", name).is_some() {
        return Err(Error::Sqlstate(
            "42P07",
            format!("relation \"{name}\" already exists"),
        ));
    }
    Ok(relation_key("information_schema", name))
}

fn qualify_target(r: &mut RangeVar) -> Result<()> {
    // `CREATE TABLE pg_temp.x` makes a temporary table, as TEMP does.
    if r.relpersistence != "t" && names_temp_schema(&r.schemaname).is_some() {
        r.relpersistence = "t".into();
    }
    if r.relpersistence == "t" {
        if let Some(t) = temp_schema() {
            if r.schemaname.is_empty() || names_temp_schema(&r.schemaname).is_some() {
                r.relname = relation_key(&t, &r.relname);
                r.schemaname.clear();
            } else {
                // At the relation's name, as PostgreSQL points it.
                crate::set_error_location(r.location);
                return Err(Error::Sqlstate(
                    "42P16",
                    "cannot create temporary relation in non-temporary schema".into(),
                ));
            }
        }
        return Ok(());
    }
    if r.schemaname.is_empty() {
        let schema = creation_schema()?;
        if schema == "pg_catalog" {
            r.relname = catalog_target_key(&r.relname);
        } else if schema == "information_schema" {
            r.relname = information_schema_target_key(&r.relname)?;
        } else if schema != "public" || public_shadows_catalog(&r.relname) {
            r.relname = relation_key(&schema, &r.relname);
        }
        return Ok(());
    }
    if r.schemaname == "pg_catalog" {
        r.relname = catalog_target_key(&r.relname);
        r.schemaname.clear();
        return Ok(());
    }
    if r.schemaname == "information_schema" {
        r.relname = information_schema_target_key(&r.relname)?;
        r.schemaname.clear();
        return Ok(());
    }
    // Which `public` is too, once dropped.
    if !schema_exists(&r.schemaname) {
        return Err(Error::Sqlstate(
            "3F000",
            format!("schema \"{}\" does not exist", r.schemaname),
        ));
    }
    if r.schemaname == "public" && public_shadows_catalog(&r.relname) {
        r.relname = relation_key("public", &r.relname);
        r.schemaname.clear();
        return Ok(());
    }
    if is_builtin(&r.schemaname) {
        return Ok(());
    }
    r.relname = relation_key(&r.schemaname, &r.relname);
    r.schemaname.clear();
    Ok(())
}

/// Rewrite one reference. Returns the schema it named explicitly, if any.
fn qualify_reference(r: &mut RangeVar, ctes: &[String], trivial: bool) -> Option<String> {
    if r.schemaname.is_empty() {
        if trivial || r.relname.contains('.') || ctes.contains(&r.relname) {
            return None;
        }
        if information_schema_view_first(&r.relname) {
            r.schemaname = "information_schema".into();
            return None;
        }
        let key = resolve_unqualified(&r.relname);
        if key != r.relname {
            add_alias(r);
            r.relname = key;
        }
        return None;
    }
    if let Some(t) = names_temp_schema(&r.schemaname) {
        let key = relation_key(&t, &r.relname);
        // A `pg_temp` relation the session does not have is reported by the
        // name as written (`relation "pg_temp.x" does not exist`), not by
        // the namespace `pg_temp` stands for.
        let key = if r.schemaname == "pg_temp" && !relation_exists(&key) {
            format!("pg_temp.{}", r.relname)
        } else {
            key
        };
        r.schemaname.clear();
        r.catalogname.clear();
        add_alias(r);
        r.relname = key;
        return None;
    }
    // Another session's `pg_temp_N` is a namespace of its own: its
    // relation is keyed `pg_temp_N.name`, as that session stored it, so a
    // missing one is named as written (`relation "pg_temp_1.x"`).
    if r.schemaname.starts_with("pg_temp_") {
        let key = relation_key(&r.schemaname, &r.relname);
        r.schemaname.clear();
        r.catalogname.clear();
        add_alias(r);
        r.relname = key;
        return None;
    }
    if missing_in_public(&r.schemaname, &r.relname) {
        add_alias(r);
        r.relname = format!("{}.{}", r.schemaname, r.relname);
        r.schemaname.clear();
        r.catalogname.clear();
        return None;
    }
    if is_builtin(&r.schemaname) && !keyed_in_builtin(&r.schemaname, &r.relname) {
        return None;
    }
    let schema = std::mem::take(&mut r.schemaname);
    r.catalogname.clear();
    add_alias(r);
    r.relname = relation_key(&schema, &r.relname);
    Some(schema)
}

/// The `relpersistence` a reference whose alias [`add_alias`] supplied
/// carries. A FROM item's `relpersistence` is never read (only a CREATE
/// target's is, and a target's own `t` / `u` is left alone) and the
/// deparser prints it for no FROM item, so the mark stays on the tree in
/// memory and is gone from any text made of it.
const ALIAS_ADDED: &str = "a";

/// A reference folded to its stored `schema.name` key keeps answering to
/// its bare name: unless the statement wrote one, it is given that name as
/// its alias, which is the name PostgreSQL's `eref` carries. The alias is
/// marked as added, for what has to tell it from a written one
/// (`rte->alias`, which ruleutils prints and this is not): see
/// [`alias_written`].
fn add_alias(r: &mut RangeVar) {
    if r.alias.is_none() {
        r.alias = Some(Alias {
            aliasname: r.relname.clone(),
            colnames: Vec::new(),
        });
        if matches!(r.relpersistence.as_str(), "" | "p") {
            r.relpersistence = ALIAS_ADDED.into();
        }
    }
}

/// Whether a FROM reference's alias was written by the statement
/// (`rte->alias != NULL`), and not the bare name [`add_alias`] gave a
/// schema-qualified, search-path-resolved or temporary reference.
pub fn alias_written(r: &RangeVar) -> bool {
    r.alias.is_some() && r.relpersistence != ALIAS_ADDED
}

/// For each `RangeVar` of `node`, in the order `nodes()` walks them,
/// whether the statement wrote its alias ([`alias_written`]). A tree
/// deparsed to text loses the mark, so whatever keeps the text (a view's
/// definition) keeps this beside it, for ruleutils to read back by the same
/// walk of the reparsed text.
pub fn written_aliases(node: &N) -> Vec<bool> {
    node.nodes()
        .into_iter()
        .filter_map(|(n, _, _, _)| match n {
            pg_query::NodeRef::RangeVar(r) => Some(alias_written(r)),
            _ => None,
        })
        .collect()
}

fn strings(l: &pg_query::protobuf::List) -> Option<Vec<String>> {
    l.items
        .iter()
        .map(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        })
        .collect()
}

fn string_node(s: String) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::String(pg_query::protobuf::String { sval: s })),
    }
}

/// A `[schema.]name[.rest]` name list (DROP / COMMENT), with the relation
/// part folded to its key. `rel_parts` is how many trailing items follow the
/// relation (a column for COMMENT ON COLUMN).
fn qualify_name_list(l: &mut pg_query::protobuf::List, rest: usize, trivial: bool) {
    let Some(parts) = strings(l) else {
        return;
    };
    if parts.len() < 1 + rest {
        return;
    }
    let (rel, tail) = parts.split_at(parts.len() - rest);
    let key = match rel {
        [name] => {
            if trivial || name.contains('.') {
                return;
            }
            resolve_unqualified(name)
        }
        [schema, name] | [_, schema, name] => {
            if let Some(t) = names_temp_schema(schema) {
                relation_key(&t, name)
            } else if is_builtin(schema) && !keyed_in_builtin(schema, name) {
                return;
            } else {
                relation_key(schema, name)
            }
        }
        _ => return,
    };
    l.items = std::iter::once(key)
        .chain(tail.iter().cloned())
        .map(string_node)
        .collect();
}

/// [`qualify_name_list`], for a statement whose 42P01 names the relation as
/// written: a `DROP` of a relation names it bare (`table "t" does not
/// exist`), but one that finds it only for what it holds opens it with
/// `relation_openrv`.
fn qualify_name_list_as_written(l: &mut pg_query::protobuf::List, rest: usize, trivial: bool) {
    if let Some(parts) = strings(l) {
        let (rel, tail) = parts.split_at(parts.len().saturating_sub(rest));
        if let [schema, name] | [_, schema, name] = rel {
            if missing_in_public(schema, name) {
                l.items = std::iter::once(format!("{schema}.{name}"))
                    .chain(tail.iter().cloned())
                    .map(string_node)
                    .collect();
                return;
            }
        }
    }
    qualify_name_list(l, rest, trivial);
}

/// Fold a REFERENCES target. `making` is the key of the table a CREATE
/// makes: `public.t` inside `create table public.t` is that table, which
/// no lookup finds yet.
fn qualify_constraint(
    c: &mut pg_query::protobuf::Constraint,
    ctes: &[String],
    path: &[String],
    making: Option<&str>,
) -> Result<()> {
    if let Some(pk) = c.pktable.as_mut() {
        if pk.schemaname == "public" && making == Some(pk.relname.as_str()) {
            return Ok(());
        }
        // The table a CREATE makes in `public` is not reached by its bare
        // name while the path leaves `public` out: PostgreSQL's lookup of
        // the REFERENCES target finds nothing, 42P01 with no position
        // (RP-1681).
        if pk.schemaname.is_empty()
            && making == Some(pk.relname.as_str())
            && !pk.relname.contains('.')
            && AS_SENT.with(std::cell::Cell::get)
            && !path.iter().any(|s| s == "public")
            && resolve_unqualified(&pk.relname) == pk.relname
        {
            return Err(not_on_path(&pk.relname, -1));
        }
        // A REFERENCES target is not a FROM item; no alias belongs on it.
        qualify_by_name(pk, ctes, path, false)?;
    }
    Ok(())
}

/// Point every REFERENCES to the unqualified `bare` at `key`, the table being
/// made, where that is what the name finds: in `create table s.t (...
/// references t)` it is `public.t` while `s` is not on the path.
fn self_references(elts: &mut [pg_query::protobuf::Node], bare: &str, key: &str) {
    if resolve_beside(bare, Some(key)) != key {
        return;
    }
    let fix = |c: &mut pg_query::protobuf::Constraint| {
        if let Some(pk) = c.pktable.as_mut() {
            if pk.schemaname.is_empty() && pk.relname == bare {
                pk.relname = key.to_string();
            }
        }
    };
    for e in elts {
        match e.node.as_mut() {
            Some(N::Constraint(c)) => fix(c),
            Some(N::ColumnDef(cd)) => {
                for c in &mut cd.constraints {
                    if let Some(N::Constraint(c)) = c.node.as_mut() {
                        fix(c);
                    }
                }
            }
            _ => {}
        }
    }
}

fn qualify_elts(
    elts: &mut [pg_query::protobuf::Node],
    ctes: &[String],
    path: &[String],
    making: Option<&str>,
) -> Result<()> {
    for e in elts {
        match e.node.as_mut() {
            Some(N::Constraint(c)) => qualify_constraint(c, ctes, path, making)?,
            Some(N::ColumnDef(cd)) => {
                for c in &mut cd.constraints {
                    if let Some(N::Constraint(c)) = c.node.as_mut() {
                        qualify_constraint(c, ctes, path, making)?;
                    }
                }
            }
            // The walk does not reach LIKE's relation: `like s.t` copied
            // `public.t`'s columns.
            Some(N::TableLikeClause(like)) => {
                if let Some(r) = like.relation.as_mut() {
                    qualify_by_name(r, ctes, path, false)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The tables a `CREATE` / `ALTER PUBLICATION` names.
fn qualify_publication_tables(
    objects: &mut [pg_query::protobuf::Node],
    ctes: &[String],
    path: &[String],
) -> Result<()> {
    for o in objects {
        if let Some(N::PublicationObjSpec(spec)) = o.node.as_mut() {
            if let Some(r) = spec.pubtable.as_mut().and_then(|t| t.relation.as_mut()) {
                qualify_by_name(r, ctes, path, false)?;
            }
        }
    }
    Ok(())
}

/// Strip an explicit no-alias marker we added on a target that takes none.
fn drop_added_alias(r: &mut RangeVar) {
    if r.alias
        .as_ref()
        .is_some_and(|a| a.colnames.is_empty() && r.relname.ends_with(&format!(".{}", a.aliasname)))
    {
        r.alias = None;
    }
}

/// Rewrite every relation reference in `node` to its catalog key.
pub fn qualify(node: &mut N) -> Result<()> {
    let path = search_path();
    let trivial = path_is_trivial(&path);
    let has_qualified = node_mentions_schema(node);
    // A path `pg_catalog` leads has nothing to rewrite but a CREATE's target.
    let creates_in_catalog = || creation_schema_on(path.clone()).as_deref() == Some("pg_catalog");
    if trivial && !has_qualified && !creates_in_catalog() {
        return Ok(());
    }
    // The CREATE target, handled first (and skipped by the general walk).
    let mut target: Option<*const RangeVar> = None;
    match node {
        N::CreateStmt(c) => {
            if let Some(r) = c.relation.as_mut() {
                let bare = r.relname.clone();
                qualify_target(r)?;
                target = Some(r as *const _);
                // A REFERENCES back to the table being created names the
                // table itself: a temp table's own key, which no lookup can
                // find before it exists (`create temp table t (... references
                // t)` was 42P01).
                if r.relname != bare && r.schemaname.is_empty() {
                    let key = r.relname.clone();
                    self_references(&mut c.table_elts, &bare, &key);
                }
            }
        }
        // A foreign table is made in a schema as any table is.
        N::CreateForeignTableStmt(c) => {
            if let Some(r) = c.base_stmt.as_mut().and_then(|b| b.relation.as_mut()) {
                qualify_target(r)?;
                target = Some(r as *const _);
            }
        }
        N::CreateTableAsStmt(c) => {
            if let Some(r) = c.into.as_mut().and_then(|i| i.rel.as_mut()) {
                qualify_target(r)?;
                target = Some(r as *const _);
            }
        }
        // `SELECT ... INTO t` is CREATE TABLE AS in other clothes.
        N::SelectStmt(s) => {
            if let Some(r) = s.into_clause.as_mut().and_then(|i| i.rel.as_mut()) {
                qualify_target(r)?;
                target = Some(r as *const _);
            }
        }
        N::ViewStmt(v) => {
            if let Some(r) = v.view.as_mut() {
                // `DefineView` checks the namespace with no parse state, so
                // its errors carry no position.
                qualify_target(r).inspect_err(|_| crate::set_error_unpositioned())?;
                target = Some(r as *const _);
            }
        }
        N::CreateSeqStmt(s) => {
            if let Some(r) = s.sequence.as_mut() {
                qualify_target(r)?;
            }
        }
        _ => {}
    }
    // ALTER TABLE IF EXISTS skips one the path does not reach; the walk
    // would refuse it.
    if let N::AlterTableStmt(a) = &mut *node {
        if let Some(r) = a.relation.as_ref() {
            missing_schema_first(r, a.missing_ok)?;
        }
        if let Some(r) = a.relation.as_mut().filter(|_| a.missing_ok) {
            if r.schemaname.is_empty() && hidden_in_public(&r.relname, &path) {
                qualify_by_name(r, &[], &path, true)?;
            }
        }
    }
    let mut ctes: Vec<String> = Vec::new();
    let mut schemas: Vec<String> = Vec::new();
    let mut roots = unwalked_subqueries(node)?;
    roots.insert(0, node as *mut N);
    // A subquery's own walk can meet a node its statement's did.
    let mut seen: std::collections::HashSet<*mut RangeVar> = std::collections::HashSet::new();
    // SAFETY: the pointers `nodes_mut` hands out point into `node`, which
    // outlives these loops and is not otherwise touched while they are used.
    unsafe {
        let nodes = || roots.iter().flat_map(|r| (**r).nodes_mut());
        for (n, _, _) in nodes() {
            if let pg_query::NodeMut::CommonTableExpr(c) = n {
                ctes.push((*c).ctename.clone());
            }
        }
        // A relation named in a STRING that becomes a regclass as the
        // statement is analysed -- `'t'::regclass`, `nextval('s')` -- is
        // looked up then, so `public` off the path hides it there too, with
        // PostgreSQL's 42P01 at the literal (RP-011).
        for (n, _, _) in nodes() {
            if let Some((name, location)) = regclass_literal(&n) {
                if hidden_in_public(&name, &path) {
                    return Err(not_on_path(&name, location));
                }
            }
        }
        // Each relation named, as `(name as written, stored key)`.
        let mut relations: Vec<(String, String)> = Vec::new();
        let mut qualify_one = |r: &mut RangeVar| -> Result<()> {
            // `RangeVarGetRelidExtended`: a relation qualified by a
            // database other than the session's is refused before any
            // lookup.
            if !r.catalogname.is_empty() {
                let db = crate::session_database();
                if !db.is_empty() && r.catalogname != db {
                    crate::set_error_location(r.location);
                    return Err(Error::FeatureNotSupported(format!(
                        "cross-database references are not implemented: \"{}.{}.{}\"",
                        r.catalogname, r.schemaname, r.relname
                    )));
                }
            }
            if r.schemaname.is_empty()
                && !ctes.contains(&r.relname)
                && hidden_in_public(&r.relname, &path)
            {
                return Err(not_on_path(&r.relname, r.location));
            }
            // A TOAST table is found only in its own schema (RP-1845): the
            // virtual relation that reads it answers any `pg_toast_<n>`.
            if !ctes.contains(&r.relname) && is_toast_table_name(&r.relname) {
                let found = if r.schemaname.is_empty() {
                    path.iter()
                        .any(|s| crate::relation_oid(Some(s), &r.relname).is_some())
                } else {
                    crate::relation_oid(Some(&r.schemaname), &r.relname).is_some()
                };
                if !found {
                    let written = if r.schemaname.is_empty() {
                        r.relname.clone()
                    } else {
                        format!("{}.{}", r.schemaname, r.relname)
                    };
                    return Err(not_on_path(&written, r.location));
                }
            }
            let bare = r.relname.clone();
            if let Some(s) = qualify_reference(r, &ctes, trivial) {
                if !schemas.contains(&s) {
                    schemas.push(s);
                }
            }
            if !relations.contains(&(bare.clone(), r.relname.clone())) {
                relations.push((bare, r.relname.clone()));
            }
            Ok(())
        };
        // The mutable walk does not descend into a MERGE: its target, the
        // table written, was read by its bare name. (Its source is
        // qualified when the query built over it is planned.)
        if let N::MergeStmt(m) = &mut *node {
            if let Some(r) = m.relation.as_mut() {
                qualify_one(r)?;
            }
        }
        for (n, _, _) in nodes() {
            // The walk does not descend into a TABLESAMPLE's relation.
            let r = match n {
                pg_query::NodeMut::RangeVar(r) => r,
                pg_query::NodeMut::RangeTableSample(ts) => {
                    match (*ts).relation.as_mut().and_then(|r| r.node.as_mut()) {
                        Some(N::RangeVar(r)) => r as *mut RangeVar,
                        _ => continue,
                    }
                }
                _ => continue,
            };
            if target.is_some_and(|t| std::ptr::eq(t, r)) || !seen.insert(r) {
                continue;
            }
            qualify_one(&mut *r)?;
        }
        if !schemas.is_empty() {
            for (n, _, _) in nodes() {
                if let pg_query::NodeMut::ColumnRef(c) = n {
                    let c = &mut *c;
                    if c.fields.len() >= 3 {
                        // `s.t.col` where two relations named `t` are in
                        // reach keeps its schema: `t.col` names neither.
                        let shared = match c.fields[1].node.as_ref() {
                            Some(N::String(t)) => {
                                relations.iter().filter(|(b, _)| *b == t.sval).count() > 1
                            }
                            _ => false,
                        };
                        if let Some(N::String(s)) = c.fields[0].node.as_ref() {
                            if schemas.contains(&s.sval) && !shared {
                                c.fields.remove(0);
                            }
                        }
                    }
                }
            }
        }
    }
    // What the general walk does not reach.
    match node {
        N::CreateStmt(c) => {
            let making = c.relation.as_ref().map(|r| r.relname.clone());
            // IF NOT EXISTS skips a table that exists before any relation
            // its definition names is looked up (`transformCreateStmt`).
            let skipped = c.if_not_exists && making.as_deref().is_some_and(relation_exists);
            let as_sent = AS_SENT.with(|f| f.replace(f.get() && !skipped));
            let mut named = || -> Result<()> {
                qualify_elts(&mut c.table_elts, &ctes, &path, making.as_deref())?;
                for p in &mut c.inh_relations {
                    if let Some(N::RangeVar(r)) = p.node.as_mut() {
                        qualify_by_name(r, &ctes, &path, false)?;
                    }
                }
                Ok(())
            };
            let qualified = named();
            AS_SENT.with(|f| f.set(as_sent));
            qualified?;
        }
        N::AlterTableStmt(a) => {
            if let Some(r) = a.relation.as_mut() {
                drop_added_alias(r);
            }
            for cmd in &mut a.cmds {
                if let Some(N::AlterTableCmd(cmd)) = cmd.node.as_mut() {
                    match cmd.def.as_mut().and_then(|d| d.node.as_mut()) {
                        Some(N::Constraint(c)) => qualify_constraint(c, &ctes, &path, None)?,
                        Some(N::ColumnDef(cd)) => {
                            for c in &mut cd.constraints {
                                if let Some(N::Constraint(c)) = c.node.as_mut() {
                                    qualify_constraint(c, &ctes, &path, None)?;
                                }
                            }
                        }
                        Some(N::PartitionCmd(p)) => {
                            if let Some(r) = p.name.as_mut() {
                                qualify_by_name(r, &ctes, &path, false)?;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        N::IndexStmt(i) => {
            if let Some(r) = i.relation.as_mut() {
                drop_added_alias(r);
            }
        }
        // REINDEX TABLE / INDEX's relation, which the walk does not reach.
        N::ReindexStmt(r) => {
            if let Some(r) = r.relation.as_mut() {
                qualify_by_name(r, &ctes, &path, false)?;
            }
        }
        // Nor CLUSTER's.
        N::ClusterStmt(c) => {
            if let Some(r) = c.relation.as_mut() {
                qualify_by_name(r, &ctes, &path, false)?;
            }
        }
        // A policy's, a statistics object's and a publication's table: the
        // walk does not reach them, and a bare name searched only `public`.
        N::CreatePolicyStmt(c) => {
            if let Some(r) = c.table.as_mut() {
                qualify_by_name(r, &ctes, &path, false)?;
            }
        }
        N::AlterPolicyStmt(a) => {
            if let Some(r) = a.table.as_mut() {
                qualify_by_name(r, &ctes, &path, false)?;
            }
        }
        N::CreateStatsStmt(st) => {
            for r in &mut st.relations {
                if let Some(N::RangeVar(r)) = r.node.as_mut() {
                    qualify_by_name(r, &ctes, &path, false)?;
                }
            }
        }
        N::CreatePublicationStmt(pb) => {
            qualify_publication_tables(&mut pb.pubobjects, &ctes, &path)?
        }
        N::AlterPublicationStmt(pb) => {
            qualify_publication_tables(&mut pb.pubobjects, &ctes, &path)?
        }
        N::TruncateStmt(t) => {
            for r in &mut t.relations {
                if let Some(N::RangeVar(r)) = r.node.as_mut() {
                    drop_added_alias(r);
                }
            }
        }
        N::CopyStmt(c) => {
            if let Some(r) = c.relation.as_mut() {
                drop_added_alias(r);
            }
        }
        N::AlterSeqStmt(s) => {
            if let Some(r) = s.sequence.as_mut() {
                qualify_by_name(r, &ctes, &path, s.missing_ok)?;
            }
        }
        // A relation's SET SCHEMA (RP-1376): the walk does not reach it.
        N::AlterObjectSchemaStmt(a) => {
            if let Some(r) = a.relation.as_mut() {
                if !r.schemaname.is_empty() && !explicit_schema_exists(&r.schemaname) {
                    // `LookupExplicitNamespace`: 3F000, or under IF EXISTS
                    // the relation skipped, as `check_drop_kinds` reads it.
                    r.relname = missing_schema_key(&r.schemaname, &r.relname);
                    r.schemaname.clear();
                } else {
                    qualify_by_name(r, &ctes, &path, a.missing_ok)?;
                }
            }
        }
        N::RenameStmt(rn) => {
            if let Some(r) = rn.relation.as_mut() {
                // `rename_policy` looks its table up without `missing_ok`.
                let missing_ok = rn.missing_ok
                    && ObjectType::try_from(rn.rename_type) != Ok(ObjectType::ObjectPolicy);
                qualify_by_name(r, &ctes, &path, missing_ok)?;
                // A relation renamed stays in its schema.
                let renames_relation = matches!(
                    ObjectType::try_from(rn.rename_type),
                    Ok(ObjectType::ObjectTable
                        | ObjectType::ObjectView
                        | ObjectType::ObjectSequence
                        | ObjectType::ObjectMatview
                        | ObjectType::ObjectForeignTable)
                );
                if renames_relation {
                    let (schema, _) = split_key(&r.relname);
                    if schema != "public" {
                        rn.newname = relation_key(&schema, &rn.newname);
                    }
                }
            }
        }
        N::DropStmt(d) => {
            let relation_kind = matches!(
                ObjectType::try_from(d.remove_type),
                Ok(ObjectType::ObjectTable
                    | ObjectType::ObjectView
                    | ObjectType::ObjectSequence
                    | ObjectType::ObjectMatview
                    | ObjectType::ObjectForeignTable)
            );
            let index = ObjectType::try_from(d.remove_type) == Ok(ObjectType::ObjectIndex);
            // `[schema.]table.name`: the object goes by its table.
            let on_table = matches!(
                ObjectType::try_from(d.remove_type),
                Ok(ObjectType::ObjectTrigger | ObjectType::ObjectRule | ObjectType::ObjectPolicy)
            );
            // `DropErrorMsgNonExistent` asks for a written schema first: one
            // that does not exist is 3F000, or under IF EXISTS skipped with
            // its own notice (RP-533). A relation's or an index's is keyed
            // by `missing_schema_key`, so the DROP's lookup of each name in
            // turn (`check_drop_kinds`) reports it in the statement's order
            // (RP-1830).
            if relation_kind || index || on_table {
                let mut kept = Vec::with_capacity(d.objects.len());
                for o in std::mem::take(&mut d.objects) {
                    let missing = match o.node.as_ref() {
                        Some(N::List(l)) => {
                            let mut parts = strings(l).unwrap_or_default();
                            if on_table {
                                parts.pop();
                            }
                            match parts.as_slice() {
                                [schema, name] | [_, schema, name] if !schema_exists(schema) => {
                                    Some((schema.clone(), name.clone()))
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    match missing {
                        Some((schema, name)) if !on_table => {
                            kept.push(pg_query::protobuf::Node {
                                node: Some(N::List(pg_query::protobuf::List {
                                    items: vec![string_node(missing_schema_key(&schema, &name))],
                                })),
                            });
                        }
                        Some((schema, _)) if d.missing_ok => crate::fts::planner_notice(&format!(
                            "schema \"{schema}\" does not exist, skipping"
                        )),
                        Some((schema, _)) => {
                            crate::set_error_unpositioned();
                            return Err(Error::Sqlstate(
                                "3F000",
                                format!("schema \"{schema}\" does not exist"),
                            ));
                        }
                        None => kept.push(o),
                    }
                }
                d.objects = kept;
            }
            // A table `public` holds, with `public` off the path, is not
            // found for what it has either.
            if on_table {
                let mut kept = Vec::with_capacity(d.objects.len());
                for o in std::mem::take(&mut d.objects) {
                    let parts = match o.node.as_ref() {
                        Some(N::List(l)) => strings(l).unwrap_or_default(),
                        _ => Vec::new(),
                    };
                    match parts.as_slice() {
                        [table, _] if hidden_in_public(table, &path) => {
                            if !d.missing_ok {
                                return Err(not_on_path(table, -1));
                            }
                            crate::fts::planner_notice(&format!(
                                "relation \"{table}\" does not exist, skipping"
                            ));
                        }
                        _ => kept.push(o),
                    }
                }
                d.objects = kept;
            }
            for o in &mut d.objects {
                if let Some(N::List(l)) = o.node.as_mut() {
                    // A bare name `public` holds, with `public` off the
                    // path: PostgreSQL finds nothing to drop. It is keyed
                    // as written (`public.t`), which no relation is stored
                    // under, so the DROP's lookup of each name in turn
                    // (`check_drop_kinds`, as `RemoveRelations`) raises its
                    // 42P01, or under IF EXISTS its notice, in the
                    // statement's order (RP-011, RP-1371).
                    let hidden = match strings(l).as_deref() {
                        Some([name]) if relation_kind && hidden_in_public(name, &path) => {
                            Some(format!("public.{name}"))
                        }
                        // Already keyed, above.
                        Some([key]) if missing_schema_of(key).is_some() => Some(key.clone()),
                        _ => None,
                    };
                    if let Some(key) = hidden {
                        l.items = vec![string_node(key)];
                    } else if relation_kind {
                        qualify_name_list(l, 0, trivial);
                    } else if on_table {
                        qualify_name_list_as_written(l, 1, trivial);
                    } else if index {
                        // Index names are per table in storage, so the
                        // schema is carried as the `schema.name` key and
                        // the server finds the index on a table of it.
                        if let Some(parts) = strings(l) {
                            let n = parts.len();
                            if n >= 2
                                && (!is_builtin(&parts[n - 2])
                                    || keyed_in_builtin(&parts[n - 2], &parts[n - 1]))
                            {
                                let schema = &parts[parts.len() - 2];
                                let last = &parts[parts.len() - 1];
                                l.items = vec![string_node(relation_key(schema, last))];
                            }
                        }
                    }
                }
            }
        }
        N::CommentStmt(c) => {
            let rest = match ObjectType::try_from(c.objtype) {
                Ok(
                    ObjectType::ObjectTable
                    | ObjectType::ObjectView
                    | ObjectType::ObjectSequence
                    | ObjectType::ObjectMatview
                    | ObjectType::ObjectForeignTable,
                ) => Some(0),
                Ok(ObjectType::ObjectColumn | ObjectType::ObjectTabconstraint) => Some(1),
                _ => None,
            };
            if let (Some(rest), Some(N::List(l))) =
                (rest, c.object.as_mut().and_then(|o| o.node.as_mut()))
            {
                if let Some(parts) = strings(l) {
                    if rest == 1 && c.objtype == ObjectType::ObjectColumn as i32 {
                        COMMENT_WRITTEN.with(|w| {
                            *w.borrow_mut() = Some(parts[..parts.len().saturating_sub(1)].join("."))
                        });
                    }
                    if parts.len() == 1 + rest && hidden_in_public(&parts[0], &path) {
                        return Err(not_on_path(&parts[0], -1));
                    }
                }
                qualify_name_list_as_written(l, rest, trivial);
            }
        }
        N::GrantStmt(g) => {
            for o in &mut g.objects {
                if let Some(N::RangeVar(r)) = o.node.as_mut() {
                    drop_added_alias(r);
                }
            }
        }
        N::LockStmt(l) => {
            for o in &mut l.relations {
                if let Some(N::RangeVar(r)) = o.node.as_mut() {
                    drop_added_alias(r);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Does the statement name a user schema anywhere -- a `RangeVar`, or the
/// name list of a DROP / COMMENT?
fn node_mentions_schema(node: &N) -> bool {
    let names_schema = |r: &RangeVar| {
        !r.catalogname.is_empty()
            // A TOAST table's name is checked against its schema (RP-1845).
            || is_toast_table_name(&r.relname)
            || (!r.schemaname.is_empty()
                && (!is_builtin(&r.schemaname)
                    || keyed_in_builtin(&r.schemaname, &r.relname)
                    || r.schemaname.starts_with("pg_temp_")
                    || names_temp_schema(&r.schemaname).is_some()
                    || missing_in_public(&r.schemaname, &r.relname)))
    };
    node.nodes().iter().any(|(n, _, _, _)| match n {
        pg_query::NodeRef::RangeVar(r) => names_schema(r),
        // The walk does not descend into a TABLESAMPLE's relation.
        pg_query::NodeRef::RangeTableSample(ts) => {
            match ts.relation.as_ref().and_then(|r| r.node.as_ref()) {
                Some(N::RangeVar(r)) => names_schema(r),
                _ => false,
            }
        }
        _ => false,
    }) || match node {
        N::DropStmt(d) => d.objects.iter().any(|o| match o.node.as_ref() {
            Some(N::List(l)) => l.items.len() >= 2,
            _ => false,
        }),
        N::CommentStmt(_)
        | N::RenameStmt(_)
        | N::AlterSeqStmt(_)
        | N::CreateStmt(_)
        | N::CreateForeignTableStmt(_)
        | N::CreateSeqStmt(_)
        | N::ViewStmt(_)
        | N::CreateTableAsStmt(_)
        | N::ClusterStmt(_)
        | N::ReindexStmt(_) => true,
        N::AlterTableStmt(_)
        | N::CreatePolicyStmt(_)
        | N::AlterPolicyStmt(_)
        | N::CreateStatsStmt(_)
        | N::CreatePublicationStmt(_)
        | N::AlterPublicationStmt(_) => true,
        N::AlterObjectSchemaStmt(a) => a.relation.is_some(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_env<R>(path: &str, schemas: &[&str], rels: &[&str], f: impl FnOnce() -> R) -> R {
        let mut settings = std::collections::HashMap::new();
        settings.insert("search_path".to_string(), path.to_string());
        set_session_context("db", settings);
        set_user_schemas(schemas.iter().map(|s| s.to_string()).collect());
        set_user_relations(rels.iter().map(|r| (r.to_string(), 1, false)).collect());
        let out = f();
        set_user_schemas(Vec::new());
        set_user_relations(Vec::new());
        set_session_context("db", std::collections::HashMap::new());
        out
    }

    /// A `pg_catalog` qualifier is kept on a name no built-in has, so the
    /// lookup searches that schema alone (RP-1403); a built-in reached
    /// through it, and an `information_schema` built-in, stay bare; a user
    /// routine of `information_schema` keeps its qualifier (RP-1874).
    #[test]
    fn routine_name_keeps_pg_catalog_for_a_user_name() {
        let name = |parts: &[&str]| routine_name(parts.iter().copied());
        assert_eq!(
            name(&["pg_catalog", "f22x"]).as_deref(),
            Some("pg_catalog.f22x")
        );
        assert_eq!(name(&["pg_catalog", "upper"]).as_deref(), Some("upper"));
        assert_eq!(
            name(&["information_schema", "f22x"]).as_deref(),
            Some("information_schema.f22x")
        );
        assert_eq!(
            name(&["information_schema", "_pg_expandarray"]).as_deref(),
            Some("_pg_expandarray")
        );
        assert_eq!(name(&["public", "f22x"]).as_deref(), Some("public.f22x"));
        assert_eq!(name(&["f22x"]).as_deref(), Some("f22x"));
        assert_eq!(routine_rank("pg_catalog.f22x", "public", "f22x", &[]), None);
        assert_eq!(
            routine_rank("pg_catalog.f22x", "pg_catalog", "f22x", &[]),
            Some(0)
        );
    }

    fn deparsed(sql: &str) -> String {
        let mut tree = pg_query::parse(sql).unwrap().protobuf;
        let n = tree.stmts[0].stmt.as_mut().unwrap().node.as_mut().unwrap();
        qualify(n).unwrap();
        tree.deparse().unwrap()
    }

    #[test]
    fn keys() {
        assert_eq!(relation_key("public", "t"), "t");
        assert_eq!(relation_key("s", "t"), "s.t");
        with_env("public", &["s"], &[], || {
            assert_eq!(split_key("s.t"), ("s".into(), "t".into()));
            assert_eq!(split_key("x.t"), ("public".into(), "x.t".into()));
            assert_eq!(split_key("t"), ("public".into(), "t".into()));
        });
    }

    #[test]
    fn qualified_reference_becomes_key() {
        with_env("\"$user\", public", &["s"], &["s.t", "t"], || {
            assert_eq!(
                deparsed("select s.t.a, t.b from s.t"),
                "SELECT t.a, t.b FROM \"s.t\" t"
            );
            assert_eq!(deparsed("select * from t"), "SELECT * FROM t");
            assert_eq!(deparsed("select * from public.t"), "SELECT * FROM public.t");
        });
    }

    fn written(sql: &str) -> (Vec<bool>, String) {
        let mut tree = pg_query::parse(sql).unwrap().protobuf;
        let n = tree.stmts[0].stmt.as_mut().unwrap().node.as_mut().unwrap();
        qualify(n).unwrap();
        (written_aliases(n), tree.deparse().unwrap())
    }

    // The alias a key's bare name is given is not a written one; the text
    // made of the tree cannot tell them apart, `written_aliases` can.
    #[test]
    fn a_supplied_alias_is_not_a_written_one() {
        with_env("s, public", &["s", "u"], &["s.t", "u.t"], || {
            let supplied = (vec![false], "SELECT t.a FROM \"u.t\" t".to_string());
            assert_eq!(written("select t.a from u.t"), supplied);
            let as_written = (vec![true], "SELECT t.a FROM \"u.t\" t".to_string());
            assert_eq!(written("select t.a from u.t t"), as_written);
            assert_eq!(written("select * from t").0, vec![false]);
            assert_eq!(written("select * from t x").0, vec![true]);
            assert_eq!(
                written("select * from pg_catalog.pg_class c, pg_class").0,
                vec![true, false]
            );
        });
    }

    #[test]
    fn search_path_resolution_order() {
        with_env("s, public", &["s"], &["s.t", "t", "u"], || {
            assert_eq!(deparsed("select * from t"), "SELECT * FROM \"s.t\" t");
            assert_eq!(deparsed("select * from u"), "SELECT * FROM u");
            // A CTE shadows a relation.
            assert_eq!(
                deparsed("with t as (select 1) select * from t"),
                "WITH t AS (SELECT 1) SELECT * FROM t"
            );
        });
        with_env("public, s", &["s"], &["s.t", "t"], || {
            assert_eq!(deparsed("select * from t"), "SELECT * FROM t");
        });
    }

    #[test]
    fn create_lands_in_first_existing_schema() {
        with_env("nope, s, public", &["s"], &[], || {
            assert_eq!(
                deparsed("create table t (a int)"),
                "CREATE TABLE \"s.t\" (a int)"
            );
        });
        with_env("s", &["s"], &[], || {
            assert_eq!(
                deparsed("create table public.t (a int)"),
                "CREATE TABLE public.t (a int)"
            );
        });
        // `pg_catalog` counts where the path names it, and only there
        // (RP-1222); its relation is refused under the key it would have.
        with_env("pg_catalog, public", &[], &[], || {
            assert_eq!(creation_schema().unwrap(), "pg_catalog");
            assert_eq!(
                deparsed("create table t (a int)"),
                "CREATE TABLE \"pg_catalog.t\" (a int)"
            );
        });
        // So does `information_schema`, a schema like any other to a CREATE
        // (RP-1394); written, its relation is keyed there too, not `public`.
        with_env("information_schema, public", &[], &[], || {
            assert_eq!(creation_schema().unwrap(), "information_schema");
            assert_eq!(
                deparsed("create table t (a int)"),
                "CREATE TABLE \"information_schema.t\" (a int)"
            );
        });
        with_env("public", &[], &[], || {
            assert_eq!(
                deparsed("create table information_schema.t (a int)"),
                "CREATE TABLE \"information_schema.t\" (a int)"
            );
            assert_eq!(
                split_key("information_schema.t"),
                ("information_schema".to_string(), "t".to_string())
            );
        });
        with_env("public, pg_catalog", &[], &[], || {
            assert_eq!(creation_schema().unwrap(), "public");
            assert_eq!(routine_search_path(), ["public", "pg_catalog"]);
        });
        with_env("public", &[], &[], || {
            assert_eq!(routine_search_path(), ["pg_catalog", "public"]);
        });
        with_env("nope", &[], &[], || {
            let mut node = pg_query::parse("create table t (a int)")
                .unwrap()
                .protobuf
                .stmts[0]
                .stmt
                .as_ref()
                .unwrap()
                .node
                .clone()
                .unwrap();
            let err = qualify(&mut node).unwrap_err();
            assert!(matches!(err, Error::Sqlstate("3F000", _)));
        });
        with_env("public", &[], &[], || {
            let mut node = pg_query::parse("create table nope.t (a int)")
                .unwrap()
                .protobuf
                .stmts[0]
                .stmt
                .as_ref()
                .unwrap()
                .node
                .clone()
                .unwrap();
            let err = qualify(&mut node).unwrap_err();
            assert!(
                matches!(err, Error::Sqlstate("3F000", m) if m == "schema \"nope\" does not exist")
            );
        });
    }

    #[test]
    fn a_public_relation_is_not_found_off_the_path() {
        let as_sent = |sql: &str| {
            let mut tree = pg_query::parse(sql).unwrap().protobuf;
            let n = tree.stmts[0].stmt.as_mut().unwrap().node.as_mut().unwrap();
            let previous = AS_SENT.with(|f| f.replace(true));
            let out = qualify(n).map(|()| tree.deparse().unwrap());
            AS_SENT.with(|f| f.set(previous));
            out
        };
        with_env("pg_catalog", &["s"], &["t", "s.u"], || {
            for sql in [
                "select * from t",
                "insert into t values (1)",
                "update t set a = 1",
                "delete from t",
                "select 1 from public.t x join t y on true",
                "comment on table t is 'x'",
            ] {
                assert!(
                    matches!(as_sent(sql), Err(Error::NotOnPath(ref n)) if n == "t"),
                    "{sql}"
                );
            }
            // A DROP keeps it, under a key no relation is stored under, for
            // the server's lookup of each name in turn to report (RP-1371).
            for sql in ["drop table t", "drop table if exists s.nope, t"] {
                let out = as_sent(sql).unwrap();
                assert!(out.contains("\"public.t\""), "{sql}: {out}");
            }
            // Found by name, where the walk does not reach.
            for sql in [
                "alter type t rename attribute a to b",
                "alter table t rename to x",
                "alter sequence t restart",
                "create policy p on t",
                "create table s.k (a int references t)",
                "create table s.k (like t)",
                "create table s.k () inherits (t)",
                "reindex table t",
            ] {
                assert!(
                    matches!(as_sent(sql), Err(Error::NotOnPath(ref n)) if n == "t"),
                    "{sql}"
                );
            }
            // IF EXISTS skips it: no relation is stored under this key.
            for sql in [
                "alter table if exists t add column z int",
                "alter table if exists t rename to x",
                "alter sequence if exists t restart",
            ] {
                let out = as_sent(sql).unwrap();
                assert!(out.contains("\"public.t\""), "{sql}: {out}");
            }
            // A table that exists: nothing its definition names is judged.
            assert!(as_sent("create table if not exists s.u (a int references t)").is_ok());
            // Named with its schema, shadowed by a CTE, or not a relation
            // of `public` at all: left to the lookup.
            assert_eq!(
                as_sent("select * from public.t").unwrap(),
                "SELECT * FROM public.t"
            );
            assert_eq!(
                as_sent("with t as (select 1) select * from t").unwrap(),
                "WITH t AS (SELECT 1) SELECT * FROM t"
            );
            assert_eq!(
                as_sent("select * from pg_class").unwrap(),
                "SELECT * FROM pg_class"
            );
            // A stored definition keeps reading what it was created over.
            assert_eq!(deparsed("select * from t"), "SELECT * FROM t");
        });
        with_env("s, public", &["s"], &["t"], || {
            assert_eq!(as_sent("select * from t").unwrap(), "SELECT * FROM t");
        });
    }

    /// `sql`'s tree as `qualify` leaves it when a client sent it.
    fn sent(sql: &str) -> String {
        let mut tree = pg_query::parse(sql).unwrap().protobuf;
        let n = tree.stmts[0].stmt.as_mut().unwrap().node.as_mut().unwrap();
        let previous = AS_SENT.with(|f| f.replace(true));
        let out = qualify(n);
        AS_SENT.with(|f| f.set(previous));
        out.unwrap();
        tree.deparse().unwrap()
    }

    #[test]
    fn an_internal_statement_names_the_stored_relation() {
        assert_eq!(key_sql("t"), "public.t");
        assert_eq!(key_sql("T t"), "public.\"T t\"");
        assert_eq!(key_sql("s.t"), "\"s.t\"");
    }

    #[test]
    fn a_missing_public_relation_keeps_its_name_as_written() {
        with_env("public", &["s"], &["t"], || {
            assert_eq!(sent("select * from public.t"), "SELECT * FROM public.t");
            assert_eq!(
                sent("select * from public.u"),
                "SELECT * FROM \"public.u\" u"
            );
            assert_eq!(sent("truncate public.u"), "TRUNCATE \"public.u\"");
            // `public` does not hold the catalogs.
            assert_eq!(
                sent("select * from public.pg_class"),
                "SELECT * FROM \"public.pg_class\" pg_class"
            );
            // The table a CREATE makes, which no lookup finds yet.
            assert!(sent("create table public.u (p int references public.u)")
                .contains("REFERENCES public.u"));
            // A stored definition is not judged.
            assert_eq!(deparsed("select * from public.u"), "SELECT * FROM public.u");
        });
    }

    #[test]
    fn relations_the_walk_does_not_reach_are_qualified() {
        with_env("public", &["s"], &["t", "s.t"], || {
            let merge = sent("merge into s.t using q on true when matched then delete");
            assert!(merge.starts_with("MERGE INTO \"s.t\" t "), "{merge}");
            for (sql, key) in [
                ("select * from s.t tablesample system (1)", "\"s.t\" t"),
                ("create table c (like s.t)", "LIKE \"s.t\""),
                ("cluster s.t using i", "\"s.t\""),
                ("drop trigger g on s.t", "ON \"s.t\""),
                ("drop rule g on s.t", "ON \"s.t\""),
                ("drop policy g on s.t", "ON \"s.t\""),
            ] {
                let out = sent(sql);
                assert!(out.contains(key), "{sql}: {out}");
            }
        });
        with_env("s", &["s"], &["t", "s.t"], || {
            assert_eq!(sent("drop policy g on t"), "DROP POLICY g ON \"s.t\"");
            assert_eq!(
                sent("drop policy g on public.t"),
                "DROP POLICY g ON public.t"
            );
        });
    }

    #[test]
    fn drop_names_fold_to_keys() {
        with_env("public", &["s"], &["s.t"], || {
            assert_eq!(deparsed("drop table s.t, u"), "DROP TABLE \"s.t\", u");
        });
    }

    #[test]
    fn foreign_key_target() {
        with_env("public", &["s"], &["s.p"], || {
            assert_eq!(
                deparsed("create table s.c (a int references s.p (id))"),
                "CREATE TABLE \"s.c\" (a int REFERENCES \"s.p\" (id))"
            );
        });
    }
}

#[cfg(test)]
mod relation_keys_tests {
    use super::*;
    use std::sync::Arc;

    fn defs(names: &[&str]) -> Arc<Vec<Arc<TableDef>>> {
        Arc::new(
            names
                .iter()
                .map(|n| {
                    Arc::new(TableDef {
                        name: n.to_string(),
                        columns: Vec::new(),
                        temp: n.starts_with("pg_temp_"),
                        check_constraints: Vec::new(),
                        foreign_keys: Vec::new(),
                        unique_constraints: Vec::new(),
                        extra: bson::Document::new(),
                        system_columns: Vec::new(),
                    })
                })
                .collect(),
        )
    }

    /// Found by a binary search over the sorted index of the names, and
    /// by the built set without one, alike, whatever the definitions'
    /// order (RP-1073).
    #[test]
    fn indexed_and_unindexed_definitions_answer_alike() {
        let sorted = ["a", "pg_temp_3.t", "pg_temp_3.u", "s1.x", "z"];
        let mut unsorted = sorted;
        unsorted.reverse();
        let index = std::sync::Arc::new(sorted.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        for (names, by_name) in [(&unsorted, true), (&unsorted, false), (&sorted, false)] {
            let keys = RelationKeys {
                tables: defs(names),
                sorted: by_name.then(|| std::sync::Arc::clone(&index)),
                views: vec!["v".into()],
                ..RelationKeys::default()
            };
            for n in sorted.iter().chain(["v"].iter()) {
                assert!(keys.contains(n), "{n} ({by_name})");
            }
            for n in ["b", "pg_temp_3", "pg_temp_4.t", ""] {
                assert!(!keys.contains(n), "{n} ({by_name})");
            }
            assert!(keys.any_with_prefix("pg_temp_3."));
            assert!(keys.any_with_prefix("s1."));
            assert!(!keys.any_with_prefix("pg_temp_4."));
            assert!(!keys.any_with_prefix("s2."));
        }
    }
}

thread_local! {
    /// The relation a `COMMENT ON COLUMN` wrote, before qualification.
    static COMMENT_WRITTEN: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// The relation the `COMMENT ON COLUMN` being planned wrote, once.
pub(crate) fn take_comment_written() -> Option<String> {
    COMMENT_WRITTEN.with(|w| w.borrow_mut().take())
}
