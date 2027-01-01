//! A rule's node trees (RP-203): the catalog the analysis reads, handed to
//! `secantus_pgplan::nodetostring` from the server's own catalogs, and the
//! system views' trees, analysed once per process.

use super::*;
use secantus_pgplan::nodetostring::catalog::*;
use secantus_pgplan::nodetostring::{Catalog, CatalogData};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// The system rules' trees, by (relation oid, rule name): `(ev_qual,
/// ev_action)`, or nothing where the analysis refused.
type SystemTrees = HashMap<(i64, String), (String, String)>;

/// The system views' stored queries by relation oid, or why there is none.
type SystemViewQueries = HashMap<
    u32,
    Result<
        secantus_pgplan::nodetostring::nodes::Query,
        secantus_pgplan::nodetostring::AnalysisError,
    >,
>;

fn text_rows(h: &PgHandler, sql: &str) -> PgWireResult<Vec<Vec<Option<String>>>> {
    let (_, rows) = h.internal_query(sql)?;
    Ok(rows
        .into_iter()
        .map(|r| {
            r.into_iter()
                .map(|v| match v {
                    None | Some(Bson::Null) => None,
                    Some(Bson::String(s)) => Some(s),
                    Some(Bson::Boolean(b)) => Some(if b { "true" } else { "false" }.to_string()),
                    Some(Bson::Int32(i)) => Some(i.to_string()),
                    Some(Bson::Int64(i)) => Some(i.to_string()),
                    Some(other) => Some(other.to_string()),
                })
                .collect()
        })
        .collect())
}

fn oid(v: &Option<String>) -> u32 {
    v.as_deref()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map_or(0, |n| n as u32)
}

fn int(v: &Option<String>) -> i32 {
    v.as_deref()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(0)
}

fn boolean(v: &Option<String>) -> bool {
    matches!(v.as_deref(), Some("true" | "t"))
}

fn chr(v: &Option<String>) -> char {
    v.as_deref().and_then(|s| s.chars().next()).unwrap_or('\0')
}

fn string(v: &Option<String>) -> String {
    v.clone().unwrap_or_default()
}

/// A one-dimensional array's text form, element by element.
pub(crate) fn array_items(v: &Option<String>) -> Option<Vec<String>> {
    let s = v.as_deref()?;
    let inner = s.trim().strip_prefix('{')?.strip_suffix('}')?;
    let mut out = Vec::new();
    if inner.is_empty() {
        return Some(out);
    }
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' if quoted => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    Some(out)
}

impl PgHandler {
    /// The catalog rows an analysis reads: PostgreSQL's own objects (oid
    /// below 16384, what `initdb` saw) read once per process, and the
    /// user's read on each call. Reading every catalog in full made each
    /// `CREATE VIEW` take over a second (RP-336). `pg_namespace` is read
    /// whole each time, since `public` (oid 2200) can be renamed or dropped.
    pub(crate) fn rule_catalog(&self) -> PgWireResult<CatalogData> {
        let system = self.system_rule_catalog()?;
        let user = self.rule_catalog_data(false)?;
        let mut d = system.clone();
        d.namespaces = user.namespaces;
        d.relations.extend(user.relations);
        d.attributes.extend(user.attributes);
        d.types.extend(user.types);
        d.procs.extend(user.procs);
        d.operators.extend(user.operators);
        d.casts.extend(user.casts);
        d.aggregates.extend(user.aggregates);
        d.opclasses.extend(user.opclasses);
        d.amops.extend(user.amops);
        d.amprocs.extend(user.amprocs);
        d.collations.extend(user.collations);
        d.ranges.extend(user.ranges);
        d.inherits.extend(user.inherits);
        d.constraints.extend(user.constraints);
        d.database = user.database;
        d.encoding = user.encoding;
        Ok(d)
    }

    /// [`Self::rule_catalog`], indexed, kept for a catalog version and
    /// shared by every session of the database: parse analysis of each
    /// WITH RECURSIVE reads it, and reading the user's half of every catalog
    /// anew was half of what asyncpg's type query took. PostgreSQL's
    /// analysis reads its relcache and syscache, which live until an
    /// invalidation. Read afresh while this session's transaction holds
    /// catalog changes, or a running statement does.
    pub(crate) fn shared_rule_catalog(&self) -> PgWireResult<Arc<Catalog>> {
        struct Kept {
            storage: std::sync::Weak<Storage>,
            db: String,
            version: u64,
            /// A session sees its own temporary schema beside the
            /// database's.
            namespaces: Vec<(String, i64)>,
            catalog: Arc<Catalog>,
        }
        /// As many databases as are kept: each holds `initdb`'s rows too.
        const KEPT: usize = 4;
        static CACHE: std::sync::Mutex<Vec<Kept>> = std::sync::Mutex::new(Vec::new());
        let read = || Ok(Arc::new(Catalog::new(self.rule_catalog()?)));
        if self.storage.in_user_txn() || self.in_catalog_statement() || !self.catalog_untouched() {
            return read();
        }
        // The version before the read, as `committed_cached` takes it.
        let version = crate::catalog_version();
        let namespaces = self.namespaces();
        let here = |k: &Kept| {
            std::ptr::eq(k.storage.as_ptr(), Arc::as_ptr(&self.storage))
                && k.db == self.db()
                && k.namespaces == namespaces
        };
        let cache = || CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(k) = cache().iter().find(|k| k.version == version && here(k)) {
            return Ok(Arc::clone(&k.catalog));
        }
        let catalog = read()?;
        let mut kept = cache();
        kept.retain(|k| k.storage.strong_count() > 0 && !here(k));
        if kept.len() >= KEPT {
            kept.remove(0);
        }
        kept.push(Kept {
            storage: Arc::downgrade(&self.storage),
            db: self.db().to_string(),
            version,
            namespaces,
            catalog: Arc::clone(&catalog),
        });
        Ok(catalog)
    }

    /// Could analysing `query` read a row of the catalogs that is the
    /// user's? Only by a name in it: a relation, a type or a function is
    /// found by its own, and its columns, arguments and array type through
    /// it. So not when no word of `query`, in an identifier or a string, is
    /// in any such name -- except what analysis finds by the types of its
    /// arguments (an operator, a cast, an operator class), or under a name
    /// derived from another (a multirange), of which there must be none.
    fn may_name_user_object(&self, query: &str) -> bool {
        // An identifier written in escapes, or cut short.
        const LONG: usize = 60;
        let words = |text: &str| -> Vec<String> {
            text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .collect()
        };
        if query.contains("U&") || query.contains("u&") {
            return true;
        }
        let mut named: std::collections::HashSet<String> = std::collections::HashSet::new();
        for w in words(query) {
            if w.len() >= LONG {
                return true;
            }
            let lower = w.to_lowercase();
            // `_name`, the array type of `name`.
            named.insert(lower.trim_start_matches('_').to_string());
            named.insert(w.trim_start_matches('_').to_string());
            named.insert(lower);
            named.insert(w);
        }
        let hit = |name: &str| {
            let words = words(name);
            words.is_empty() || words.iter().any(|w| named.contains(w))
        };
        let none = |collection: &'static str| {
            self.type_catalog_docs(collection)
                .is_ok_and(|docs| docs.is_empty())
        };
        let unnamed = |collection: &'static str| {
            self.type_catalog_docs(collection)
                .is_ok_and(|docs| docs.iter().all(|d| d.get_str("_id").is_ok_and(|n| !hit(n))))
        };
        let apart = [
            crate::casts::CAST_COLLECTION,
            crate::catalog_objects::OPERATOR_COLLECTION,
            crate::collations::COLLATION_COLLECTION,
            crate::opclasses::OPCLASS_COLLECTION,
            crate::opclasses::OPFAMILY_COLLECTION,
            crate::opclasses::AMOP_COLLECTION,
            crate::opclasses::AMPROC_COLLECTION,
            Self::AGGREGATE_COLLECTION,
            Self::BASE_TYPE_COLLECTION,
            Self::EXTENSION_COLLECTION,
            Self::RANGE_COLLECTION,
        ]
        .into_iter()
        .all(none);
        let apart = apart
            && [
                Self::COMPOSITE_COLLECTION,
                Self::DOMAIN_COLLECTION,
                Self::ENUM_COLLECTION,
                Self::FUNCTION_COLLECTION,
                Self::MATVIEW_COLLECTION,
                Self::VIEW_COLLECTION,
                secantus_pgcatalog::SEQUENCE_COLLECTION,
            ]
            .into_iter()
            .all(unnamed)
            && self
                .shared_table_defs()
                .is_ok_and(|defs| defs.iter().all(|t| !hit(&t.name)));
        !apart
    }

    /// [`Self::shared_rule_catalog`] of PostgreSQL's own objects alone, made
    /// once for a database.
    fn system_only_catalog(&self) -> PgWireResult<Arc<Catalog>> {
        /// As many databases as are kept.
        const KEPT: usize = 4;
        static CACHE: std::sync::Mutex<Vec<(String, Arc<Catalog>)>> =
            std::sync::Mutex::new(Vec::new());
        let cache = || CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, c)) = cache().iter().find(|(db, _)| db == self.db()) {
            return Ok(Arc::clone(c));
        }
        let mut d = self.system_rule_catalog()?.clone();
        d.database = self.db().to_string();
        let made = Arc::new(Catalog::new(d));
        let mut kept = cache();
        if kept.len() >= KEPT {
            kept.remove(0);
        }
        kept.push((self.db().to_string(), Arc::clone(&made)));
        Ok(made)
    }

    /// PostgreSQL's own objects' rows, read once per process for the
    /// system rules' trees and every analysis after: reading them is most
    /// of what either costs.
    fn system_rule_catalog(&self) -> PgWireResult<&'static CatalogData> {
        static SYSTEM: OnceLock<CatalogData> = OnceLock::new();
        match SYSTEM.get() {
            Some(s) => Ok(s),
            None => {
                let s = self.rule_catalog_data(true)?;
                Ok(SYSTEM.get_or_init(|| s))
            }
        }
    }

    /// One half of [`Self::rule_catalog`]'s rows: `system` keeps
    /// PostgreSQL's own objects (oid below 16384), otherwise the user's,
    /// with every namespace.
    pub(crate) fn rule_catalog_data(&self, system: bool) -> PgWireResult<CatalogData> {
        let op = if system { "<" } else { ">=" };
        let keep = |o: u32| (o < 16384) == system;
        let mut d = CatalogData::default();
        for r in text_rows(
            self,
            "select oid::text, nspname::text from pg_catalog.pg_namespace",
        )? {
            if !system || oid(&r[0]) < 16384 {
                d.namespaces.push((oid(&r[0]), string(&r[1])));
            }
        }
        for r in text_rows(
            self,
            &format!(
                "select oid::text, relname::text, relnamespace::text, relkind::text, \
             reltype::text, reloftype::text, relnatts::text from pg_catalog.pg_class where oid {op} 16384"
            ),
        )? {
            if keep(oid(&r[0])) {
                d.relations.push(RelRow {
                    oid: oid(&r[0]),
                    name: string(&r[1]),
                    nsp: oid(&r[2]),
                    kind: chr(&r[3]),
                    reltype: oid(&r[4]),
                    reloftype: oid(&r[5]),
                    natts: int(&r[6]),
                });
            }
        }
        for r in text_rows(
            self,
            &format!("select attrelid::text, attnum::text, attname::text, atttypid::text, \
             atttypmod::text, attcollation::text, attisdropped::text from pg_catalog.pg_attribute where attrelid {op} 16384"),
        )? {
            if keep(oid(&r[0])) {
                d.attributes.push(AttRow {
                    relid: oid(&r[0]),
                    num: int(&r[1]),
                    name: string(&r[2]),
                    typid: oid(&r[3]),
                    typmod: int(&r[4]),
                    collation: oid(&r[5]),
                    dropped: boolean(&r[6]),
                });
            }
        }
        for r in text_rows(
            self,
            &format!(
                "select oid::text, typname::text, typnamespace::text, typlen::text, \
             typbyval::text, typalign::text, typtype::text, typcategory::text, \
             typispreferred::text, typisdefined::text, typrelid::text, typelem::text, \
             typarray::text, typbasetype::text, typtypmod::text, typcollation::text, \
             typsubscript::oid::text from pg_catalog.pg_type where oid {op} 16384"
            ),
        )? {
            if keep(oid(&r[0])) {
                d.types.push(TypeRow {
                    oid: oid(&r[0]),
                    name: string(&r[1]),
                    nsp: oid(&r[2]),
                    len: int(&r[3]) as i16,
                    byval: boolean(&r[4]),
                    align: chr(&r[5]),
                    typtype: chr(&r[6]),
                    category: chr(&r[7]),
                    preferred: boolean(&r[8]),
                    isdefined: boolean(&r[9]),
                    relid: oid(&r[10]),
                    elem: oid(&r[11]),
                    array: oid(&r[12]),
                    basetype: oid(&r[13]),
                    typmod: int(&r[14]),
                    collation: oid(&r[15]),
                    subscript: oid(&r[16]),
                });
            }
        }
        for r in text_rows(
            self,
            &format!("select oid::text, proname::text, pronamespace::text, prokind::text, \
             proretset::text, prorettype::text, pronargs::text, pronargdefaults::text, \
             proargtypes::text, proallargtypes::text, proargmodes::text, \
             proargnames::text, provariadic::text, proargdefaults::text from pg_catalog.pg_proc where oid {op} 16384"),
        )? {
            if keep(oid(&r[0])) {
                let argtypes = r[8]
                    .as_deref()
                    .unwrap_or_default()
                    .split_whitespace()
                    .filter_map(|x| x.parse().ok())
                    .collect();
                d.procs.push(ProcRow {
                    oid: oid(&r[0]),
                    name: string(&r[1]),
                    nsp: oid(&r[2]),
                    kind: chr(&r[3]),
                    retset: boolean(&r[4]),
                    rettype: oid(&r[5]),
                    nargs: int(&r[6]),
                    nargdefaults: int(&r[7]),
                    argtypes,
                    allargtypes: array_items(&r[9])
                        .map(|v| v.iter().filter_map(|x| x.parse().ok()).collect()),
                    argmodes: array_items(&r[10])
                        .map(|v| v.iter().filter_map(|x| x.chars().next()).collect()),
                    argnames: array_items(&r[11]),
                    variadic: oid(&r[12]),
                    argdefaults: r[13].clone(),
                });
            }
        }
        for r in text_rows(
            self,
            &format!(
                "select oid::text, oprname::text, oprnamespace::text, oprkind::text, \
             oprleft::text, oprright::text, oprresult::text, oprcode::oid::text, \
             oprcom::text, oprnegate::text from pg_catalog.pg_operator where oid {op} 16384"
            ),
        )? {
            if keep(oid(&r[0])) {
                d.operators.push(OperRow {
                    oid: oid(&r[0]),
                    name: string(&r[1]),
                    nsp: oid(&r[2]),
                    kind: chr(&r[3]),
                    left: oid(&r[4]),
                    right: oid(&r[5]),
                    result: oid(&r[6]),
                    code: oid(&r[7]),
                    com: oid(&r[8]),
                    negate: oid(&r[9]),
                });
            }
        }
        for r in text_rows(
            self,
            &format!(
                "select oid::text, castsource::text, casttarget::text, castfunc::text, \
             castcontext::text, castmethod::text from pg_catalog.pg_cast where oid {op} 16384"
            ),
        )? {
            if keep(oid(&r[0])) {
                d.casts.push(CastRow {
                    source: oid(&r[1]),
                    target: oid(&r[2]),
                    func: oid(&r[3]),
                    context: chr(&r[4]),
                    method: chr(&r[5]),
                });
            }
        }
        for r in text_rows(
            self,
            &format!(
                "select aggfnoid::oid::text, aggkind::text, aggnumdirectargs::text, \
             aggtranstype::text from pg_catalog.pg_aggregate where aggfnoid::oid {op} 16384"
            ),
        )? {
            if keep(oid(&r[0])) {
                d.aggregates.push(AggRow {
                    fnoid: oid(&r[0]),
                    kind: chr(&r[1]),
                    numdirectargs: int(&r[2]),
                    transtype: oid(&r[3]),
                });
            }
        }
        for r in text_rows(
            self,
            &format!("select oid::text, opcmethod::text, opcfamily::text, opcintype::text, \
             opcdefault::text, opcname::text, opcnamespace::text from pg_catalog.pg_opclass where oid {op} 16384"),
        )? {
            if keep(oid(&r[0])) {
                d.opclasses.push(OpclassRow {
                    oid: oid(&r[0]),
                    name: string(&r[5]),
                    nsp: oid(&r[6]),
                    method: oid(&r[1]),
                    family: oid(&r[2]),
                    intype: oid(&r[3]),
                    default: boolean(&r[4]),
                });
            }
        }
        for r in text_rows(
            self,
            &format!(
                "select amopfamily::text, amoplefttype::text, amoprighttype::text, \
             amopstrategy::text, amoppurpose::text, amopopr::text, amopmethod::text \
             from pg_catalog.pg_amop where amopfamily {op} 16384"
            ),
        )? {
            if keep(oid(&r[0])) {
                d.amops.push(AmopRow {
                    family: oid(&r[0]),
                    lefttype: oid(&r[1]),
                    righttype: oid(&r[2]),
                    strategy: int(&r[3]),
                    purpose: chr(&r[4]),
                    opr: oid(&r[5]),
                    method: oid(&r[6]),
                });
            }
        }
        for r in text_rows(
            self,
            &format!(
                "select amprocfamily::text, amproclefttype::text, amprocrighttype::text, \
             amprocnum::text, amproc::oid::text from pg_catalog.pg_amproc where amprocfamily {op} 16384"
            ),
        )? {
            if keep(oid(&r[0])) {
                d.amprocs.push(AmprocRow {
                    family: oid(&r[0]),
                    lefttype: oid(&r[1]),
                    righttype: oid(&r[2]),
                    num: int(&r[3]),
                    proc_: oid(&r[4]),
                });
            }
        }
        // Relations' constraints: a grouped query's functional dependencies
        // (primary keys) and ON CONFLICT ON CONSTRAINT.
        for r in text_rows(
            self,
            &format!("select conrelid::text, oid::text, conkey::text, condeferrable::text, \
             conname::text, contype::text from pg_catalog.pg_constraint where conrelid <> 0 and conrelid {op} 16384"),
        )? {
            if keep(oid(&r[0])) {
                let cols = array_items(&r[2])
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|c| c.trim().parse::<i16>().ok())
                    .collect();
                d.constraints.push(ConRow {
                    oid: oid(&r[1]),
                    relid: oid(&r[0]),
                    name: string(&r[4]),
                    contype: chr(&r[5]),
                    conkey: cols,
                    deferrable: boolean(&r[3]),
                });
            }
        }
        for r in text_rows(
            self,
            &format!(
                "select oid::text, collname::text, collnamespace::text, collencoding::text \
             from pg_catalog.pg_collation where oid {op} 16384"
            ),
        )? {
            if keep(oid(&r[0])) {
                d.collations.push(CollRow {
                    oid: oid(&r[0]),
                    name: string(&r[1]),
                    nsp: oid(&r[2]),
                    encoding: int(&r[3]),
                });
            }
        }
        for r in text_rows(
            self,
            &format!(
                "select rngtypid::text, rngsubtype::text, rngmultitypid::text, rngcollation::text \
             from pg_catalog.pg_range where rngtypid {op} 16384"
            ),
        )? {
            if keep(oid(&r[0])) {
                d.ranges.push(RangeRow {
                    typid: oid(&r[0]),
                    subtype: oid(&r[1]),
                    multitypid: oid(&r[2]),
                    collation: oid(&r[3]),
                });
            }
        }
        for r in text_rows(
            self,
            &format!(
                "select inhrelid::text, inhparent::text from pg_catalog.pg_inherits where inhrelid {op} 16384"
            ),
        )? {
            if keep(oid(&r[0])) {
                d.inherits.push((oid(&r[0]), oid(&r[1])));
            }
        }
        d.database = self.db().to_string();
        d.encoding = 6;
        Ok(d)
    }

    /// The system rules' trees, analysed once per process from the
    /// catalog `initdb` leaves.
    pub(crate) fn system_rule_trees(&self) -> Arc<SystemTrees> {
        static TREES: OnceLock<Arc<SystemTrees>> = OnceLock::new();
        if let Some(t) = TREES.get() {
            return Arc::clone(t);
        }
        let data = match self.system_rule_catalog() {
            Ok(d) => d.clone(),
            Err(e) => {
                // Not cached: the next read of pg_rewrite tries again.
                eprintln!("secantusd-pg: the system rules' pg_rewrite trees were not built: {e:?}");
                return Arc::new(HashMap::new());
            }
        };
        let cat = Catalog::new(data);
        let mut map = HashMap::new();
        for (relid, name, trees) in secantus_pgplan::nodetostring::system::system_rule_trees(&cat) {
            match trees {
                Ok(t) => {
                    map.insert((i64::from(relid), name), (t.ev_qual, t.ev_action));
                }
                Err(e) => eprintln!(
                    "secantusd-pg: no pg_rewrite trees for system rule \"{name}\" of relation {relid}: {e}"
                ),
            }
        }
        Arc::clone(TREES.get_or_init(|| Arc::new(map)))
    }

    /// The system views' stored queries, analysed once per process as
    /// [`Self::system_rule_trees`] analyses them.
    fn system_view_queries(&self) -> PgWireResult<&'static SystemViewQueries> {
        static QUERIES: OnceLock<SystemViewQueries> = OnceLock::new();
        if let Some(q) = QUERIES.get() {
            return Ok(q);
        }
        let cat = Catalog::new(self.system_rule_catalog()?.clone());
        let queries = secantus_pgplan::nodetostring::system::system_view_queries(&cat);
        Ok(QUERIES.get_or_init(|| queries.into_iter().collect()))
    }

    /// `pg_get_viewdef` of the system view `oid` (RP-798), `None` when there
    /// is no such view: its stored query, printed over the catalog as the
    /// statement sees it, since what is qualified depends on the session's
    /// `search_path` and on what the schemas in it hold. `printing` keeps
    /// that catalog for the statement.
    pub(crate) fn system_viewdef(
        &self,
        oid: i64,
        style: secantus_pgplan::nodetostring::deparse::Style,
        printing: &std::cell::OnceCell<Catalog>,
    ) -> Result<Option<String>, PlanError> {
        let queries = self.system_view_queries().map_err(Self::to_plan_error)?;
        let Some((relid, query)) = u32::try_from(oid)
            .ok()
            .and_then(|o| queries.get_key_value(&o))
        else {
            return Ok(None);
        };
        let cat = match printing.get() {
            Some(c) => c,
            None => {
                let data = self
                    .within_block(|| self.rule_catalog())
                    .map_err(Self::to_plan_error)?;
                printing.get_or_init(|| Catalog::new(data))
            }
        };
        let ctx = secantus_pgplan::nodetostring::AnalysisContext {
            catalog: cat,
            search_path: self.rule_search_path(cat),
            temp_namespace: self.rule_temp_namespace(cat),
            allow_system_table_mods: false,
        };
        query
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|q| secantus_pgplan::nodetostring::deparse::viewdef(&ctx, *relid, q, style))
            .map(Some)
            .map_err(|e| {
                PlanError::Sqlstate(
                    "0A000",
                    format!("the definition of system view {relid} cannot be printed: {e}"),
                )
            })
    }

    /// `pg_views`' rows for the views `initdb` makes in `pg_catalog` and
    /// `information_schema` (RP-1710), each owned by the bootstrap superuser
    /// and defined as `pg_get_viewdef(oid)` prints it. A view whose stored
    /// query cannot be printed is left out, as PostgreSQL would refuse the
    /// whole scan rather than show a wrong definition.
    pub(crate) fn system_view_rows(&self, f: &dyn Fn(&str) -> String) -> Vec<bson::Document> {
        let Ok(queries) = self.system_view_queries() else {
            return Vec::new();
        };
        let Ok(data) = self.system_rule_catalog() else {
            return Vec::new();
        };
        let names = Catalog::new(data.clone());
        let owner = self.bootstrap_superuser();
        let printing = std::cell::OnceCell::new();
        let style = secantus_pgplan::nodetostring::deparse::Style {
            pretty: false,
            wrap: 0,
        };
        let mut oids: Vec<u32> = queries.keys().copied().collect();
        oids.sort_unstable();
        oids.into_iter()
            .filter_map(|oid| {
                let rel = names.rel(oid)?;
                let schema = names.namespace_name(rel.nsp)?;
                let text = match self.system_viewdef(i64::from(oid), style, &printing) {
                    Ok(Some(t)) => t,
                    Ok(None) => return None,
                    Err(e) => {
                        eprintln!(
                            "secantusd-pg: pg_views has no row for system view {}: {e:?}",
                            rel.name
                        );
                        return None;
                    }
                };
                let mut d = bson::Document::new();
                d.insert(f("schemaname"), schema);
                d.insert(f("viewname"), rel.name.as_str());
                d.insert(f("viewowner"), owner.as_str());
                d.insert(f("definition"), text);
                Some(d)
            })
            .collect()
    }

    /// The session's temporary namespace, once it has one.
    fn rule_temp_namespace(&self, cat: &Catalog) -> Option<u32> {
        cat.namespace_oid(&self.temp_schema_name())
    }

    /// The active `search_path` as namespace oids (`"$user"` is the role's
    /// own schema when there is one, `pg_temp` the session's temporary one).
    fn rule_search_path(&self, cat: &Catalog) -> Vec<u32> {
        let path = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get("search_path")
            .cloned()
            .unwrap_or_else(|| "\"$user\", public".to_string());
        let role = self.current_role_name();
        path.split(',')
            .filter_map(|p| {
                let p = p.trim();
                let name = if p == "\"$user\"" || p == "$user" {
                    role.clone()
                } else if let Some(q) = p.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
                    q.replace("\"\"", "\"")
                } else {
                    p.to_ascii_lowercase()
                };
                if name == "pg_temp" {
                    return self.rule_temp_namespace(cat);
                }
                cat.namespace_oid(&name)
            })
            .collect()
    }

    /// Remember the query string the statement now running came from, and
    /// its place in it: a rule's tree records source offsets into that
    /// string, as PostgreSQL's do.
    pub(crate) fn set_statement_source(&self, source: &str, index: usize) {
        *self
            .statement_source
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((source.to_string(), index));
    }

    /// Make `sql` the statement source, as SPI hands a PL/pgSQL
    /// statement's text (or an EXECUTE's string) to the parser on its own;
    /// returns the source around it for [`Self::restore_statement_source`].
    pub(crate) fn enter_statement_source(&self, sql: &str) -> Option<(String, usize)> {
        self.statement_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace((sql.to_string(), 0))
    }

    pub(crate) fn restore_statement_source(&self, outer: Option<(String, usize)>) {
        *self
            .statement_source
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = outer;
    }

    /// The trees `CREATE VIEW` (`kind` 'v'), `CREATE MATERIALIZED VIEW`
    /// ('m') or `CREATE RULE` ('r') stores for the
    /// relation `relid`, from the statement that is running. `None` when
    /// the statement cannot be found in its query string (a statement a
    /// PL/pgSQL function runs) or the analysis refuses something it does
    /// not transcribe: no tree rather than a wrong one.
    pub(crate) fn statement_rule_trees(
        &self,
        kind: char,
        relname: &str,
        rulename: &str,
        relid: i64,
    ) -> PgWireResult<Option<(String, String)>> {
        match self.statement_rule_trees_inner(kind, relname, rulename, relid) {
            Ok(t) => Ok(Some(t)),
            // An error PostgreSQL's analysis (or DefineView /
            // DefineQueryRewrite) raises refuses the statement (RP-282).
            Err(TreeError::Refused(e)) => {
                let mut info = ErrorInfo::new(
                    "ERROR".into(),
                    e.sqlstate.unwrap_or("XX000").into(),
                    e.message,
                );
                info.detail = e.detail;
                info.hint = e.hint;
                Err(PgWireError::UserError(Box::new(info)))
            }
            Err(TreeError::NoTree(e)) => {
                // A construct the transcription does not cover leaves the
                // trees NULL rather than wrong; say so, since pg_rewrite
                // will not.
                eprintln!(
                    "secantusd-pg: no pg_rewrite trees recorded for rule \"{rulename}\" of \"{relname}\": {e}"
                );
                Ok(None)
            }
        }
    }

    /// What PostgreSQL's parse analysis refuses of the running CREATE VIEW,
    /// CREATE MATERIALIZED VIEW or CREATE RULE, raised before anything else
    /// is looked at (its errors come first there too). `NoTree` is not an
    /// error here: the statement goes ahead, and records no trees later.
    pub(crate) fn statement_rule_refusal(
        &self,
        kind: char,
        relname: &str,
        rulename: &str,
        relid: i64,
    ) -> PgWireResult<()> {
        match self.statement_rule_trees_inner(kind, relname, rulename, relid) {
            Err(TreeError::Refused(e)) => {
                // At `parser_errposition`'s location, where it has one
                // (RP-1089: a set operation's unmatched column).
                if let Some(l) = e.location {
                    secantus_pgplan::set_error_location(l);
                }
                let mut info = ErrorInfo::new(
                    "ERROR".into(),
                    e.sqlstate.unwrap_or("XX000").into(),
                    e.message,
                );
                info.detail = e.detail;
                info.hint = e.hint;
                Err(PgWireError::UserError(Box::new(info)))
            }
            _ => Ok(()),
        }
    }

    /// What PostgreSQL's parse analysis refuses of a plain SELECT with a
    /// WITH RECURSIVE (RP-295): a recursive term that changes a column's
    /// type (42804) or holds an aggregate (42P19), which the executor would
    /// otherwise run -- without a LIMIT, for ever. Anything the
    /// transcription does not cover lets the statement go ahead.
    pub(crate) fn recursive_select_refusal(&self, query: &str) -> PgWireResult<()> {
        if !query.to_ascii_lowercase().contains("recursive") {
            return Ok(());
        }
        // An aborted block analyses nothing: the statement is 25P02.
        if self.txn_failed.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        let Ok(parsed) = pg_query::parse(query) else {
            return Ok(());
        };
        use pg_query::protobuf::node::Node as N;
        let [raw] = parsed.protobuf.stmts.as_slice() else {
            return Ok(());
        };
        let recursive = matches!(
            raw.stmt.as_ref().and_then(|s| s.node.as_ref()),
            Some(N::SelectStmt(s)) if s.with_clause.as_ref().is_some_and(|w| w.recursive)
        );
        if !recursive {
            return Ok(());
        }
        // A client's catalog query names none of the user's objects, and
        // the system's alone are read once, not after each DDL.
        let cat = if self.may_name_user_object(query) {
            self.shared_rule_catalog()
        } else {
            self.system_only_catalog()
        };
        let Ok(cat) = cat else {
            return Ok(());
        };
        let ctx = secantus_pgplan::nodetostring::AnalysisContext {
            catalog: &cat,
            search_path: self.rule_search_path(&cat),
            temp_namespace: self.rule_temp_namespace(&cat),
            allow_system_table_mods: false,
        };
        match secantus_pgplan::nodetostring::analyze_select(&ctx, query, 0) {
            Err(e) if e.sqlstate.is_some() => {
                let mut info = ErrorInfo::new(
                    "ERROR".into(),
                    e.sqlstate.unwrap_or("XX000").into(),
                    e.message,
                );
                info.detail = e.detail;
                info.hint = e.hint;
                // Raised before the statement runs, so nothing after this
                // positions it.
                info.position = e
                    .location
                    .and_then(|l| usize::try_from(l).ok())
                    .and_then(|l| query.get(..l))
                    .map(|before| (before.chars().count() + 1).to_string());
                Err(Self::restore_position(
                    PgWireError::UserError(Box::new(info)),
                    self.string_map(query).as_ref(),
                ))
            }
            _ => Ok(()),
        }
    }

    /// [`tree_objects`] of each expression over the relation `from` (its FROM
    /// item's text), as the catalog in `cat` resolves its operators and
    /// functions; nothing for one the analysis does not transcribe.
    pub(crate) fn expression_objects(
        &self,
        cat: &Catalog,
        from: &str,
        expr: &str,
    ) -> Vec<(i64, i64)> {
        let ctx = secantus_pgplan::nodetostring::AnalysisContext {
            catalog: cat,
            search_path: self.rule_search_path(cat),
            temp_namespace: self.rule_temp_namespace(cat),
            allow_system_table_mods: false,
        };
        let source = format!("SELECT {expr} FROM {from}");
        secantus_pgplan::nodetostring::select_tree(&ctx, &source)
            .map(|t| tree_objects(&t))
            .unwrap_or_default()
    }

    /// For the running `CREATE VIEW` of `relname`: whether its query opens
    /// a temporary relation, and whether a schema was written for the view
    /// (`DefineView`'s `isQueryUsingTempRelation`). `None` when the
    /// statement's text or its analysis is out of reach.
    pub(crate) fn statement_view_uses_temp(&self, relname: &str) -> Option<(bool, bool)> {
        let (source, index) = self
            .statement_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let parsed = pg_query::parse(&source).ok()?;
        use pg_query::protobuf::node::Node as N;
        let is_it = |i: usize| {
            matches!(
                parsed.protobuf.stmts.get(i).and_then(|r| r.stmt.as_ref()).and_then(|s| s.node.as_ref()),
                Some(N::ViewStmt(v)) if v.view.as_ref().is_some_and(|r| r.relname == relname)
            )
        };
        let index = if is_it(index) {
            index
        } else {
            (0..parsed.protobuf.stmts.len()).find(|i| is_it(*i))?
        };
        let cat = Catalog::new(self.rule_catalog().ok()?);
        let ctx = secantus_pgplan::nodetostring::AnalysisContext {
            catalog: &cat,
            search_path: self.rule_search_path(&cat),
            temp_namespace: self.rule_temp_namespace(&cat),
            allow_system_table_mods: self.allow_system_table_mods(),
        };
        secantus_pgplan::nodetostring::view_query_uses_temp(&ctx, &source, index).ok()
    }

    fn statement_rule_trees_inner(
        &self,
        kind: char,
        relname: &str,
        rulename: &str,
        relid: i64,
    ) -> Result<(String, String), TreeError> {
        let (source, index) = self
            .statement_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| TreeError::NoTree("the statement's query string is not known".into()))?;
        let parsed = pg_query::parse(&source).map_err(|e| TreeError::NoTree(e.to_string()))?;
        let matches = |i: usize| -> bool {
            let Some(n) = parsed
                .protobuf
                .stmts
                .get(i)
                .and_then(|r| r.stmt.as_ref())
                .and_then(|s| s.node.as_ref())
            else {
                return false;
            };
            use pg_query::protobuf::node::Node as N;
            match n {
                N::ViewStmt(v) if kind == 'v' => {
                    v.view.as_ref().is_some_and(|r| r.relname == relname)
                }
                N::CreateTableAsStmt(c) if kind == 'm' => c
                    .into
                    .as_ref()
                    .and_then(|i| i.rel.as_ref())
                    .is_some_and(|r| r.relname == relname),
                N::RuleStmt(r) if kind == 'r' => {
                    r.rulename == rulename
                        && r.relation.as_ref().is_some_and(|x| x.relname == relname)
                }
                _ => false,
            }
        };
        let index = if matches(index) {
            index
        } else {
            (0..parsed.protobuf.stmts.len())
                .find(|i| matches(*i))
                .ok_or_else(|| {
                    TreeError::NoTree("the statement is not in its query string".into())
                })?
        };
        let data = self
            .rule_catalog()
            .map_err(|e| TreeError::NoTree(format!("{e:?}")))?;
        let cat = Catalog::new(data);
        let ctx = secantus_pgplan::nodetostring::AnalysisContext {
            catalog: &cat,
            search_path: self.rule_search_path(&cat),
            temp_namespace: self.rule_temp_namespace(&cat),
            allow_system_table_mods: self.allow_system_table_mods(),
        };
        let oid = u32::try_from(relid).map_err(|e| TreeError::NoTree(e.to_string()))?;
        let trees = match kind {
            'v' => secantus_pgplan::nodetostring::analyze_create_view(&ctx, &source, index, oid),
            'm' => secantus_pgplan::nodetostring::analyze_create_matview(&ctx, &source, index, oid),
            _ => secantus_pgplan::nodetostring::analyze_create_rule(&ctx, &source, index, oid),
        }
        .map_err(|mut e| {
            if e.sqlstate.is_some() {
                // A location counts in the whole query string; the error's
                // position counts in this statement, from its first
                // character (the batch adds the statement's offset).
                let start = parsed.protobuf.stmts.get(index).map_or(0, |r| {
                    let at = usize::try_from(r.stmt_location).unwrap_or(0);
                    let rest = source.get(at..).unwrap_or("");
                    at + (rest.len() - rest.trim_start().len())
                });
                e.location = e
                    .location
                    .and_then(|l| usize::try_from(l).ok())
                    .and_then(|l| l.checked_sub(start))
                    .and_then(|l| i32::try_from(l).ok());
                TreeError::Refused(e)
            } else {
                TreeError::NoTree(e.message)
            }
        })?;
        Ok((trees.ev_qual, trees.ev_action))
    }

    /// The objects whose rule trees record a dependency on the constraint
    /// `con` (`Query.constraintDeps`, which `recordDependencyOnExpr` turns
    /// into pg_depend rows): `(kind, name, table)` for each view,
    /// materialized view and rule, `table` naming a rule's relation.
    pub(crate) fn constraint_rule_dependents(
        &self,
        con: i64,
    ) -> Vec<(&'static str, String, String)> {
        let mut out = Vec::new();
        let lists = |a: &str| constraint_deps(a).contains(&con);
        for (coll, key, kind) in [
            (Self::VIEW_COLLECTION, "view", "view"),
            (Self::MATVIEW_COLLECTION, "matview", "materialized view"),
        ] {
            for d in self
                .type_catalog_docs(coll)
                .map(|d| {
                    d.iter()
                        .map(|d| Document::clone(d))
                        .collect::<Vec<Document>>()
                })
                .unwrap_or_default()
            {
                if d.get_str("ev_action").is_ok_and(lists) {
                    let name = d
                        .get_str(key)
                        .or_else(|_| d.get_str("_id"))
                        .unwrap_or_default();
                    out.push((kind, name.to_string(), String::new()));
                }
            }
        }
        for d in self.rule_docs() {
            if d.get_str("ev_action").is_ok_and(lists) {
                out.push((
                    "rule",
                    d.get_str("name").unwrap_or_default().to_string(),
                    d.get_str("table").unwrap_or_default().to_string(),
                ));
            }
        }
        out
    }
}

/// The functions, operators and constants' types a tree names, as
/// `find_expr_references` records them, by `(class, oid)`.
pub(crate) fn tree_objects(tree: &str) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    let mut words = tree.split_ascii_whitespace();
    while let Some(w) = words.next() {
        let class = match w {
            ":funcid" | ":aggfnoid" | ":winfnoid" => 1255,
            ":opno" => 2617,
            ":consttype" => 1247,
            _ => continue,
        };
        if let Some(oid) = words.next().and_then(|n| n.parse().ok()) {
            if !out.contains(&(class, oid)) {
                out.push((class, oid));
            }
        }
    }
    out
}

/// Every constraint oid a stored tree's queries list in `constraintDeps`.
pub(crate) fn constraint_deps(tree: &str) -> Vec<i64> {
    let mut out = Vec::new();
    let mut rest = tree;
    while let Some(at) = rest.find(":constraintDeps (o") {
        rest = &rest[at + ":constraintDeps (o".len()..];
        let end = rest.find(')').unwrap_or(rest.len());
        out.extend(
            rest[..end]
                .split_whitespace()
                .filter_map(|n| n.parse::<i64>().ok()),
        );
        rest = &rest[end..];
    }
    out
}

/// Why a statement records no trees.
pub(crate) enum TreeError {
    /// PostgreSQL refuses the statement.
    Refused(secantus_pgplan::nodetostring::AnalysisError),
    /// The trees cannot be built here; the statement goes ahead.
    NoTree(String),
}
