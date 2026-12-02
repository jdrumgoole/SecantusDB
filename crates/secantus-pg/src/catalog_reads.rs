//! The catalog reads PostgreSQL 15.19 makes for a statement (RP-225),
//! counted in `pg_stat_sys_tables` / `pg_stat_sys_indexes` as PostgreSQL
//! counts them.
//!
//! PostgreSQL reads its catalogs through per-backend caches
//! ([`crate::catcache`]), so what a statement scans depends on what the
//! backend already holds: a new session's first query on a table builds
//! the table's relation cache entry and those of its indexes, looks its
//! name up along the search path, finds its operators and their
//! operator-family memberships, and asks for each column's statistics;
//! the same query again finds all of that cached and scans nothing. This
//! module walks a statement as PostgreSQL's parser, planner and executor
//! do, in the order and under the conditions of their C sources, and asks
//! the caches for each key they would look up:
//!
//! - backend start (`InitPostgres`, with the relation cache init files in
//!   place): the database and role, the four `pg_db_role_setting` scans of
//!   `process_settings`, and `pg_db_role_setting`'s own descriptor, which no
//!   init file holds;
//! - `namespace.c`: the search path's schemas, a relation's or a type's
//!   name along it;
//! - `relcache.c`: a relation's descriptor (`RelationBuildDesc`: its
//!   `pg_class` row, its access method, its attributes; an index's
//!   `pg_index` row, operator classes (`LookupOpclassInfo`) and attribute
//!   options), its index list and extended-statistics list;
//! - `parse_func.c`, `parse_oper.c`, `parse_coerce.c`, `parse_collate.c`:
//!   function and operator resolution, coercions, and the result type of
//!   every expression node;
//! - `plancat.c`, `costsize.c`, `selfuncs.c`, `initsplan.c`: the size
//!   estimate (every column's width when the table was never measured),
//!   each restriction's statistics, an equality's operator families, a
//!   B-tree's correlation, the tablespace's costs;
//! - the executor: the permission check (`RELOID`), the result's types,
//!   and the scans a query makes of a catalog it reads directly.
//!
//! What it does not model is said where it stops; a statement shape it
//! does not walk counts what it reached.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use bson::Bson;
use pg_query::protobuf as pb;
use pg_query::NodeEnum as N;

use crate::catalog_facts::{
    self as cf, builtin, BOOL, BTREE_AM, HEAP_AM, INT4, INT8, NUMERIC, PG_CATALOG, PUBLIC, TEXT,
    TID, UNKNOWN,
};
use crate::catcache::{Backend, Cache, Counter, Inval, Key, Scan, K};
use crate::PgHandler;

mod catalog_join;
mod rewrite;

/// A relation as the model reads it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Rel {
    pub oid: i64,
    pub name: String,
    pub nsp: i64,
    pub kind: char,
    pub catalog: bool,
    pub in_init_file: bool,
    /// `pg_attribute` rows with attnum > 0: the dropped ones too.
    pub natts: i64,
    /// The live columns: `(attnum, name, type)`.
    pub columns: Vec<(i64, String, i64)>,
    /// `relpages > 0 && reltuples >= 0`: the size estimate needs no widths.
    pub measured: bool,
    /// The columns with a `pg_statistic` row.
    pub stats: HashSet<i64>,
    pub indexes: Vec<Index>,
    /// `reltablespace`, 0 for the database's.
    pub tablespace: i64,
    pub defaults: i64,
    pub checks: i64,
    /// A view's definition: its rule.
    pub view: Option<String>,
    /// `reltoastrelid` is set: the table has a TOAST table.
    pub toast: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Index {
    pub oid: i64,
    /// Its name, and its columns' (`pg_attribute`'s `attname`).
    pub name: String,
    pub attnames: Vec<String>,
    pub natts: i64,
    /// Key columns' attnums, 0 for an expression.
    pub keys: Vec<i64>,
    pub classes: Vec<i64>,
    pub am: i64,
    pub in_init_file: bool,
    /// `indisunique`.
    pub unique: bool,
}

/// An index condition: its operator, its input collation, and the
/// operator of the restriction it came from (a pattern's, for the equality
/// its fixed prefix becomes).
type IndexCond = (i64, i64, i64);

/// `typcache.c`'s `TCFLAGS_CHECKED_*` flags, and what a caller asks for.
const TC_BTREE: u32 = 1;
const TC_HASH: u32 = 2;
const TC_EQ: u32 = 4;
const TC_LT: u32 = 8;
const TC_GT: u32 = 16;
const TC_CMP: u32 = 32;
const TC_HASHPROC: u32 = 64;
const HASH_AM: i64 = 405;

/// A type's default operator classes' families and input types, and its
/// ordering and equality operators, as the type cache finds them.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TypeOps {
    pub btree: Option<(i64, i64)>,
    pub hash: Option<(i64, i64)>,
    pub eq: i64,
    pub lt: i64,
    pub gt: i64,
}

/// The database's default tablespace (`MyDatabaseTableSpace`).
const DEFAULT_TABLESPACE: i64 = 1663;

/// `pg_event_trigger` and its name index.
const EVENT_TRIGGER: i64 = 3466;
const EVENT_TRIGGER_NAME_INDEX: i64 = 3467;
const RELATION_RELATION: i64 = 1259;
/// `pg_table_is_visible`.
const TABLE_IS_VISIBLE: i64 = 2079;
const ATTRIBUTE_RELATION: i64 = 1249;
const TYPE_RELATION: i64 = 1247;
const INDEX_RELATION: i64 = 2610;
const DATABASE_RELATION: i64 = 1262;
const PROCEDURE_RELATION: i64 = 1255;
const REWRITE_RELATION: i64 = 2618;
const DEPEND_RELATION: i64 = 2608;
const DEPEND_DEPENDER_INDEX: i64 = 2673;
const DEPEND_REFERENCE_INDEX: i64 = 2674;
const SHDEPEND_RELATION: i64 = 1214;
const SHDEPEND_DEPENDER_INDEX: i64 = 1232;
const DESCRIPTION_RELATION: i64 = 2609;
const DESCRIPTION_INDEX: i64 = 2675;
const SECLABEL_RELATION: i64 = 3596;
const SECLABEL_INDEX: i64 = 3597;
const INIT_PRIVS_RELATION: i64 = 3394;
const INIT_PRIVS_INDEX: i64 = 3395;
const STATISTIC_RELATION: i64 = 2619;
const STATISTIC_INDEX: i64 = 2696;
/// `FirstUnpinnedObjectId`: `isObjectPinned` below it, so no dependency
/// on such an object is recorded.
const FIRST_UNPINNED_OBJECT_ID: i64 = 12000;

/// `FirstNormalObjectId`: a user's objects start here.
const FIRST_NORMAL_OBJECT_ID: i64 = 16384;

/// How deep an expression is walked.
const MAX_DEPTH: u32 = 400;

/// The longest statement text walked, in bytes.
const MAX_WALKED_TEXT: usize = 64 * 1024;

/// What the statement's FROM put in scope.
#[derive(Debug, Clone, Default)]
struct Scope {
    rels: Vec<(String, Rel)>,
}

/// A base relation's planner inputs: the columns its target needs and its
/// restriction clauses.
#[derive(Debug, Clone, Default)]
struct Needs {
    target: Vec<i64>,
    /// `(attnum, operator, the other side's a constant)`.
    quals: Vec<(i64, i64, bool)>,
    /// Columns read anywhere (for an index-only scan).
    all: HashSet<i64>,
    /// Equality constants on columns, for a catalog's executor scan.
    eq_consts: Vec<(i64, Bson)>,
    /// Inequality constants on columns, `column op constant` with the
    /// column put on the left: `(attnum, "<" | "<=" | ">" | ">=", value)`.
    range_consts: Vec<(i64, &'static str, Bson)>,
    /// `column IN (...)`: `(attnum, element type)`.
    saops: Vec<(i64, i64)>,
    /// Columns in join clauses.
    joins: Vec<i64>,
    /// Equality join clauses: `(attnum, the other relation, its attnum)`.
    join_eqs: Vec<(i64, i64, i64)>,
    /// A restriction's explicit collation (`COLLATE`): `(attnum, operator,
    /// collation)`. Without one, the column's own.
    colls: Vec<(i64, i64, i64)>,
    /// A pattern-match restriction's pattern: `(attnum, operator, text)`.
    patterns: Vec<(i64, i64, String)>,
    /// `pg_table_is_visible(oid)` of this relation's rows is a restriction.
    visible: bool,
    /// The query's ORDER BY, when every item is a column of this lone
    /// relation: `(attnum, descending)`.
    order: Vec<(i64, bool)>,
    /// This relation's columns an ORDER BY item is, in a query of any
    /// number of relations: each in the equivalence class the query's
    /// pathkeys make.
    sort_cols: Vec<i64>,
}

/// [`Model::facts`]' memo: `(session, catalog version, invalidation
/// generation)` and what was read under it.
#[derive(Default)]
struct FactMemo {
    key: (usize, u64, u64),
    rels: HashMap<(i64, String), Option<Rel>>,
    catalogs: HashMap<i64, Option<Rel>>,
    functions: HashMap<String, Vec<cf::ProcFact>>,
}

thread_local! {
    static FACTS: std::cell::RefCell<FactMemo> = std::cell::RefCell::new(FactMemo::default());
}

/// A merge-joinable join clause: its operator, and its left and right
/// columns as `(relation, attnum)`.
type MergeClause = (i64, (i64, i64), (i64, i64));

/// The walk over one statement.
pub(crate) struct Model<'a> {
    h: &'a PgHandler,
    be: &'a mut Backend,
    ct: Counter,
    superuser: bool,
    user: String,
    path_setting: String,
    /// The types of `$1`, `$2`, ... (a SQL function's body).
    params: Vec<i64>,
    /// The executor's scans of catalogs, counted again on every run.
    pub(crate) exec: Vec<Scan>,
    /// The planner inputs gathered per range-table relation.
    needs: HashMap<i64, Needs>,
    /// The last planned relation's chosen index scan returns its rows in
    /// the ORDER BY's order, so no Sort is planned.
    index_ordered: bool,
    /// Walking a stored query (a view's rule): its names and operators were
    /// resolved when it was stored, so only the planner and executor read.
    stored: bool,
    /// Aggregate calls the parser has resolved so far.
    aggs: usize,
    /// Inside a stored query's name resolution: nothing is read.
    silent: u32,
    /// Expression nesting, and the SQL functions whose bodies are being
    /// walked (`inline_function`'s `active_fns`).
    depth: u32,
    active_fns: Vec<i64>,
    /// The views whose queries are being rewritten
    /// (`fireRIRrules`' `activeRIRs`).
    active_views: Vec<i64>,
    /// Walking a PREPARE, which analyses and rewrites its query and plans
    /// nothing.
    analyze_only: bool,
    /// The relations a DDL statement changes, as they stood before it ran
    /// (the walk runs after it).
    pre: Vec<Rel>,
    /// The statement's merge-joinable join clauses, `(operator, left
    /// (rel, attnum), right (rel, attnum))`, for the planner's merge join
    /// costing once the base relations are planned.
    merge_clauses: Vec<MergeClause>,
    /// Starting without the shared or the local relation cache init file
    /// (RP-292): the relations it would hold are built, not read from it.
    cold_shared: bool,
    cold_local: bool,
    /// `criticalRelcachesBuilt` and `criticalSharedRelcachesBuilt`: until
    /// the critical indexes are built, the relation cache's catalog reads
    /// (and the caches `IndexScanOK` names) are heap scans.
    relcache_built: bool,
    shared_built: bool,
    /// The `pg_class` rows a planned scan of it returns through its
    /// restrictions, `(oid, relname, relnamespace)`, where the walk can
    /// tell them: a join above reads them (`catalog_join`).
    scan_rows: HashMap<i64, Vec<(i64, String, i64)>>,
    /// Executor scans whose index's leading column an equality join clause
    /// binds to `pg_class.oid` rather than a constant: `(position in
    /// exec, the relation, its index, the other relation)`. A nested loop
    /// runs each once per row of the outer `pg_class` scan, keyed by that
    /// row's oid (`ExecReScanIndexScan`); `param_scans` makes them so
    /// once every relation is planned.
    param_scans: Vec<(usize, Rel, Index, i64)>,
}

/// `syscache.c`'s `cacheinfo`, in its order: each system cache's catalog
/// and index, which `InitCatalogCachePhase2` opens.
const SYSCACHES: &[(i64, i64)] = &[
    (2600, 2650),
    (2601, 2651),
    (2601, 2652),
    (2602, 2654),
    (2602, 2653),
    (2603, 2655),
    (1249, 2658),
    (1249, 2659),
    (1261, 2695),
    (1261, 2694),
    (1260, 2676),
    (1260, 2677),
    (2605, 2661),
    (2616, 2686),
    (2616, 2687),
    (3456, 3164),
    (3456, 3085),
    (2607, 2668),
    (2607, 2669),
    (2606, 2667),
    (2607, 2670),
    (1262, 2672),
    (826, 827),
    (3501, 3502),
    (3501, 3503),
    (3466, 3467),
    (3466, 3468),
    (2328, 548),
    (2328, 112),
    (1417, 549),
    (1417, 113),
    (3118, 3119),
    (2610, 2679),
    (2612, 2681),
    (2612, 2682),
    (2615, 2684),
    (2615, 2685),
    (2617, 2689),
    (2617, 2688),
    (2753, 2754),
    (2753, 2755),
    (6243, 6246),
    (6243, 6247),
    (3350, 3351),
    (1255, 2691),
    (1255, 2690),
    (6104, 6111),
    (6237, 6238),
    (6237, 6239),
    (6104, 6110),
    (6106, 6112),
    (6106, 6113),
    (3541, 2228),
    (3541, 3542),
    (1259, 2663),
    (1259, 2662),
    (6000, 6001),
    (6000, 6002),
    (2618, 2693),
    (2224, 5002),
    (3429, 3433),
    (3381, 3997),
    (3381, 3380),
    (2619, 2696),
    (6100, 6115),
    (6100, 6114),
    (6102, 6117),
    (1213, 2697),
    (3576, 3574),
    (3576, 3575),
    (3603, 3609),
    (3602, 3608),
    (3602, 3712),
    (3600, 3604),
    (3600, 3605),
    (3601, 3606),
    (3601, 3607),
    (3764, 3766),
    (3764, 3767),
    (1247, 2704),
    (1247, 2703),
    (1418, 174),
    (1418, 175),
    (3079, 3080),
];

/// `RelationCacheInitializePhase3`'s critical local indexes, in its order:
/// `pg_class_oid_index`, `pg_attribute_relid_attnum_index`,
/// `pg_index_indexrelid_index`, `pg_opclass_oid_index`,
/// `pg_amproc_fam_proc_index`, `pg_rewrite_rel_rulename_index`,
/// `pg_trigger_tgrelid_tgname_index`.
const CRITICAL_LOCAL_INDEXES: &[i64] = &[2662, 2659, 2679, 2687, 2655, 2693, 2701];
/// Its critical shared indexes: `pg_database`'s two, `pg_authid`'s two,
/// `pg_auth_members_member_role_index`, `pg_shseclabel_object_index`.
const CRITICAL_SHARED_INDEXES: &[i64] = &[2671, 2672, 2676, 2677, 2695, 3593];
/// The catalogs `formrdesc` makes without reading anything: the shared
/// ones (`RelationCacheInitializePhase2`) and the local ones (`Phase3`).
const FORMRDESC_SHARED: &[i64] = &[1262, 1260, 1261, 3592, 6100];
const FORMRDESC_LOCAL: &[i64] = &[1259, 1249, 1255, 1247];
/// `OID_BTREE_OPS_OID` and `INT2_BTREE_OPS_OID`: `LookupOpclassInfo` reads
/// them by heap scans until the critical indexes are built.
const OID_BTREE_OPS: i64 = 1981;
const INT2_BTREE_OPS: i64 = 1979;

fn names_of(nodes: &[pb::Node]) -> Vec<String> {
    nodes
        .iter()
        .filter_map(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        })
        .collect()
}

/// `CoercionContext` (`primnodes.h`), in its order.
const COERCION_IMPLICIT: u8 = 0;
const COERCION_ASSIGNMENT: u8 = 1;
const COERCION_EXPLICIT: u8 = 2;

fn node(n: &Option<Box<pb::Node>>) -> Option<&N> {
    n.as_ref().and_then(|b| b.node.as_ref())
}

/// The expression under a `COLLATE`.
fn uncollate(n: &Option<Box<pb::Node>>) -> &Option<Box<pb::Node>> {
    match node(n) {
        Some(N::CollateClause(c)) => &c.arg,
        _ => n,
    }
}

impl<'a> Model<'a> {
    pub(crate) fn new(h: &'a PgHandler, be: &'a mut Backend, ct: Counter) -> Self {
        let user = h.cr_current_user();
        let superuser = h.cr_is_superuser(&user);
        let path_setting = h.cr_search_path_setting();
        Model {
            h,
            be,
            ct,
            superuser,
            user,
            path_setting,
            params: Vec::new(),
            exec: Vec::new(),
            needs: HashMap::new(),
            index_ordered: false,
            stored: false,
            aggs: 0,
            silent: 0,
            depth: 0,
            active_fns: Vec::new(),
            active_views: Vec::new(),
            analyze_only: false,
            pre: Vec::new(),
            merge_clauses: Vec::new(),
            cold_shared: false,
            cold_local: false,
            relcache_built: true,
            shared_built: true,
            scan_rows: HashMap::new(),
            param_scans: Vec::new(),
        }
    }

    /// Run a parser step: in a stored query, without reading anything.
    fn parser<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        if !self.stored {
            return f(self);
        }
        self.silent += 1;
        let r = f(self);
        self.silent -= 1;
        r
    }

    // ------------------------------------------------------------- facts

    /// The facts this walk reads, kept per session for as long as no
    /// catalog changed and no invalidation reached it: a statement walked
    /// for the first time asks for the same relations and functions as the
    /// last, and reading them from the catalogs each time cost more than
    /// the statement.
    fn facts<R>(&mut self, f: impl FnOnce(&mut FactMemo) -> R) -> R {
        let key = (
            self.h as *const PgHandler as usize,
            crate::catalog_cache()
                .version
                .load(std::sync::atomic::Ordering::SeqCst),
            self.be.generation(),
        );
        FACTS.with(|m| {
            let mut m = m.borrow_mut();
            if m.key != key {
                *m = FactMemo {
                    key,
                    ..FactMemo::default()
                };
            }
            f(&mut m)
        })
    }

    fn rel_in(&mut self, nsp: i64, name: &str) -> Option<Rel> {
        let k = (nsp, name.to_string());
        if let Some(r) = self.facts(|m| m.rels.get(&k).cloned()) {
            return r;
        }
        let r = self.h.cr_relation_in(nsp, name);
        self.facts(|m| m.rels.insert(k, r.clone()));
        r
    }

    /// The relation `oid`: one of PostgreSQL's own, or a user's.
    fn rel_by_oid(&mut self, oid: i64) -> Option<Rel> {
        if oid < FIRST_NORMAL_OBJECT_ID {
            return self.catalog_rel(oid);
        }
        let (names, _) = self.h.relation_names_of_oid(oid)?;
        names.into_iter().find_map(|key| {
            let (nsp, name) = match key.split_once('.') {
                None => (PUBLIC, key.as_str()),
                Some((schema, name)) => (self.h.cr_namespace_oid(schema)?, name),
            };
            self.rel_in(nsp, name).filter(|r| r.oid == oid)
        })
    }

    fn catalog_rel(&mut self, oid: i64) -> Option<Rel> {
        if let Some(r) = self.facts(|m| m.catalogs.get(&oid).cloned()) {
            return r;
        }
        let r = self.h.cr_catalog(oid);
        self.facts(|m| m.catalogs.insert(oid, r.clone()));
        r
    }

    fn functions_named(&mut self, name: &str) -> Vec<cf::ProcFact> {
        if let Some(r) = self.facts(|m| m.functions.get(name).cloned()) {
            return r;
        }
        let r = self.h.cr_functions_named(name);
        self.facts(|m| m.functions.insert(name.to_string(), r.clone()));
        r
    }

    // ------------------------------------------------------------- caches

    fn search(&mut self, cache: Cache, key: Key, found: impl FnOnce(&PgHandler) -> bool) {
        if self.silent > 0 || self.be.cached(cache, &key) {
            return;
        }
        let n = i64::from(found(self.h));
        self.be.search(&self.ct, cache, key, n);
    }

    fn type_oid(&mut self, t: i64) {
        if t <= 0 {
            return;
        }
        self.search(Cache::TypeOid, vec![K::O(t)], |_| true);
    }

    /// A type the parser looks up (a coercion's target, a node's type for
    /// its collation): a stored query's were looked up when it was stored.
    fn ptype(&mut self, t: i64) {
        if !self.stored {
            self.type_oid(t);
        }
    }

    fn proc_oid(&mut self, p: i64) {
        if p <= 0 {
            return;
        }
        self.search(Cache::ProcOid, vec![K::O(p)], |_| true);
    }

    fn oper_oid(&mut self, o: i64) {
        if o <= 0 {
            return;
        }
        self.search(Cache::OperOid, vec![K::O(o)], |_| true);
    }

    // ---------------------------------------------------------- backend start

    /// `InitPostgres`: with the relation cache init files in place, or,
    /// when `cold` says one is missing (`(shared, local)`), building every
    /// relation it would hold and writing it (RP-292).
    pub(crate) fn backend_start(
        &mut self,
        db_oid: i64,
        db_name: &str,
        role_oid: i64,
        cold: (bool, bool),
    ) {
        let (shared, local) = cold;
        self.cold_shared = shared;
        self.cold_local = local;
        // `RelationCacheInitializePhase2`: no shared init file, so
        // `formrdesc`'s descriptors, and no critical shared index yet.
        if shared {
            for &rel in FORMRDESC_SHARED {
                self.be.build_relation(rel);
            }
            self.shared_built = false;
        }
        // `InitializeSessionUserId`: AUTHNAME, then AUTHOID.
        let user = self.user.clone();
        self.start_search(Cache::AuthName, vec![K::N(user)]);
        self.start_search(Cache::AuthOid, vec![K::O(role_oid)]);
        // `GetDatabaseTuple`: a direct scan by name, uncached; a heap scan
        // until the critical shared indexes are built.
        if self.shared_built {
            self.ct.index(2671, vec![K::N(db_name.to_string())], 1);
        } else {
            self.ct.seq(1262, 1);
        }
        // `GetDatabaseTupleByOid`, rechecking after the lock: uncached.
        if self.shared_built {
            self.ct.index(2672, vec![K::O(db_oid)], 1);
        } else {
            self.ct.seq(1262, 1);
        }
        self.relcache_phase3();
        // `CheckMyDatabase`: DATABASEOID.
        self.search(Cache::DatabaseOid, vec![K::O(db_oid)], |_| true);
        // `process_settings`: four scans of pg_db_role_setting's index,
        // each through the relation's descriptor, which no init file holds.
        self.open_catalog(2964);
        self.open_catalog_index(2965);
        let rows = self.h.cr_role_settings(db_oid, role_oid);
        // `ApplySetting`'s four keys, in `process_settings`' order.
        let keys = [(db_oid, role_oid), (0, role_oid), (db_oid, 0), (0, 0)];
        for ((d, r), n) in keys.into_iter().zip(rows) {
            self.ct.index(2965, vec![K::O(d), K::O(r)], n);
        }
        self.cold_shared = false;
        self.cold_local = false;
        self.be.started = true;
    }

    /// `RelationCacheInitializePhase3` without an init file: `formrdesc`'s
    /// local catalogs, the critical indexes built by heap scans, the
    /// critical shared ones, every `formrdesc`'d catalog's own `pg_class`
    /// row, then `InitCatalogCachePhase2`'s open of every system cache's
    /// catalog and index -- the relations the init files then hold.
    fn relcache_phase3(&mut self) {
        let (shared, local) = (self.cold_shared, self.cold_local);
        if local {
            for &rel in FORMRDESC_LOCAL {
                self.be.build_relation(rel);
            }
            self.relcache_built = false;
            for &ix in CRITICAL_LOCAL_INDEXES {
                self.build_desc(ix);
            }
            self.relcache_built = true;
        }
        if shared {
            for &ix in CRITICAL_SHARED_INDEXES {
                self.build_desc(ix);
            }
            self.shared_built = true;
        }
        // A `formrdesc`'d descriptor has no owner: its row by RELOID.
        let fixups = if shared { FORMRDESC_SHARED } else { &[] };
        let local_fixups = if local { FORMRDESC_LOCAL } else { &[] };
        for &rel in fixups.iter().chain(local_fixups) {
            self.start_search(Cache::RelOid, vec![K::O(rel)]);
        }
        if !(shared || local) {
            return;
        }
        for &(rel, ix) in SYSCACHES {
            // `CatalogCacheInitializeCache`, and the index unless it is
            // pg_am's (`touch_index` is false for AMOID and AMNAME).
            self.build_desc(rel);
            if rel != 2601 {
                self.build_desc(ix);
            }
        }
    }

    /// Whether a catalog's descriptor comes from an init file this
    /// backend found.
    fn held_by_init_file(&self, c: &cf::CatalogRel) -> bool {
        c.in_init_file
            && !(if c.shared {
                self.cold_shared
            } else {
                self.cold_local
            })
    }

    /// `RelationBuildDesc` of a catalog or catalog index while the init
    /// files are built: its `pg_class` row (`ScanPgRelation`), its
    /// attributes (`RelationBuildTupleDesc`), and an index's access info.
    fn build_desc(&mut self, oid: i64) {
        let b = builtin();
        let Some(c) = b.relations.get(&oid) else {
            return;
        };
        if self.held_by_init_file(c) || !self.be.build_relation(oid) {
            return;
        }
        if self.relcache_built {
            self.ct.index_key(2662, &vec![K::O(oid)], 1);
            self.ct.index_key(2659, &vec![K::O(oid)], c.natts);
        } else {
            self.ct.seq(RELATION_RELATION, 1);
            self.ct.seq(ATTRIBUTE_RELATION, c.natts);
        }
        if c.kind != 'i' {
            return;
        }
        let Some(ix) = catalog_index(oid) else {
            return;
        };
        // `RelationInitIndexAccessInfo`.
        self.start_search(Cache::IndexRelid, vec![K::O(oid)]);
        self.start_search(Cache::AmOid, vec![K::O(ix.am)]);
        for class in &ix.classes {
            self.start_opclass_info(*class);
        }
        // `RelationGetIndexAttOptions`: once the critical indexes are
        // built, and never for pg_attribute's own.
        if self.relcache_built && oid != 2659 {
            for att in 1..=ix.natts {
                self.start_search(Cache::AttNum, vec![K::O(oid), K::O(att)]);
            }
        }
    }

    /// A system cache search while the init files are built: the cache's
    /// catalog opened on its first use (`CatalogCacheInitializeCache`),
    /// and a miss read by a heap scan where `IndexScanOK` says so.
    fn start_search(&mut self, cache: Cache, key: Key) {
        let (catalog, index) = cache.relations();
        self.build_desc(catalog);
        let heap = match cache {
            Cache::IndexRelid => !self.relcache_built,
            Cache::AuthName | Cache::AuthOid | Cache::DatabaseOid => !self.shared_built,
            _ => false,
        };
        if self.be.cached(cache, &key) {
            return;
        }
        if heap {
            self.be.search_heap(&self.ct, cache, key, 1);
        } else {
            if cache != Cache::AmOid {
                self.build_desc(index);
            }
            self.be.search(&self.ct, cache, key, 1);
        }
    }

    /// `LookupOpclassInfo` while the init files are built: heap scans for
    /// `oid_ops` and `int2_ops` until the critical indexes are built.
    fn start_opclass_info(&mut self, class: i64) {
        if !self.be.opclasses.insert(class) {
            return;
        }
        let index_ok = self.relcache_built || (class != OID_BTREE_OPS && class != INT2_BTREE_OPS);
        self.build_desc(2616);
        if index_ok {
            self.build_desc(2687);
            self.ct.index(2687, vec![K::O(class)], 1);
        } else {
            self.ct.seq(2616, 1);
        }
        let Some(o) = builtin().opclasses.get(&class).cloned() else {
            return;
        };
        let procs = builtin()
            .amproc_count
            .get(&(o.family, o.intype, o.intype))
            .copied()
            .unwrap_or(0);
        self.build_desc(2603);
        if index_ok {
            self.build_desc(2655);
            let key = vec![K::O(o.family), K::O(o.intype), K::O(o.intype)];
            self.ct.index(2655, key, procs);
        } else {
            self.ct.seq(2603, procs);
        }
    }

    // ------------------------------------------------------------ namespace.c

    /// `recomputeNamespacePath`: the path's schemas looked up by name, once
    /// per path setting and role.
    fn ensure_path(&mut self) {
        let key = format!("{}\u{1f}{}", self.path_setting, self.user);
        if self.be.search_path.as_deref() == Some(key.as_str()) {
            return;
        }
        for elem in self.path_elements() {
            let name = if elem == "$user" {
                self.user.clone()
            } else {
                elem
            };
            let oid = self.h.cr_namespace_oid(&name);
            self.search(Cache::NamespaceName, vec![K::N(name.clone())], |_| {
                oid.is_some()
            });
            if let (Some(oid), false) = (oid, self.superuser) {
                // `pg_namespace_aclcheck` for USAGE.
                self.search(Cache::NamespaceOid, vec![K::O(oid)], |_| true);
            }
        }
        self.be.search_path = Some(key);
    }

    fn path_elements(&self) -> Vec<String> {
        self.path_setting
            .split(',')
            .map(|p| {
                let p = p.trim();
                if p.len() >= 2 && p.starts_with('"') && p.ends_with('"') {
                    p[1..p.len() - 1].replace("\"\"", "\"")
                } else {
                    p.to_ascii_lowercase()
                }
            })
            .filter(|p| !p.is_empty())
            .collect()
    }

    /// `activeSearchPath`: pg_catalog first unless the path places it, then
    /// the path's schemas that exist.
    fn active_path(&mut self) -> Vec<i64> {
        self.ensure_path();
        let mut out = Vec::new();
        let elems = self.path_elements();
        if !elems.iter().any(|e| e == "pg_catalog") {
            out.push(PG_CATALOG);
        }
        for e in elems {
            let name = if e == "$user" { self.user.clone() } else { e };
            if let Some(o) = self.h.cr_namespace_oid(&name) {
                if !out.contains(&o) {
                    out.push(o);
                }
            }
        }
        out
    }

    /// `LookupExplicitNamespace`.
    fn explicit_namespace(&mut self, name: &str) -> Option<i64> {
        let oid = self.h.cr_namespace_oid(name);
        self.search(Cache::NamespaceName, vec![K::N(name.to_string())], |_| {
            oid.is_some()
        });
        if let (Some(o), false) = (oid, self.superuser) {
            self.search(Cache::NamespaceOid, vec![K::O(o)], |_| true);
        }
        oid
    }

    /// `get_collation_oid`: in the named schema or along the path, each
    /// schema's `lookup_collation` -- the database encoding's row, then the
    /// row for any encoding.
    fn lookup_collation(&mut self, names: &[String]) -> Option<i64> {
        let (spaces, name) = match names {
            [n] => (self.active_path(), n.clone()),
            [s, n] => (vec![self.explicit_namespace(s)?], n.clone()),
            _ => return None,
        };
        for nsp in spaces {
            for enc in [DATABASE_ENCODING, -1] {
                let found = self.h.cr_collation(&name, enc, nsp);
                let key = vec![K::N(name.clone()), K::O(enc), K::O(nsp)];
                self.search(Cache::CollNameEncNsp, key, |_| found.is_some());
                if found.is_some() {
                    return found;
                }
            }
        }
        None
    }

    /// The collation a `COLLATE` names, read without counting: the walk of
    /// the clause counted its lookups.
    fn collation_oid(&self, names: &[String]) -> Option<i64> {
        let (spaces, name) = match names {
            [n] => {
                let mut v = Vec::new();
                let elems = self.path_elements();
                if !elems.iter().any(|e| e == "pg_catalog") {
                    v.push(PG_CATALOG);
                }
                for e in elems {
                    let n = if e == "$user" { self.user.clone() } else { e };
                    if let Some(o) = self.h.cr_namespace_oid(&n) {
                        v.push(o);
                    }
                }
                (v, n)
            }
            [s, n] => (vec![self.h.cr_namespace_oid(s)?], n),
            _ => return None,
        };
        spaces.into_iter().find_map(|nsp| {
            self.h
                .cr_collation(name, DATABASE_ENCODING, nsp)
                .or_else(|| self.h.cr_collation(name, -1, nsp))
        })
    }

    /// `RangeVarGetRelidExtended`: the relation along the path (or in its
    /// schema), then its descriptor.
    fn range_var(&mut self, rv: &pb::RangeVar) -> Option<Rel> {
        let name = rv.relname.clone();
        if self.stored {
            // A stored query names its relations by oid.
            let spaces = if rv.schemaname.is_empty() {
                let mut v = vec![PG_CATALOG];
                for e in self.path_elements() {
                    let n = if e == "$user" { self.user.clone() } else { e };
                    if let Some(o) = self.h.cr_namespace_oid(&n) {
                        v.push(o);
                    }
                }
                v
            } else {
                vec![self.h.cr_namespace_oid(&rv.schemaname)?]
            };
            let rel = spaces.into_iter().find_map(|nsp| self.rel_in(nsp, &name))?;
            self.open_relation(&rel);
            return Some(rel);
        }
        let spaces = if rv.schemaname.is_empty() {
            self.active_path()
        } else {
            vec![self.explicit_namespace(&rv.schemaname)?]
        };
        for nsp in spaces {
            let rel = self.rel_in(nsp, &name);
            let key = vec![K::N(name.clone()), K::O(nsp)];
            self.search(Cache::RelNameNsp, key, |_| rel.is_some());
            if let Some(rel) = rel {
                self.open_relation(&rel);
                return Some(rel);
            }
        }
        None
    }

    // ------------------------------------------------------------ relcache.c

    /// `RelationIdGetRelation`: build the descriptor once.
    fn open_relation(&mut self, rel: &Rel) {
        if rel.in_init_file || !self.be.build_relation(rel.oid) {
            return;
        }
        // `ScanPgRelation`: a direct scan of pg_class_oid_index.
        self.ct.index_key(2662, &vec![K::O(rel.oid)], 1);
        if rel.kind == 'i' {
            return;
        }
        // `RelationInitTableAccessMethod`: a user table's access method.
        if !rel.catalog && matches!(rel.kind, 'r' | 'm' | 't') {
            self.search(Cache::AmOid, vec![K::O(HEAP_AM)], |_| true);
        }
        // `RelationBuildTupleDesc`: every attribute numbered above zero.
        self.ct
            .index_key_above(2659, &vec![K::O(rel.oid)], 0, rel.natts);
        if rel.defaults > 0 {
            // `AttrDefaultFetch`.
            self.open_catalog(2604);
            self.open_catalog_index(2656);
            self.ct.index(2656, vec![K::O(rel.oid)], rel.defaults);
        }
        if rel.checks > 0 {
            // `CheckConstraintFetch`.
            self.open_catalog_index(2665);
            self.ct.index(2665, vec![K::O(rel.oid)], rel.checks);
        }
        if rel.kind == 'v' {
            self.build_rule_lock(rel);
        }
    }

    /// A catalog's descriptor, built on its first open when no init file
    /// holds it.
    fn open_catalog(&mut self, oid: i64) {
        if let Some(rel) = self.catalog_rel(oid) {
            self.open_relation(&rel);
        }
    }

    fn open_catalog_index(&mut self, oid: i64) {
        if let Some(ix) = catalog_index(oid) {
            self.open_index(&ix);
        }
    }

    /// An index's descriptor: its `pg_class` and attribute rows, its
    /// `pg_index` row, access method and operator classes, and each
    /// column's attribute options (`RelationGetIndexAttOptions`).
    fn open_index(&mut self, ix: &Index) {
        if ix.in_init_file || !self.be.build_relation(ix.oid) {
            return;
        }
        self.ct.index_key(2662, &vec![K::O(ix.oid)], 1);
        self.ct
            .index_key_above(2659, &vec![K::O(ix.oid)], 0, ix.natts);
        self.search(Cache::IndexRelid, vec![K::O(ix.oid)], |_| true);
        self.search(Cache::AmOid, vec![K::O(ix.am)], |_| true);
        for class in &ix.classes {
            self.opclass_info(*class, ix.am);
        }
        for att in 1..=ix.natts {
            self.search(Cache::AttNum, vec![K::O(ix.oid), K::O(att)], |_| true);
        }
    }

    /// `LookupOpclassInfo`: the class's row and its support procedures,
    /// once per backend.
    fn opclass_info(&mut self, class: i64, am: i64) {
        if !self.be.opclasses.insert(class) {
            return;
        }
        self.ct.index(2687, vec![K::O(class)], 1);
        let b = builtin();
        let opclass = self.h.cr_opclass(class);
        // `LookupOpclassInfo` scans the family's procedures for the class's
        // input type on both sides.
        let key = opclass.as_ref().map_or_else(Vec::new, |o| {
            vec![K::O(o.family), K::O(o.intype), K::O(o.intype)]
        });
        let procs = opclass.map_or(0, |o| {
            if am == BTREE_AM || am != 0 {
                b.amproc_count
                    .get(&(o.family, o.intype, o.intype))
                    .copied()
                    .unwrap_or(0)
            } else {
                0
            }
        });
        self.ct.index(2655, key, procs);
    }

    /// `RelationGetIndexList`: read once per descriptor.
    fn index_list(&mut self, rel: &Rel) {
        if self.be.load_index_list(rel.oid) {
            self.open_catalog_index(2678);
            self.ct
                .index(2678, vec![K::O(rel.oid)], rel.indexes.len() as i64);
        }
    }

    /// `RelationGetStatExtList`.
    fn statext_list(&mut self, rel: &Rel) {
        if self.be.load_statext_list(rel.oid) {
            self.open_catalog_index(3379);
            self.ct
                .index(3379, vec![K::O(rel.oid)], self.h.cr_statext_count(rel.oid));
        }
    }

    // -------------------------------------------------------------- planner

    /// `get_relation_info` and the base relation's size and costs.
    fn plan_rel(&mut self, rel: &Rel) {
        if rel.kind == 'v' {
            return;
        }
        // A relation without `relhasindex` has no index list to read.
        if !rel.indexes.is_empty() {
            self.index_list(rel);
        }
        for ix in &rel.indexes {
            self.open_index(ix);
            // For a B-tree, its height while it is open: a catalog index's
            // pages are modelled (RP-291); an oid below 16384 is initdb's.
            if ix.am == BTREE_AM && ix.oid < 16384 {
                self.ct.tree_height(ix.oid);
            }
        }
        self.statext_list(rel);
        let mut needs = self.needs.get(&rel.oid).cloned().unwrap_or_default();
        if matches!(rel.kind, 'r' | 'm' | 't') {
            // `table_block_relation_estimate_size`: a table never measured
            // has its density from every column's width.
            if !rel.measured {
                for (att, _, typ) in rel.columns.clone() {
                    self.att_width(rel, att, typ);
                }
            }
            // `get_tablespace_page_costs`, once per tablespace.
            let spc = if rel.tablespace == 0 {
                DEFAULT_TABLESPACE
            } else {
                rel.tablespace
            };
            if self.be.tablespaces.insert(spc) {
                self.search(Cache::TableSpaceOid, vec![K::O(spc)], |_| true);
            }
        }
        // A pattern whose fixed prefix is the whole of it (`^(name)$`, a
        // LIKE without wildcards) matches as its equality operator does:
        // `(attnum, operator, the string, the equality)`.
        let mut exact: Vec<(i64, i64, String, i64)> = Vec::new();
        for (att, opr, text) in needs.patterns.clone() {
            let Some(op) = pattern_operator(opr) else {
                continue;
            };
            let left = self.h.cr_operator(opr).map_or(0, |o| o.left);
            if let (Prefix::Exact(p), Some(eq)) = (fixed_prefix(op, &text), pattern_equality(left))
            {
                if eq != 1955 {
                    needs.eq_consts.push((att, Bson::String(p.clone())));
                }
                exact.push((att, opr, p, eq));
            }
        }
        // The restrictions: `clause_selectivity` reads each column's
        // statistics; an equality is checked for merge joins.
        for (att, opr, _) in &needs.quals {
            self.statistic(rel, *att);
            self.mergejoinable(*opr);
        }
        // `patternsel_common` estimates an exact match as `var_eq_const`
        // with the equality, whose function it looks up when the column has
        // statistics and no unique index of its own.
        for (att, _, _, eq) in &exact {
            let unique = rel
                .indexes
                .iter()
                .any(|ix| ix.unique && ix.keys.as_slice() == [*att]);
            if rel.stats.contains(att) && !unique {
                self.oper_oid(*eq);
            }
        }
        for (att, elem) in &needs.saops {
            // `scalararraysel`: is it the type's equality?
            self.statistic(rel, *att);
            self.type_cache(*elem, TC_EQ);
        }
        for att in &needs.joins {
            self.statistic(rel, *att);
        }
        // `set_rel_width`: the target's columns.
        for att in &needs.target {
            if let Some((_, _, typ)) = rel.columns.iter().find(|c| c.0 == *att).cloned() {
                self.att_width(rel, *att, typ);
            }
        }
        // Index paths: an index whose leading column a restriction matches
        // is costed (`btcostestimate` reads the correlation through the
        // ordering operator when the column has statistics); an index
        // holding every column read gives an index-only scan. `used` holds
        // the scan's index and the operators of its conditions.
        let mut used: Option<(Index, bool, Vec<IndexCond>)> = None;
        let mut best = (0usize, 0usize);
        for ix in &rel.indexes {
            let Some(lead) = ix.keys.first().copied() else {
                continue;
            };
            // `match_restriction_clauses_to_index`: every column of the
            // index, each restriction on it.
            let mut ops = Vec::new();
            let mut matched_cols: Vec<i64> = Vec::new();
            for (pos, col) in ix.keys.clone().into_iter().enumerate() {
                let class = ix.classes.get(pos).copied().unwrap_or(0);
                let family = self.h.cr_opclass(class).map_or(0, |o| o.family);
                let col_type = rel.columns.iter().find(|c| c.0 == col).map_or(0, |c| c.2);
                let index_coll = type_collation(self.h.cr_base_type(col_type));
                for (a, opr, konst) in needs.quals.clone() {
                    if a != col {
                        continue;
                    }
                    let expr_coll = needs
                        .colls
                        .iter()
                        .find(|(x, o, _)| *x == a && *o == opr)
                        .map_or(index_coll, |c| c.2);
                    // `match_opclause_to_indexcol`: with the index's collation
                    // (`IndexCollMatchesExprColl`), `op_in_opfamily`, an
                    // AMOPOPID search for the operator's membership in the
                    // column's family.
                    if index_coll == 0 || index_coll == expr_coll {
                        let member = self.op_in_family(opr, class);
                        self.search(
                            Cache::AmopOpid,
                            vec![K::O(opr), K::N("s".to_string()), K::O(family)],
                            |_| member,
                        );
                        if member {
                            ops.push((opr, expr_coll, opr));
                            matched_cols.push(col);
                            continue;
                        }
                    }
                    // Otherwise `get_index_clause_from_support`: a pattern
                    // operator's `match_pattern_prefix` asks whether the
                    // collation is deterministic, then makes an exact match
                    // the family's equality.
                    if !konst || pattern_operator(opr).is_none() {
                        continue;
                    }
                    if expr_coll != 0 {
                        self.search(Cache::CollOid, vec![K::O(expr_coll)], |_| true);
                    }
                    if let Some(eq) = exact.iter().find(|e| e.0 == a && e.1 == opr).map(|e| e.3) {
                        let member = self.op_in_family(eq, class);
                        self.search(
                            Cache::AmopOpid,
                            vec![K::O(eq), K::N("s".to_string()), K::O(family)],
                            |_| member,
                        );
                        if member {
                            // `btcostestimate`'s selectivity of the derived
                            // condition: its estimator (`get_oprrest`). The
                            // condition takes the index's collation.
                            self.oper_oid(eq);
                            ops.push((eq, index_coll, opr));
                            matched_cols.push(col);
                        }
                    }
                }
            }
            let matches = !ops.is_empty();
            // `build_index_paths` also costs a B-tree no clause matches when
            // it can return every column the query reads
            // (`check_index_only`): a `count(*)` reads none.
            let covering = needs.all.iter().all(|a| ix.keys.contains(a));
            if !matches && !(covering && ix.am == BTREE_AM) {
                continue;
            }
            if ix.am == BTREE_AM {
                // `btcostestimate`: the leading column's statistics, for
                // the correlation.
                self.statistic(rel, lead);
            }
            if rel.stats.contains(&lead) {
                if let Some(o) = ix.classes.first().and_then(|c| self.h.cr_opclass(*c)) {
                    let key = vec![K::O(o.family), K::O(o.intype), K::O(o.intype), K::O(1)];
                    let found = builtin()
                        .amop_strategy
                        .contains_key(&(o.family, o.intype, o.intype, 1));
                    self.search(Cache::AmopStrategy, key, |_| found);
                }
            }
            if !matches {
                continue;
            }
            // The cheapest path: here, the one whose conditions bind the
            // most leading columns by equality, then the most columns.
            let score = (
                ix.keys
                    .iter()
                    .take_while(|k| needs.eq_consts.iter().any(|(a, _)| a == *k))
                    .count(),
                ix.keys.iter().filter(|k| matched_cols.contains(k)).count(),
            );
            if used.is_none() || score > best {
                best = score;
                used = Some((ix.clone(), covering, ops));
            }
        }
        // `build_index_pathkeys`, with query pathkeys: each B-tree key's
        // equality operator in its family (`make_pathkey_from_sortinfo`),
        // going on while the column has an equivalence class.
        let fixed = |a: &i64| needs.eq_consts.iter().any(|(x, _)| x == a);
        // `has_useful_pathkeys`: an ORDER BY key an equality makes constant
        // is redundant, so a query ordered only by those has none.
        let want: Vec<(i64, bool)> = needs
            .order
            .iter()
            .filter(|(a, _)| !fixed(a))
            .copied()
            .collect();
        if !needs.order.is_empty() && want.is_empty() {
            self.index_ordered = true;
        }
        // `has_useful_pathkeys`: the query's pathkeys, or a join clause in
        // an equivalence class (`has_eclass_joins`), which merge joins
        // above could use (`pathkeys_useful_for_merging`).
        if !want.is_empty() || !needs.joins.is_empty() {
            for ix in rel.indexes.iter().filter(|i| i.am == BTREE_AM) {
                for (pos, col) in ix.keys.iter().enumerate() {
                    let Some(o) = ix.classes.get(pos).and_then(|c| self.h.cr_opclass(*c)) else {
                        break;
                    };
                    let key = vec![K::O(o.family), K::O(o.intype), K::O(o.intype), K::O(3)];
                    let found = builtin()
                        .amop_strategy
                        .contains_key(&(o.family, o.intype, o.intype, 3));
                    self.search(Cache::AmopStrategy, key, |_| found);
                    let has_class = fixed(col)
                        || needs.order.iter().any(|(a, _)| a == col)
                        || needs.sort_cols.contains(col)
                        || needs.joins.contains(col);
                    if !has_class {
                        break;
                    }
                }
            }
        }
        if !want.is_empty() {
            // `pathkeys_contained_in`: the query's pathkeys, less those an
            // equality makes constant, lead the chosen index's, all in one
            // direction (a backward scan for descending).
            if let Some((ix, _, _)) = &used {
                let gives: Vec<i64> = ix.keys.iter().filter(|k| !fixed(k)).copied().collect();
                let one_way = want.windows(2).all(|w| w[0].1 == w[1].1);
                self.index_ordered = ix.am == BTREE_AM
                    && one_way
                    && want.len() <= gives.len()
                    && want.iter().zip(&gives).all(|((a, _), k)| a == k);
            }
        }
        // `_bt_first`: a scan key whose operator compares the column with
        // another type finds the family's cross-type comparison proc
        // (AMPROCNUM); the same type's is in the index's descriptor.
        if let Some((ix, _, ops)) = &used {
            if ix.am == BTREE_AM {
                if let Some(o) = ix.classes.first().and_then(|c| self.h.cr_opclass(*c)) {
                    for (opr, _, _) in ops.clone() {
                        let right = self.h.cr_operator(opr).map_or(o.intype, |f| f.right);
                        if right != o.intype {
                            self.opfamily_proc(o.family, o.intype, right, 1);
                        }
                    }
                }
            }
        }
        // `create_indexscan_plan`: a restriction the index conditions do
        // not enforce exactly (a pattern's condition is lossy) stays a
        // filter unless `predicate_implied_by` proves it from them;
        // `operator_predicate_proof`, for the same column against a
        // constant on each side under one collation, asks
        // `lookup_proof_cache` for the operators' B-tree meanings.
        if let Some((ix, _, ops)) = used.clone() {
            let lead = ix.keys.first().copied().unwrap_or(0);
            for (a, opr, konst) in needs.quals.clone() {
                if a != lead || !konst || ops.iter().any(|(o, _, src)| *o == opr && *src == opr) {
                    continue;
                }
                let typ = rel.columns.iter().find(|c| c.0 == a).map_or(0, |c| c.2);
                let coll = needs
                    .colls
                    .iter()
                    .find(|(x, o, _)| *x == a && *o == opr)
                    .map_or_else(|| type_collation(self.h.cr_base_type(typ)), |c| c.2);
                for (clause_op, clause_coll, _) in &ops {
                    if *clause_coll == coll && self.op_btree_interpretation(*clause_op) {
                        self.op_btree_interpretation(opr);
                    }
                }
            }
        }
        // `pg_table_is_visible` on each row the scan's other quals pass
        // (`order_qual_clauses` puts the function, cost 10, after them):
        // the row by oid, then `RelationIsVisible`'s search for its name
        // in each schema before its own on the path. Walked only when
        // every other qual is an equality the rows can be matched to.
        // The rows the scan returns are kept for a join above
        // (`scan_rows`) when every qual is such an equality.
        if rel.oid == RELATION_RELATION
            && needs.saops.is_empty()
            && (needs.visible || !needs.joins.is_empty())
        {
            let evaluable = needs.quals.iter().all(|(a, o, _)| {
                needs.eq_consts.iter().any(|(x, _)| x == a)
                    && (self.h.cr_operator(*o).is_some_and(|f| f.name == "=")
                        || exact.iter().any(|e| e.0 == *a && e.1 == *o))
            });
            if evaluable {
                let ix = used.as_ref().map(|u| u.0.clone());
                let rows = self.h.cr_class_rows(rel, ix.as_ref(), &needs.eq_consts);
                let mut returned = Vec::new();
                if needs.visible {
                    let path = self.active_path();
                    let by_name = catalog_index(2663);
                    for (oid, name, nsp) in rows {
                        self.search(Cache::RelOid, vec![K::O(oid)], |_| true);
                        if nsp != PG_CATALOG && !path.contains(&nsp) {
                            continue;
                        }
                        let mut visible = false;
                        for p in &path {
                            if *p == nsp {
                                visible = true;
                                break;
                            }
                            let eq = [(2, Bson::String(name.clone())), (3, Bson::Int64(*p))];
                            let other =
                                !self.h.cr_class_rows(rel, by_name.as_ref(), &eq).is_empty();
                            let key = vec![K::N(name.clone()), K::O(*p)];
                            self.search(Cache::RelNameNsp, key, |_| other);
                            if other {
                                break;
                            }
                        }
                        if visible {
                            returned.push((oid, name, nsp));
                        }
                    }
                } else {
                    returned = rows;
                }
                self.scan_rows.insert(rel.oid, returned);
            }
        }
        // The executor's index-only scan builds its tuple from the index's
        // columns' types.
        if let Some((ix, true, _)) = &used {
            for k in ix.keys.clone() {
                if let Some((_, _, t)) = rel.columns.iter().find(|c| c.0 == k).cloned() {
                    self.type_oid(t);
                }
            }
        }
        // A catalog read directly is scanned by the executor.
        if rel.catalog && matches!(rel.kind, 'r') {
            let scan = match &used {
                Some((ix, covering, _)) => {
                    let n =
                        self.h
                            .cr_catalog_matches(rel, ix, &needs.eq_consts, &needs.range_consts);
                    // The equalities on the index's leading columns are the
                    // scan's key.
                    let key: Vec<K> = ix
                        .keys
                        .iter()
                        .map_while(|k| {
                            needs
                                .eq_consts
                                .iter()
                                .find(|(a, _)| a == k)
                                .map(|(_, v)| match v {
                                    Bson::String(s) => K::N(s.clone()),
                                    v => K::O(crate::bson_i64(v).unwrap_or_default()),
                                })
                        })
                        .collect();
                    // No constant for the leading column, but an equality
                    // join to `pg_class.oid`: a parameterized scan, keyed by
                    // each outer row (`param_scans`).
                    if key.is_empty() && !*covering {
                        if let Some((_, other, _)) = ix.keys.first().and_then(|lead| {
                            needs.join_eqs.iter().find(|(a, o, oa)| {
                                a == lead && *o == RELATION_RELATION && *oa == 1 && *o != rel.oid
                            })
                        }) {
                            self.param_scans.push((
                                self.exec.len(),
                                rel.clone(),
                                ix.clone(),
                                *other,
                            ));
                        }
                    }
                    if *covering {
                        Scan::IndexOnly(ix.oid, key, n)
                    } else {
                        Scan::Index(ix.oid, key, n)
                    }
                }
                None => Scan::Seq(rel.oid, self.h.cr_catalog_rows(rel)),
            };
            self.exec.push(scan);
        }
    }

    /// `get_attavgwidth`, then `get_typavgwidth` when no statistics give
    /// the width.
    fn att_width(&mut self, rel: &Rel, att: i64, typ: i64) {
        self.statistic(rel, att);
        if !rel.stats.contains(&att) {
            self.type_oid(typ);
        }
    }

    fn statistic(&mut self, rel: &Rel, att: i64) {
        let has = rel.stats.contains(&att);
        self.search(
            Cache::StatRelAttInh,
            vec![K::O(rel.oid), K::O(att), K::O(0)],
            |_| has,
        );
    }

    /// `check_mergejoinable`: an operator that can merge is looked up in
    /// every operator family it belongs to.
    fn mergejoinable(&mut self, opr: i64) {
        let Some(o) = self.h.cr_operator(opr) else {
            return;
        };
        if !o.canmerge {
            return;
        }
        self.amop_list(opr);
    }

    /// `SearchSysCacheList1(AMOPOPID, opr)`: the operator's every operator
    /// family membership (`get_mergejoin_opfamilies`,
    /// `get_ordering_op_properties`, `get_op_hash_functions`).
    fn amop_list(&mut self, opr: i64) {
        if opr <= 0 || self.silent > 0 {
            return;
        }
        let members: Vec<Key> = builtin()
            .amop_by_opr
            .get(&opr)
            .map(|v| {
                v.iter()
                    .map(|(p, f)| vec![K::O(opr), K::N(p.to_string()), K::O(*f)])
                    .collect()
            })
            .unwrap_or_default();
        self.be
            .search_list(&self.ct, Cache::AmopOpid, vec![K::O(opr)], || members);
    }

    /// `get_op_btree_interpretation`: the operator's B-tree families from
    /// its AMOPOPID list, or, with none, its negator's (`get_negator`)
    /// where that is a B-tree equality. Whether it found any.
    fn op_btree_interpretation(&mut self, opr: i64) -> bool {
        let btree = |o: i64, eq_only: bool| {
            builtin().amop_rows.get(&o).is_some_and(|v| {
                v.iter()
                    .any(|r| r.method == BTREE_AM && (!eq_only || r.strategy == 3))
            })
        };
        self.amop_list(opr);
        if btree(opr, false) {
            return true;
        }
        self.oper_oid(opr);
        let neg = self.h.cr_operator(opr).map_or(0, |o| o.negate);
        if neg == 0 {
            return false;
        }
        self.amop_list(neg);
        btree(neg, true)
    }

    /// `get_opfamily_member`: AMOPSTRATEGY.
    fn opfamily_member(&mut self, fam: i64, l: i64, r: i64, strategy: i64) -> i64 {
        let found = builtin()
            .amop_strategy
            .get(&(fam, l, r, strategy))
            .copied()
            .unwrap_or(0);
        self.search(
            Cache::AmopStrategy,
            vec![K::O(fam), K::O(l), K::O(r), K::O(strategy)],
            |_| found != 0,
        );
        found
    }

    /// `get_opfamily_proc`: AMPROCNUM.
    fn opfamily_proc(&mut self, fam: i64, l: i64, r: i64, num: i64) -> bool {
        let found = builtin().amproc_num.contains(&(fam, l, r, num));
        self.search(
            Cache::AmprocNum,
            vec![K::O(fam), K::O(l), K::O(r), K::O(num)],
            |_| found,
        );
        found
    }

    /// `IsBinaryCoercible`.
    fn binary_coercible(&mut self, src: i64, target: i64) -> bool {
        if src == target || matches!(target, cf::ANY | 2283 | 5077) {
            return true;
        }
        self.type_oid(src);
        let src = self.h.cr_base_type(src);
        if src == target {
            return true;
        }
        let t = builtin().types.get(&src).cloned().unwrap_or_default();
        let is_array = t.elem != 0 && t.category == 'A';
        let special = match target {
            2277 | 5078 => is_array,
            2776 | 5079 => !is_array,
            3500 => t.typtype == 'e',
            3831 | 5080 => t.typtype == 'r',
            4537 | 4538 => t.typtype == 'm',
            2249 => t.typtype == 'c',
            _ => false,
        };
        if special {
            return true;
        }
        let cast = self.h.cr_cast(src, target);
        self.search(
            Cache::CastSourceTarget,
            vec![K::O(src), K::O(target)],
            |_| cast.is_some(),
        );
        cast.is_some_and(|(_, ctx, m)| m == 'b' && ctx == 'i')
    }

    /// `GetDefaultOpClass`: a scan of the access method's every operator
    /// class, each default one's input type checked against the type until
    /// one matches exactly.
    fn default_opclass(&mut self, typ: i64, am: i64) -> Option<cf::OpclassFact> {
        self.type_oid(typ);
        let typ = self.h.cr_base_type(typ);
        let (cat, _) = self.category(typ);
        let classes: Vec<cf::OpclassFact> = builtin()
            .opclasses_by_am
            .get(&am)
            .map(|v| {
                v.iter()
                    .filter_map(|o| builtin().opclasses.get(o).cloned())
                    .collect()
            })
            .unwrap_or_default();
        self.open_catalog_index(2686);
        self.ct.index(2686, vec![K::O(am)], classes.len() as i64);
        let mut nexact = 0;
        let mut ncompat_pref = 0;
        let mut result = None;
        for o in classes {
            if !o.default {
                continue;
            }
            if o.intype == typ {
                nexact += 1;
                result = Some(o);
            } else if nexact == 0 && self.binary_coercible(typ, o.intype) {
                let (c, pref) = self.category(o.intype);
                if c == cat && pref {
                    ncompat_pref += 1;
                    result = Some(o);
                } else if ncompat_pref == 0 {
                    result = Some(o);
                }
            }
        }
        result
    }

    /// `lookup_type_cache` for `want` (the `TC_*` flags).
    fn type_cache(&mut self, typ: i64, mut want: u32) -> TypeOps {
        self.type_oid(typ);
        let mut flags = self.be.typcache.get(&typ).copied().unwrap_or(0);
        let ops = self.h.cr_type_ops(typ);
        if want & (TC_EQ | TC_LT | TC_GT | TC_CMP) != 0 && flags & TC_BTREE == 0 {
            if let Some(o) = self.default_opclass(typ, BTREE_AM) {
                self.search(Cache::ClaOid, vec![K::O(o.oid)], |_| true);
            }
            flags &= !(TC_EQ | TC_LT | TC_GT | TC_CMP);
            flags |= TC_BTREE;
        }
        if want & TC_EQ != 0 && flags & TC_EQ == 0 && ops.btree.is_none() {
            want |= TC_HASH;
        }
        if want & (TC_HASHPROC | TC_HASH) != 0 && flags & TC_HASH == 0 {
            if let Some(o) = self.default_opclass(typ, HASH_AM) {
                self.search(Cache::ClaOid, vec![K::O(o.oid)], |_| true);
            }
            flags &= !TC_HASHPROC;
            flags |= TC_HASH;
        }
        if want & TC_EQ != 0 && flags & TC_EQ == 0 {
            let mut eq = 0;
            if let Some((f, t)) = ops.btree {
                eq = self.opfamily_member(f, t, t, 3);
            }
            if eq == 0 {
                if let Some((f, t)) = ops.hash {
                    self.opfamily_member(f, t, t, 1);
                }
            }
            flags &= !TC_HASHPROC;
            flags |= TC_EQ;
        }
        if want & TC_LT != 0 && flags & TC_LT == 0 {
            if let Some((f, t)) = ops.btree {
                self.opfamily_member(f, t, t, 1);
            }
            flags |= TC_LT;
        }
        if want & TC_GT != 0 && flags & TC_GT == 0 {
            if let Some((f, t)) = ops.btree {
                self.opfamily_member(f, t, t, 5);
            }
            flags |= TC_GT;
        }
        if want & TC_CMP != 0 && flags & TC_CMP == 0 {
            if let Some((f, t)) = ops.btree {
                self.opfamily_proc(f, t, t, 1);
            }
            flags |= TC_CMP;
        }
        if want & TC_HASHPROC != 0 && flags & TC_HASHPROC == 0 {
            if let Some((f, t)) = ops.hash {
                let matches = ops.eq == 0 || ops.eq == self.opfamily_member(f, t, t, 1);
                if matches {
                    self.opfamily_proc(f, t, t, 1);
                }
            }
            flags |= TC_HASHPROC;
        }
        self.be.typcache.insert(typ, flags);
        ops
    }

    /// An ORDER BY or GROUP BY item: `get_sort_group_operators` (the type
    /// cache's ordering, equality and hash support), the planner's pathkey
    /// (`get_ordering_op_properties`, `get_mergejoin_opfamilies`), and, for
    /// a sort, the executor's sort support.
    fn sort_item(&mut self, typ: i64, desc: bool, group: bool) {
        if let Some((f, t)) = self.sort_item_planned(typ, desc, group) {
            self.sort_support(f, t);
        }
    }

    /// `PrepareSortSupportFromOrderingOp`, for a Sort the plan keeps.
    fn sort_support(&mut self, f: i64, t: i64) {
        if !self.opfamily_proc(f, t, t, 2) {
            self.opfamily_proc(f, t, t, 1);
        }
    }

    /// [`Self::sort_item`] up to the planner: the family and type a Sort's
    /// support would be looked up under.
    fn sort_item_planned(&mut self, typ: i64, desc: bool, group: bool) -> Option<(i64, i64)> {
        if typ == UNKNOWN || typ <= 0 {
            return None;
        }
        let ops = self.type_cache(typ, TC_LT | TC_EQ | TC_GT | TC_HASHPROC);
        if self.analyze_only {
            return None;
        }
        let sortop = if desc { ops.gt } else { ops.lt };
        self.amop_list(sortop);
        self.amop_list(ops.eq);
        if group {
            // Hashed grouping: the equality operator's function.
            self.oper_oid(ops.eq);
            None
        } else {
            ops.btree
        }
    }

    /// `op_in_opfamily`, answered from the operator's family list.
    fn op_in_family(&self, opr: i64, class: i64) -> bool {
        let Some(o) = self.h.cr_opclass(class) else {
            return false;
        };
        builtin()
            .amop_by_opr
            .get(&opr)
            .is_some_and(|v| v.iter().any(|(p, f)| *p == 's' && *f == o.family))
    }

    // ---------------------------------------------------------- statements

    /// Walk one statement.
    pub(crate) fn statement(&mut self, stmt: &N) {
        match stmt {
            N::SelectStmt(s) => {
                self.select(s, true);
            }
            N::InsertStmt(i) => self.insert(i),
            N::CreateStmt(c) => self.create_table(c),
            N::AlterTableStmt(a) => self.alter_table(a),
            N::UpdateStmt(u) => {
                self.update_or_delete(u.relation.as_ref(), &u.target_list, node(&u.where_clause))
            }
            N::DeleteStmt(d) => {
                self.update_or_delete(d.relation.as_ref(), &[], node(&d.where_clause))
            }
            N::ExplainStmt(e) => {
                if let Some(q) = node(&e.query) {
                    self.statement(q);
                }
            }
            // `PrepareQuery`: a SELECT's analysis and rewriting, and its
            // result's types (`PlanCacheComputeResultDesc`).
            N::PrepareStmt(p) => {
                if let Some(N::SelectStmt(s)) = node(&p.query) {
                    self.params = p
                        .argtypes
                        .iter()
                        .filter_map(|t| match t.node.as_ref() {
                            Some(N::TypeName(t)) => self.type_name(t),
                            _ => None,
                        })
                        .collect();
                    self.analyze_only = true;
                    self.select(s, true);
                    self.analyze_only = false;
                }
            }
            _ => {}
        }
    }

    /// CREATE TABLE's checks for an existing relation and row type of the
    /// name (`heap_create_with_catalog`, `makeArrayTypeName`) and its
    /// columns' types; the rest of its catalog work is not walked (RP-290).
    fn create_table(&mut self, c: &pb::CreateStmt) {
        let Some(rv) = c.relation.as_ref() else {
            return;
        };
        let nsp = if rv.schemaname.is_empty() {
            match self.active_path().into_iter().find(|n| *n != PG_CATALOG) {
                Some(n) => n,
                None => return,
            }
        } else {
            match self.explicit_namespace(&rv.schemaname) {
                Some(n) => n,
                None => return,
            }
        };
        for e in &c.table_elts {
            if let Some(N::ColumnDef(cd)) = e.node.as_ref() {
                if let Some(t) = cd.type_name.as_ref() {
                    self.type_name(t);
                }
            }
        }
        let name = rv.relname.clone();
        self.search(
            Cache::RelNameNsp,
            vec![K::N(name.clone()), K::O(nsp)],
            |_| false,
        );
        self.search(
            Cache::TypeNameNsp,
            vec![K::N(name.clone()), K::O(nsp)],
            |_| false,
        );
        self.search(
            Cache::TypeNameNsp,
            vec![K::N(format!("_{name}")), K::O(nsp)],
            |_| false,
        );
    }

    /// `evtcache.c`'s `EventCacheLookup`: the first DDL of a backend builds
    /// the event trigger cache, an ordered scan of all of
    /// `pg_event_trigger_evtname_index`.
    fn event_cache(&mut self) {
        if self.be.event_cache {
            return;
        }
        self.be.event_cache = true;
        self.open_catalog(EVENT_TRIGGER);
        self.open_catalog_index(EVENT_TRIGGER_NAME_INDEX);
        let n = self
            .h
            .virtual_rows_for("pg_event_trigger")
            .map_or(0, |r| r.len() as i64);
        self.ct.index(EVENT_TRIGGER_NAME_INDEX, Vec::new(), n);
    }

    /// `CatalogOpenIndexes` for an insert into or update of a catalog: its
    /// index list and each index's descriptor.
    fn catalog_indexes(&mut self, oid: i64) {
        let Some(rel) = self.catalog_rel(oid) else {
            return;
        };
        self.open_relation(&rel);
        self.index_list(&rel);
        for ix in rel.indexes.clone() {
            self.open_index(&ix);
        }
    }

    /// A catalog scanned through one of its indexes, uncached
    /// (`systable_beginscan`): its descriptor and the index's, then the
    /// scan.
    fn catalog_scan(&mut self, heap: i64, index: i64, key: Key, rows: i64) {
        self.open_catalog(heap);
        self.open_catalog_index(index);
        self.ct.index_key(index, &key, rows);
    }

    /// ALTER TABLE ... ADD COLUMN / DROP COLUMN as `ProcessUtilitySlow`,
    /// `AlterTable` and `tablecmds.c` read the catalogs for them. A
    /// subcommand of another kind, a column with constraints or a default,
    /// one dependent objects hang from, a new TOAST table, or a role that
    /// is not a superuser (whose permission checks read the role caches)
    /// stops the walk where it is: what follows is not walked (RP-290).
    fn alter_table(&mut self, a: &pb::AlterTableStmt) {
        if a.objtype != pb::ObjectType::ObjectTable as i32 || !self.superuser {
            return;
        }
        let Some(rv) = a.relation.as_ref() else {
            return;
        };
        // `EventTriggerBeginCompleteQuery`.
        self.event_cache();
        // `AlterTableLookupRelation`: the name along the path, then
        // `RangeVarCallbackForAlterRelation`'s pg_class row.
        let spaces = if rv.schemaname.is_empty() {
            self.active_path()
        } else {
            match self.explicit_namespace(&rv.schemaname) {
                Some(n) => vec![n],
                None => return,
            }
        };
        let mut target = None;
        for nsp in spaces {
            let rel = self
                .pre
                .iter()
                .find(|r| r.nsp == nsp && r.name == rv.relname)
                .cloned();
            let key = vec![K::N(rv.relname.clone()), K::O(nsp)];
            self.search(Cache::RelNameNsp, key, |_| rel.is_some());
            if rel.is_some() {
                target = rel;
                break;
            }
        }
        let Some(mut rel) = target else {
            return;
        };
        if rel.kind != 'r' {
            return;
        }
        self.search(Cache::RelOid, vec![K::O(rel.oid)], |_| true);
        // `AlterTable`'s `relation_open`.
        self.open_relation(&rel);
        for c in &a.cmds {
            let Some(N::AlterTableCmd(cmd)) = c.node.as_ref() else {
                return;
            };
            let next = if cmd.subtype == pb::AlterTableType::AtAddColumn as i32 {
                self.add_column(&rel, cmd)
            } else if cmd.subtype == pb::AlterTableType::AtDropColumn as i32 {
                self.drop_column(&rel, cmd)
            } else {
                None
            };
            match next {
                Some(r) => rel = r,
                None => return,
            }
        }
    }

    /// `ATParseTransformCmd` and `ATExecAddColumn`; the relation as the
    /// column leaves it.
    fn add_column(&mut self, rel: &Rel, cmd: &pb::AlterTableCmd) -> Option<Rel> {
        let Some(N::ColumnDef(cd)) = cmd.def.as_ref().and_then(|d| d.node.as_ref()) else {
            return None;
        };
        // `ATParseTransformCmd` names the relation by its schema.
        self.search(Cache::NamespaceOid, vec![K::O(rel.nsp)], |_| true);
        // `transformColumnType`.
        let tn = cd.type_name.as_ref()?;
        let serial = names_of(&tn.names).len() == 1
            && matches!(
                names_of(&tn.names)[0].as_str(),
                "smallserial" | "serial2" | "serial" | "serial4" | "bigserial" | "serial8"
            );
        if serial || tn.pct_type || cd.coll_clause.is_some() {
            return None;
        }
        let typ = self.type_name(tn)?;
        // `check_for_column_name_collision`.
        self.search(
            Cache::AttName,
            vec![K::O(rel.oid), K::N(cd.colname.clone())],
            |_| false,
        );
        if !cd.constraints.is_empty() || cd.raw_default.is_some() || !cd.identity.is_empty() {
            return None;
        }
        let t = builtin().types.get(&typ)?;
        if t.typtype == 'd' {
            // `DomainHasConstraints`, and a domain's default.
            return None;
        }
        // `InsertPgAttributeTuples`, then the `relnatts` update of the
        // table's pg_class row.
        self.catalog_indexes(ATTRIBUTE_RELATION);
        self.catalog_indexes(RELATION_RELATION);
        // `CommandCounterIncrement`: the open relation is rebuilt with its
        // new column.
        let attnum = rel.natts + 1;
        self.be.command_counter(&[
            Inval::Rel(rel.oid),
            Inval::Cat(Cache::RelOid, vec![K::O(rel.oid)]),
            Inval::Cat(
                Cache::RelNameNsp,
                vec![K::N(rel.name.clone()), K::O(rel.nsp)],
            ),
            Inval::Cat(Cache::AttNum, vec![K::O(rel.oid), K::O(attnum)]),
            Inval::Cat(
                Cache::AttName,
                vec![K::O(rel.oid), K::N(cd.colname.clone())],
            ),
        ]);
        let mut next = rel.clone();
        next.natts = attnum;
        next.columns.push((attnum, cd.colname.clone(), typ));
        self.open_relation(&next);
        // `add_column_datatype_dependency`: `recordMultipleDependencies`
        // opens pg_depend before it skips a pinned type, and inserts (with
        // its indexes) only for one that is not.
        self.open_catalog(DEPEND_RELATION);
        if typ >= FIRST_UNPINNED_OBJECT_ID {
            self.catalog_indexes(DEPEND_RELATION);
        }
        // `find_inheritance_children`: `has_subclass`.
        self.search(Cache::RelOid, vec![K::O(rel.oid)], |_| true);
        // `AlterTableCreateToastTable`: a table that now needs a TOAST
        // table gets one.
        let toast = self
            .h
            .cr_relation_in(rel.nsp, &rel.name)
            .is_some_and(|r| r.toast);
        if toast && !rel.toast {
            return None;
        }
        next.toast = toast;
        Some(next)
    }

    /// `ATExecDropColumn` and `performMultipleDeletions` of the column;
    /// the relation as the drop leaves it.
    fn drop_column(&mut self, rel: &Rel, cmd: &pb::AlterTableCmd) -> Option<Rel> {
        // `SearchSysCacheAttName`.
        let col = rel.columns.iter().find(|c| c.1 == cmd.name).cloned();
        self.search(
            Cache::AttName,
            vec![K::O(rel.oid), K::N(cmd.name.clone())],
            |_| col.is_some(),
        );
        let (att, _, typ) = col?;
        // Objects that depend on the column (an index, a default, a
        // constraint) and a type it depends on are not walked.
        if rel
            .indexes
            .iter()
            .any(|ix| ix.keys.contains(&att) || ix.keys.contains(&0))
            || rel.defaults > 0
            || rel.checks > 0
            || typ >= FIRST_UNPINNED_OBJECT_ID
        {
            return None;
        }
        // `find_inheritance_children`: `has_subclass`.
        self.search(Cache::RelOid, vec![K::O(rel.oid)], |_| true);
        // `findDependentObjects`: what the column depends on, then what
        // depends on it.
        let obj = vec![K::O(RELATION_RELATION), K::O(rel.oid), K::O(att)];
        self.catalog_scan(DEPEND_RELATION, DEPEND_DEPENDER_INDEX, obj.clone(), 0);
        self.catalog_scan(DEPEND_RELATION, DEPEND_REFERENCE_INDEX, obj.clone(), 0);
        // `RemoveAttributeById`: the column's row, renamed and marked
        // dropped (a non-HOT update: its old index entries are dead), and
        // its statistics.
        self.search(Cache::AttNum, vec![K::O(rel.oid), K::O(att)], |_| true);
        self.catalog_indexes(ATTRIBUTE_RELATION);
        self.ct.own_dead(2659, vec![K::O(rel.oid), K::O(att)]);
        self.ct
            .own_dead(2658, vec![K::O(rel.oid), K::N(cmd.name.clone())]);
        let measured = i64::from(rel.stats.contains(&att));
        self.catalog_scan(
            STATISTIC_RELATION,
            STATISTIC_INDEX,
            vec![K::O(rel.oid), K::O(att)],
            measured,
        );
        // `deleteOneObject`: the column's own dependency records, shared
        // dependencies, comments, security labels and initial privileges.
        self.catalog_scan(DEPEND_RELATION, DEPEND_DEPENDER_INDEX, obj, 0);
        let db = self.h.stats().db;
        self.catalog_scan(
            SHDEPEND_RELATION,
            SHDEPEND_DEPENDER_INDEX,
            vec![K::O(db), K::O(RELATION_RELATION), K::O(rel.oid), K::O(att)],
            0,
        );
        let described = vec![K::O(rel.oid), K::O(RELATION_RELATION), K::O(att)];
        self.catalog_scan(
            DESCRIPTION_RELATION,
            DESCRIPTION_INDEX,
            described.clone(),
            0,
        );
        self.catalog_scan(SECLABEL_RELATION, SECLABEL_INDEX, described.clone(), 0);
        self.catalog_scan(INIT_PRIVS_RELATION, INIT_PRIVS_INDEX, described, 0);
        // `CommandCounterIncrement`: the open relation is rebuilt.
        self.be.command_counter(&[
            Inval::Rel(rel.oid),
            Inval::Cat(Cache::AttNum, vec![K::O(rel.oid), K::O(att)]),
            Inval::Cat(Cache::AttName, vec![K::O(rel.oid), K::N(cmd.name.clone())]),
        ]);
        let mut next = rel.clone();
        next.columns.retain(|c| c.0 != att);
        next.stats.remove(&att);
        self.open_relation(&next);
        Some(next)
    }

    /// An INSERT: the target's descriptor, each value coerced to its
    /// column, the permission check, the inserted tuple's types, and the
    /// indexes the executor opens to insert into.
    fn insert(&mut self, i: &pb::InsertStmt) {
        let Some(rel) = i.relation.as_ref().and_then(|rv| self.range_var(rv)) else {
            return;
        };
        let cols: Vec<(i64, String, i64)> = if i.cols.is_empty() {
            rel.columns.clone()
        } else {
            i.cols
                .iter()
                .filter_map(|c| match c.node.as_ref() {
                    Some(N::ResTarget(rt)) => rel.columns.iter().find(|x| x.1 == rt.name).cloned(),
                    _ => None,
                })
                .collect()
        };
        if let Some(N::SelectStmt(sel)) = node(&i.select_stmt) {
            let types = self.select(sel, false);
            for (t, (_, _, ct)) in types.iter().zip(&cols) {
                self.coerce(*t, *ct, COERCION_ASSIGNMENT);
            }
        }
        self.search(Cache::RelOid, vec![K::O(rel.oid)], |_| true);
        // `ExecInitInsertProjection`: every column's type, a dropped one's
        // NULL as int4.
        for (_, _, t) in rel.columns.clone() {
            self.type_oid(t);
        }
        if rel.natts > rel.columns.len() as i64 {
            self.type_oid(INT4);
        }
        // `ExecOpenIndices`.
        if !rel.indexes.is_empty() {
            self.index_list(&rel);
            for ix in rel.indexes.clone() {
                self.open_index(&ix);
            }
        }
    }

    /// An UPDATE or DELETE: its target planned as a scan, each SET value
    /// coerced to its column; the executor's permission check, the
    /// replica identity's and HOT's index list, the publication descriptor
    /// (`CheckCmdReplicaIdentity`) and the row's `ctid`.
    fn update_or_delete(&mut self, rv: Option<&pb::RangeVar>, set: &[pb::Node], quals: Option<&N>) {
        let Some(rel) = rv.and_then(|rv| self.range_var(rv)) else {
            return;
        };
        let alias = rv
            .and_then(|rv| rv.alias.as_ref().map(|a| a.aliasname.clone()))
            .unwrap_or_else(|| rel.name.clone());
        let scope = Scope {
            rels: vec![(alias, rel.clone())],
        };
        self.needs.entry(rel.oid).or_default();
        for t in set {
            let Some(N::ResTarget(rt)) = t.node.as_ref() else {
                continue;
            };
            let Some(v) = node(&rt.val) else { continue };
            let typ = self.expr(v, &scope, true);
            if let Some((_, _, ct)) = rel.columns.iter().find(|c| c.1 == rt.name).cloned() {
                self.coerce(typ, ct, COERCION_ASSIGNMENT);
            }
        }
        if let Some(w) = quals {
            self.qual(w, &scope);
        }
        self.plan_rel(&rel);
        self.search(Cache::RelOid, vec![K::O(rel.oid)], |_| true);
        self.index_list(&rel);
        for ix in rel.indexes.clone() {
            self.open_index(&ix);
        }
        if self.be.build_pubdesc(rel.oid) {
            self.be.search_list(
                &self.ct,
                Cache::PublicationRelMap,
                vec![K::O(rel.oid)],
                Vec::new,
            );
            self.be.search_list(
                &self.ct,
                Cache::PublicationNamespaceMap,
                vec![K::O(rel.nsp)],
                Vec::new,
            );
            // `GetAllTablesPublications`: a heap scan for FOR ALL TABLES.
            self.ct.seq(6104, 0);
        }
        self.type_oid(TID);
    }

    /// A SELECT: its FROM, target list and WHERE as the parser analyses
    /// them, each base relation as the planner sizes it, and the executor's
    /// permission check, scans and result types.
    fn select(&mut self, s: &pb::SelectStmt, top: bool) -> Vec<i64> {
        if !s.values_lists.is_empty() {
            let mut types = Vec::new();
            for row in &s.values_lists {
                if let Some(N::List(l)) = row.node.as_ref() {
                    types = l
                        .items
                        .iter()
                        .map(|i| self.expr_n(i, &Scope::default()))
                        .collect();
                }
            }
            return types;
        }
        if s.op != pb::SetOperation::SetopNone as i32 && s.op != 0 {
            let mut out = Vec::new();
            if let Some(l) = s.larg.as_ref() {
                out = self.select(l, top);
            }
            if let Some(r) = s.rarg.as_ref() {
                self.select(r, top);
            }
            return out;
        }
        let mut scope = Scope::default();
        for f in &s.from_clause {
            self.range_item(f, &mut scope);
        }
        // `fireRIRrules`: each table's row security (`check_enable_rls`),
        // which a built-in relation (below `FirstNormalObjectId`) has none
        // of.
        for (_, rel) in &scope.rels {
            self.row_security(rel);
        }
        // A view's query is stored analysed, and a PREPARE plans nothing.
        if self.stored && self.analyze_only {
            return Vec::new();
        }
        // The target list.
        let aggs_before = self.aggs;
        let mut out_types = Vec::new();
        for t in &s.target_list {
            let Some(N::ResTarget(rt)) = t.node.as_ref() else {
                continue;
            };
            let Some(v) = node(&rt.val) else { continue };
            if let N::ColumnRef(c) = v {
                if c.fields
                    .last()
                    .is_some_and(|f| matches!(f.node, Some(N::AStar(_))))
                {
                    for (alias, rel) in scope.rels.clone() {
                        let qual = names_of(&c.fields);
                        if !qual.is_empty() && qual[0] != alias {
                            continue;
                        }
                        for (att, _, typ) in rel.columns.clone() {
                            self.need_target(rel.oid, att);
                            out_types.push(typ);
                        }
                    }
                    continue;
                }
            }
            let t = self.expr(v, &scope, true);
            // `resolveTargetListUnknowns`: an untyped literal becomes text.
            let t = if t == UNKNOWN {
                self.ptype(TEXT);
                TEXT
            } else {
                t
            };
            out_types.push(t);
        }
        if let Some(w) = node(&s.where_clause) {
            let t = self.qual(w, &scope);
            let _ = t;
        }
        // `transformGroupClause` / `transformSortClause`.
        for g in &s.group_clause {
            if let Some(e) = g.node.as_ref() {
                let t = self.expr(e, &scope, true);
                self.sort_item(t, false, true);
            }
        }
        // An ORDER BY of the lone relation's columns may be the order an
        // index scan returns: its Sort, and the Sort's support, wait for
        // the plan.
        let lone =
            (scope.rels.len() == 1 && s.group_clause.is_empty()).then(|| scope.rels[0].1.clone());
        let mut order: Option<Vec<(i64, bool)>> = lone.as_ref().map(|_| Vec::new());
        let mut pending = Vec::new();
        for sb in &s.sort_clause {
            if let Some(N::SortBy(b)) = sb.node.as_ref() {
                let desc = b.sortby_dir == pb::SortByDir::SortbyDesc as i32;
                let column = match (node(&b.node), &lone) {
                    (Some(N::ColumnRef(c)), Some(rel)) => {
                        let names = names_of(&c.fields);
                        names
                            .last()
                            .and_then(|n| rel.columns.iter().find(|c| &c.1 == n))
                            .map(|c| c.0)
                    }
                    _ => None,
                };
                match (column, order.as_mut()) {
                    (Some(att), Some(o)) => o.push((att, desc)),
                    _ => order = None,
                }
                // `ORDER BY n` is the n-th result column's expression.
                let item = match node(&b.node) {
                    Some(N::AConst(c)) => match &c.val {
                        Some(pb::a_const::Val::Ival(i)) => usize::try_from(i.ival - 1)
                            .ok()
                            .and_then(|i| s.target_list.get(i))
                            .and_then(|t| match t.node.as_ref() {
                                Some(N::ResTarget(rt)) => node(&rt.val),
                                _ => None,
                            }),
                        _ => None,
                    },
                    other => other,
                };
                if let Some(N::ColumnRef(c)) = item {
                    let names = names_of(&c.fields);
                    let found = names.last().and_then(|name| {
                        scope.rels.iter().find_map(|(alias, r)| {
                            if names.len() > 1 && names[names.len() - 2] != *alias {
                                return None;
                            }
                            r.columns
                                .iter()
                                .find(|c| &c.1 == name)
                                .map(|c| (r.oid, c.0))
                        })
                    });
                    if let Some((rel, att)) = found {
                        self.needs.entry(rel).or_default().sort_cols.push(att);
                    }
                }
                if let Some(e) = node(&b.node) {
                    let t = match e {
                        // ORDER BY n: the n-th result column.
                        N::AConst(c) => match &c.val {
                            Some(pb::a_const::Val::Ival(i)) => out_types
                                .get((i.ival - 1).max(0) as usize)
                                .copied()
                                .unwrap_or(UNKNOWN),
                            _ => self.expr(e, &scope, true),
                        },
                        _ => self.expr(e, &scope, true),
                    };
                    if let Some(p) = self.sort_item_planned(t, desc, false) {
                        pending.push(p);
                    }
                }
            }
        }
        if let (Some(rel), Some(o)) = (&lone, &order) {
            self.needs.entry(rel.oid).or_default().order = o.clone();
        }
        let deferred = order.as_ref().is_some_and(|o| !o.is_empty());
        if !deferred && !self.analyze_only {
            for (f, t) in pending.drain(..) {
                self.sort_support(f, t);
            }
        }
        self.index_ordered = false;
        // `transformLimitClause`: the count and offset are int8.
        for l in [node(&s.limit_count), node(&s.limit_offset)]
            .into_iter()
            .flatten()
        {
            let t = self.expr(l, &scope, true);
            self.coerce(t, INT8, COERCION_IMPLICIT);
        }
        if self.analyze_only {
            if top {
                for t in &out_types {
                    self.type_oid(*t);
                }
            }
            return out_types;
        }
        // The planner, per base relation (a view became its query), then
        // the joins: a merge join's cost estimates each merge clause's
        // scan fractions.
        for (_, rel) in scope.rels.clone() {
            if rel.view.is_none() {
                self.plan_rel(&rel);
            }
        }
        self.param_scans();
        let clauses = std::mem::take(&mut self.merge_clauses);
        for (opr, l, r) in clauses.clone() {
            self.mergejoinscansel(opr, l, r, &scope);
        }
        // The join method the costing keeps, and what it reads.
        self.catalog_join(s, &scope, &clauses, aggs_before);
        // The executor's Sort, unless the index scan gives the order.
        if !self.index_ordered {
            for (f, t) in pending {
                self.sort_support(f, t);
            }
        }
        // The executor: `ExecCheckRTPerms` on every relation, then the
        // result's types (the tuple descriptor and the row description).
        for (_, rel) in scope.rels.clone() {
            self.search(Cache::RelOid, vec![K::O(rel.oid)], |_| true);
        }
        // `use_physical_tlist`: a lone table scanned beneath a plain
        // aggregate (no grouping, so no sort-group references) returns its
        // whole row, and `ExecInitResultTypeTL` builds that row's tuple
        // descriptor, looking up every column's type.
        if self.aggs > aggs_before && s.group_clause.is_empty() && scope.rels.len() == 1 {
            if let Some((_, rel)) = scope.rels.first().cloned() {
                if rel.view.is_none() {
                    for (_, _, typ) in &rel.columns {
                        self.type_oid(*typ);
                    }
                }
            }
        }
        if top {
            for t in &out_types {
                self.type_oid(*t);
            }
        }
        out_types
    }

    fn range_item(&mut self, f: &pb::Node, scope: &mut Scope) {
        match f.node.as_ref() {
            Some(N::RangeVar(rv)) => {
                if let Some(rel) = self.range_var(rv) {
                    let alias = rv
                        .alias
                        .as_ref()
                        .map_or_else(|| rv.relname.clone(), |a| a.aliasname.clone());
                    self.needs.entry(rel.oid).or_default();
                    self.retrieve_rule(&rel);
                    if let Some(sql) = rel.view.clone() {
                        // The rewriter puts the view's stored query in its
                        // place: planned and checked as its own relations.
                        self.view_query(&sql);
                    }
                    scope.rels.push((alias, rel));
                }
            }
            Some(N::JoinExpr(j)) => {
                if let Some(l) = j.larg.as_ref() {
                    self.range_item(l, scope);
                }
                if let Some(r) = j.rarg.as_ref() {
                    self.range_item(r, scope);
                }
                // A view's ON was analysed when it was stored.
                if let Some(q) = node(&j.quals).filter(|_| !(self.stored && self.analyze_only)) {
                    self.qual(q, scope);
                }
            }
            _ => {}
        }
    }

    /// A query's result columns, `(name, type)`, read silently.
    fn target_columns(&mut self, s: &pb::SelectStmt) -> Vec<(String, i64)> {
        let mut scope = Scope::default();
        for f in &s.from_clause {
            self.range_item(f, &mut scope);
        }
        let mut out = Vec::new();
        for t in &s.target_list {
            let Some(N::ResTarget(rt)) = t.node.as_ref() else {
                continue;
            };
            let Some(v) = node(&rt.val) else { continue };
            if let N::ColumnRef(c) = v {
                if c.fields
                    .last()
                    .is_some_and(|f| matches!(f.node, Some(N::AStar(_))))
                {
                    let qual = names_of(&c.fields);
                    for (alias, rel) in &scope.rels {
                        if !qual.is_empty() && qual[0] != *alias {
                            continue;
                        }
                        out.extend(rel.columns.iter().map(|(_, n, t)| (n.clone(), *t)));
                    }
                    continue;
                }
            }
            let typ = self.expr(v, &scope, true);
            let name = if !rt.name.is_empty() {
                rt.name.clone()
            } else {
                match v {
                    N::ColumnRef(c) => names_of(&c.fields).last().cloned().unwrap_or_default(),
                    N::FuncCall(f) => names_of(&f.funcname).last().cloned().unwrap_or_default(),
                    _ => "?column?".to_string(),
                }
            };
            out.push((name, if typ == UNKNOWN { TEXT } else { typ }));
        }
        out
    }

    /// A view's rule, as the rewriter expands it.
    fn view_query(&mut self, sql: &str) {
        let Ok(parsed) = pg_query::parse(sql) else {
            return;
        };
        let Some(N::SelectStmt(sel)) = parsed
            .protobuf
            .stmts
            .first()
            .and_then(|r| r.stmt.as_ref())
            .and_then(|s| s.node.as_ref())
        else {
            return;
        };
        let saved = std::mem::replace(&mut self.stored, true);
        self.select(sel, false);
        self.stored = saved;
    }

    fn need_target(&mut self, rel: i64, att: i64) {
        let n = self.needs.entry(rel).or_default();
        if !n.target.contains(&att) {
            n.target.push(att);
        }
        n.all.insert(att);
    }

    /// A WHERE clause: each conjunct a restriction.
    fn qual(&mut self, n: &N, scope: &Scope) -> i64 {
        let t = self.expr(n, scope, false);
        // `coerce_to_boolean`.
        if t == UNKNOWN {
            self.ptype(BOOL);
        }
        BOOL
    }

    // ----------------------------------------------------------- expressions

    fn expr_n(&mut self, n: &pb::Node, scope: &Scope) -> i64 {
        n.node
            .as_ref()
            .map_or(UNKNOWN, |n| self.expr(n, scope, true))
    }

    /// `transformExpr` and `assign_expr_collations`: the expression's type,
    /// looking up what PostgreSQL looks up for it.
    fn expr(&mut self, n: &N, scope: &Scope, in_target: bool) -> i64 {
        // A nesting deeper than any statement a client writes is walked no
        // further: what it reached is counted.
        if self.depth > MAX_DEPTH {
            return UNKNOWN;
        }
        self.depth += 1;
        let t = self.expr_inner(n, scope, in_target);
        self.depth -= 1;
        t
    }

    fn expr_inner(&mut self, n: &N, scope: &Scope, in_target: bool) -> i64 {
        match n {
            N::AConst(c) => {
                if c.isnull {
                    return UNKNOWN;
                }
                match &c.val {
                    Some(pb::a_const::Val::Ival(_)) => INT4,
                    Some(pb::a_const::Val::Fval(f)) => {
                        if f.fval.parse::<i64>().is_ok() {
                            INT8
                        } else {
                            NUMERIC
                        }
                    }
                    Some(pb::a_const::Val::Boolval(_)) => BOOL,
                    Some(pb::a_const::Val::Sval(_)) => UNKNOWN,
                    Some(pb::a_const::Val::Bsval(_)) => 1560,
                    None => UNKNOWN,
                }
            }
            N::ColumnRef(c) => {
                let names = names_of(&c.fields);
                let Some(col) = names.last().cloned() else {
                    return UNKNOWN;
                };
                for (alias, rel) in &scope.rels {
                    if names.len() > 1 && names[names.len() - 2] != *alias {
                        continue;
                    }
                    if let Some((att, _, typ)) = rel.columns.iter().find(|c| c.1 == col) {
                        let (oid, att, typ) = (rel.oid, *att, *typ);
                        if in_target {
                            self.need_target(oid, att);
                        } else {
                            self.needs.entry(oid).or_default().all.insert(att);
                        }
                        return typ;
                    }
                }
                UNKNOWN
            }
            N::ParamRef(p) => self
                .params
                .get((p.number - 1).max(0) as usize)
                .copied()
                .unwrap_or(UNKNOWN),
            N::TypeCast(tc) => {
                let input = node(&tc.arg).map_or(UNKNOWN, |a| self.expr(a, scope, in_target));
                let Some(target) = tc
                    .type_name
                    .as_ref()
                    .and_then(|t| self.parser(|m| m.type_name(t)))
                else {
                    return UNKNOWN;
                };
                self.coerce(input, target, COERCION_EXPLICIT);
                self.io_coercion(input, target, node(&tc.arg).is_some_and(is_constant));
                if let Some(text) = node(&tc.arg).and_then(string_literal) {
                    // The reg* input function runs on the literal: at
                    // parse time on an unknown one (`stringTypeDatum`),
                    // as the planner folds the I/O coercion on a text one.
                    self.reg_input(target, &text);
                }
                target
            }
            N::AExpr(a) => self.a_expr(a, scope, in_target),
            N::BoolExpr(b) => {
                // An AND's arms are each a restriction of their own, as the
                // planner flattens them into the restriction list: `attrelid
                // = $1 AND attnum > 0` is an index scan on `attrelid`
                // (RP-909). An OR's or a NOT's arms are not.
                let arms_in_target = in_target || b.boolop != pb::BoolExprType::AndExpr as i32;
                for arg in &b.args {
                    let t = arg
                        .node
                        .as_ref()
                        .map_or(UNKNOWN, |n| self.expr(n, scope, arms_in_target));
                    if t == UNKNOWN {
                        self.ptype(BOOL);
                    }
                }
                self.ptype(BOOL);
                BOOL
            }
            N::NullTest(t) => {
                if let Some(a) = node(&t.arg) {
                    self.expr(a, scope, in_target);
                }
                self.ptype(BOOL);
                BOOL
            }
            N::FuncCall(f) => self.func_call(f, scope, in_target),
            N::CollateClause(c) => {
                let t = node(&c.arg).map_or(UNKNOWN, |a| self.expr(a, scope, in_target));
                // `transformCollateClause`: `type_is_collatable` reads the
                // argument's type (an unknown literal's too), then
                // `LookupCollation` the collation's name.
                self.ptype(t);
                let names = names_of(&c.collname);
                self.parser(|m| m.lookup_collation(&names));
                t
            }
            _ => UNKNOWN,
        }
    }

    /// `LookupTypeName` / `typenameType`.
    fn type_name(&mut self, t: &pb::TypeName) -> Option<i64> {
        let names = names_of(&t.names);
        let (schema, name) = match names.as_slice() {
            [n] => (None, n.clone()),
            [s, n] => (Some(s.clone()), n.clone()),
            _ => return None,
        };
        let is_array = !t.array_bounds.is_empty();
        let oid = match schema {
            Some(s) => {
                let nsp = self.explicit_namespace(&s)?;
                let oid = self.h.cr_type_in(nsp, &name);
                self.search(
                    Cache::TypeNameNsp,
                    vec![K::N(name.clone()), K::O(nsp)],
                    |_| oid.is_some(),
                );
                oid?
            }
            None => {
                let mut found = None;
                for nsp in self.active_path() {
                    let oid = self.h.cr_type_in(nsp, &name);
                    self.search(
                        Cache::TypeNameNsp,
                        vec![K::N(name.clone()), K::O(nsp)],
                        |_| oid.is_some(),
                    );
                    if oid.is_some() {
                        found = oid;
                        break;
                    }
                }
                found?
            }
        };
        let oid = if is_array {
            let arr = builtin().types.get(&oid).map_or(0, |t| t.array);
            // `LookupTypeNameExtended` finds the array type by the element's.
            self.ptype(oid);
            arr
        } else {
            oid
        };
        self.ptype(oid);
        Some(oid)
    }

    /// An operator expression: `transformAExprOp` and `make_op`.
    fn a_expr(&mut self, a: &pb::AExpr, scope: &Scope, in_target: bool) -> i64 {
        let kind = a.kind;
        if kind == pb::AExprKind::AexprIn as i32 {
            return self.a_expr_in(a, scope, in_target);
        }
        let l = node(&a.lexpr).map(|e| self.expr(e, scope, in_target));
        let r = node(&a.rexpr).map(|e| self.expr(e, scope, in_target));
        let mut name = names_of(&a.name);
        if kind == pb::AExprKind::AexprLike as i32 {
            name = vec!["~~".to_string()];
        } else if kind == pb::AExprKind::AexprIlike as i32 {
            name = vec!["~~*".to_string()];
        } else if kind != pb::AExprKind::AexprOp as i32 {
            return BOOL;
        }
        let (Some(lt), Some(rt)) = (l, r) else {
            return UNKNOWN;
        };
        let Some(op) = self.parser(|m| m.oper(&name, lt, rt)) else {
            return UNKNOWN;
        };
        // `make_op`: the function's retset, the arguments coerced to the
        // operator's, the node's type for its collation.
        self.proc_oid(op.code);
        self.coerce(lt, op.left, COERCION_IMPLICIT);
        self.coerce(rt, op.right, COERCION_IMPLICIT);
        self.ptype(op.result);
        // A restriction `column op constant` the planner estimates.
        if !in_target {
            if self.stored && !self.analyze_only {
                // `restriction_selectivity` reads the operator's estimator.
                self.oper_oid(op.oid);
            }
            self.note_restriction(a, scope, op.oid);
        }
        op.result
    }

    /// `x IN (...)`: `transformAExprIn`, `make_scalar_array_op`, and the
    /// planner's `scalararraysel` and `convert_saop_to_hashed_saop`.
    fn a_expr_in(&mut self, a: &pb::AExpr, scope: &Scope, in_target: bool) -> i64 {
        let lt = node(&a.lexpr).map_or(UNKNOWN, |e| self.expr(e, scope, in_target));
        let Some(N::List(list)) = node(&a.rexpr) else {
            return BOOL;
        };
        let types: Vec<i64> = list.items.iter().map(|i| self.expr_n(i, scope)).collect();
        let name = names_of(&a.name);
        // `select_common_type`: the left side's type leads.
        let common = if lt != UNKNOWN {
            lt
        } else {
            types
                .iter()
                .copied()
                .find(|t| *t != UNKNOWN)
                .unwrap_or(TEXT)
        };
        if types.len() < 2 {
            let rt = types.first().copied().unwrap_or(UNKNOWN);
            let Some(op) = self.parser(|m| m.oper(&name, lt, rt)) else {
                return UNKNOWN;
            };
            self.proc_oid(op.code);
            self.coerce(lt, op.left, COERCION_IMPLICIT);
            self.coerce(rt, op.right, COERCION_IMPLICIT);
            self.ptype(op.result);
            return BOOL;
        }
        // `get_array_type`.
        self.ptype(common);
        let array = builtin().types.get(&common).map_or(0, |t| t.array);
        for t in &types {
            self.coerce(*t, common, COERCION_IMPLICIT);
        }
        let Some(op) = self.parser(|m| m.oper(&name, lt, common)) else {
            return BOOL;
        };
        // `make_scalar_array_op`: the function's retset, the declared right
        // type's array, the arguments coerced, the ArrayExpr's and the
        // node's types for their collations.
        self.proc_oid(op.code);
        self.ptype(op.right);
        self.coerce(lt, op.left, COERCION_IMPLICIT);
        self.ptype(array);
        self.ptype(BOOL);
        if self.analyze_only {
            return BOOL;
        }
        // `convert_saop_to_hashed_saop`: `get_op_hash_functions`.
        self.amop_list(op.oid);
        if let Some(h) = builtin()
            .amop_rows
            .get(&op.oid)
            .and_then(|v| v.iter().find(|r| r.method == HASH_AM && r.strategy == 1))
            .cloned()
        {
            self.opfamily_proc(h.family, h.left, h.left, 1);
        }
        if !in_target {
            if let Some(N::ColumnRef(c)) = node(&a.lexpr) {
                let names = names_of(&c.fields);
                let hit = names.last().and_then(|col| {
                    scope.rels.iter().find_map(|(alias, rel)| {
                        if names.len() > 1 && names[names.len() - 2] != *alias {
                            return None;
                        }
                        rel.columns
                            .iter()
                            .find(|c| &c.1 == col)
                            .map(|c| (rel.oid, c.0))
                    })
                });
                if let Some((rel, att)) = hit {
                    let n = self.needs.entry(rel).or_default();
                    n.saops.push((att, common));
                    n.all.insert(att);
                }
            }
        }
        BOOL
    }

    fn note_restriction(&mut self, a: &pb::AExpr, scope: &Scope, opr: i64) {
        // A side's explicit collation (`COLLATE`), which the operator's
        // input collation takes (`assign_collations_walker`).
        let coll = [&a.lexpr, &a.rexpr]
            .into_iter()
            .find_map(|e| match node(e) {
                Some(N::CollateClause(c)) => Some(names_of(&c.collname)),
                _ => None,
            })
            .and_then(|names| self.collation_oid(&names));
        let col = |e: &Option<Box<pb::Node>>| -> Option<(i64, i64)> {
            let N::ColumnRef(c) = node(uncollate(e))? else {
                return None;
            };
            let names = names_of(&c.fields);
            let col = names.last()?;
            scope.rels.iter().find_map(|(alias, rel)| {
                if names.len() > 1 && names[names.len() - 2] != *alias {
                    return None;
                }
                rel.columns
                    .iter()
                    .find(|c| &c.1 == col)
                    .map(|c| (rel.oid, c.0))
            })
        };
        let konst = |e: &Option<Box<pb::Node>>| -> Option<Bson> {
            match node(uncollate(e))? {
                N::AConst(c) => match &c.val {
                    Some(pb::a_const::Val::Ival(i)) => Some(Bson::Int64(i64::from(i.ival))),
                    Some(pb::a_const::Val::Sval(s)) => Some(Bson::String(s.sval.clone())),
                    _ => None,
                },
                N::TypeCast(tc) => match node(&tc.arg)? {
                    N::AConst(c) => match &c.val {
                        Some(pb::a_const::Val::Sval(s)) => Some(Bson::String(s.sval.clone())),
                        Some(pb::a_const::Val::Ival(i)) => Some(Bson::Int64(i64::from(i.ival))),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            }
        };
        // `'t'::regclass` is the relation's oid, as `regclassin` makes it
        // before the planner sees the constant: the index scan's key.
        let mut konst = |e: &Option<Box<pb::Node>>| -> Option<Bson> {
            if let Some(N::TypeCast(tc)) = node(e) {
                let to = tc.type_name.as_ref().map(|t| names_of(&t.names));
                if to
                    .as_ref()
                    .and_then(|n| n.last())
                    .is_some_and(|n| n == "regclass")
                {
                    if let Some(N::AConst(c)) = node(&tc.arg) {
                        if let Some(pb::a_const::Val::Sval(s)) = &c.val {
                            return self.regclass_const(&s.sval).map(Bson::Int64);
                        }
                    }
                }
            }
            konst(e)
        };
        let mut flipped = false;
        let (side, value) = match (col(&a.lexpr), col(&a.rexpr)) {
            (Some(c), None) => (Some(c), konst(&a.rexpr)),
            (None, Some(c)) => {
                flipped = true;
                (Some(c), konst(&a.lexpr))
            }
            (Some(l), Some(r)) if l.0 != r.0 => {
                self.join_clause(opr, l, r);
                (None, None)
            }
            _ => (None, None),
        };
        if let Some((rel, att)) = side {
            let n = self.needs.entry(rel).or_default();
            n.quals.push((att, opr, value.is_some()));
            n.all.insert(att);
            if let Some(c) = coll {
                n.colls.push((att, opr, c));
            }
            if let (Some(_), Some(Bson::String(p))) = (pattern_operator(opr), &value) {
                n.patterns.push((att, opr, p.clone()));
            }
            let name = self
                .h
                .cr_operator(opr)
                .map(|o| o.name.clone())
                .unwrap_or_default();
            let range = match (name.as_str(), flipped) {
                ("<", false) | (">", true) => Some("<"),
                ("<=", false) | (">=", true) => Some("<="),
                (">", false) | ("<", true) => Some(">"),
                (">=", false) | ("<=", true) => Some(">="),
                _ => None,
            };
            match (name.as_str(), range, value) {
                ("=", _, Some(v)) => n.eq_consts.push((att, v)),
                (_, Some(r), Some(v)) => n.range_consts.push((att, r, v)),
                _ => {}
            }
        }
    }

    /// The parameterized scans `plan_rel` noted, as the nested loop runs
    /// them: one per row the outer `pg_class` scan returns, keyed by its
    /// oid, with the inner scan's own constants. Where the outer scan's
    /// rows are not known (`scan_rows`), the scan stays as planned: a scan
    /// of the whole index.
    fn param_scans(&mut self) {
        let noted = std::mem::take(&mut self.param_scans);
        for (at, rel, ix, other) in noted.into_iter().rev() {
            let Some(rows) = self.scan_rows.get(&other).cloned() else {
                continue;
            };
            let needs = self.needs.get(&rel.oid).cloned().unwrap_or_default();
            let Some(&lead) = ix.keys.first() else {
                continue;
            };
            let scans: Vec<Scan> = rows
                .iter()
                .map(|(oid, _, _)| {
                    let mut eq = needs.eq_consts.clone();
                    eq.push((lead, Bson::Int64(*oid)));
                    let n = self
                        .h
                        .cr_catalog_matches(&rel, &ix, &eq, &needs.range_consts);
                    Scan::Index(ix.oid, vec![K::O(*oid)], n)
                })
                .collect();
            if at < self.exec.len() {
                self.exec.splice(at..=at, scans);
            }
        }
    }

    /// A join clause between two relations' columns: its operator's merge
    /// join families (`check_mergejoinable`), the type cache's hashing for a
    /// Memoize (`check_memoizable`), each side's statistics (`eqjoinsel`);
    /// a merge-joinable one waits for the planner's `mergejoinscansel`.
    fn join_clause(&mut self, opr: i64, l: (i64, i64), r: (i64, i64)) {
        for (rel, att) in [l, r] {
            self.needs.entry(rel).or_default().all.insert(att);
            self.needs.entry(rel).or_default().joins.push(att);
        }
        if self.h.cr_operator(opr).is_some_and(|o| o.name == "=") {
            for ((rel, att), (other, oatt)) in [(l, r), (r, l)] {
                self.needs
                    .entry(rel)
                    .or_default()
                    .join_eqs
                    .push((att, other, oatt));
            }
        }
        if self.analyze_only {
            return;
        }
        let Some(o) = self.h.cr_operator(opr) else {
            return;
        };
        self.oper_oid(opr);
        self.mergejoinable(opr);
        let lt = self.type_cache(o.left, TC_HASHPROC | TC_EQ);
        if o.right != o.left {
            self.type_cache(o.right, TC_HASHPROC | TC_EQ);
        }
        let _ = lt;
        if o.canmerge {
            self.merge_clauses.push((opr, l, r));
        }
    }

    /// `mergejoinscansel`, as `initial_cost_mergejoin` asks it of a merge
    /// path's first merge clause sorted ascending (the pathkeys
    /// `select_outer_pathkeys_for_merge` builds, `BTLessStrategyNumber`):
    /// the clause's B-tree family's operators, each side's range from its
    /// statistics (`get_variable_range`), then the four `scalarineqsel`s of
    /// one side against the other's ends. `sort_inner_and_outer` costs a
    /// path with each clause first, and `cached_scansel` keeps the answer
    /// in the clause: once per clause.
    fn mergejoinscansel(&mut self, opr: i64, l: (i64, i64), r: (i64, i64), scope: &Scope) {
        let rel_of = |oid: i64| {
            scope
                .rels
                .iter()
                .find(|(_, r)| r.oid == oid)
                .map(|(_, r)| r.clone())
        };
        let (Some(lrel), Some(rrel)) = (rel_of(l.0), rel_of(r.0)) else {
            return;
        };
        // The pathkey's family: the first of the clause's merge families
        // (`get_mergejoin_opfamilies`, in AMOPOPID's order).
        let mut fams: Vec<cf::AmopFact> = builtin()
            .amop_rows
            .get(&opr)
            .map(|v| {
                v.iter()
                    .filter(|r| r.method == BTREE_AM && r.strategy == 3 && r.purpose == 's')
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        fams.sort_by_key(|r| r.family);
        let Some(m) = fams.first().cloned() else {
            return;
        };
        let fam = m.family;
        // `get_op_opfamily_properties`.
        self.search(
            Cache::AmopOpid,
            vec![K::O(opr), K::N("s".to_string()), K::O(fam)],
            |_| true,
        );
        let (lt, rt) = (m.left, m.right);
        let ltop = self.opfamily_member(fam, lt, rt, 1);
        let leop = self.opfamily_member(fam, lt, rt, 2);
        let (lsortop, rsortop, revltop, revleop) = if lt == rt {
            (ltop, ltop, ltop, leop)
        } else {
            (
                self.opfamily_member(fam, lt, lt, 1),
                self.opfamily_member(fam, rt, rt, 1),
                self.opfamily_member(fam, rt, lt, 1),
                self.opfamily_member(fam, rt, lt, 2),
            )
        };
        if [ltop, leop, lsortop, rsortop, revltop, revleop].contains(&0) {
            return;
        }
        let (Some(lvar), Some(rvar)) = (self.stat_var(&lrel, l.1), self.stat_var(&rrel, r.1))
        else {
            return;
        };
        // The clause's input collation: its columns'.
        let coll = lvar.coll;
        let Some((lmin, lmax)) = self.variable_range(&lvar, lsortop, coll) else {
            return;
        };
        let Some((rmin, rmax)) = self.variable_range(&rvar, rsortop, coll) else {
            return;
        };
        self.scalarineqsel(leop, &lvar, coll, &rmax);
        self.scalarineqsel(revleop, &rvar, coll, &lmax);
        self.scalarineqsel(ltop, &lvar, coll, &rmin);
        self.scalarineqsel(revltop, &rvar, coll, &lmin);
    }

    /// `examine_variable` of a plain column: its type, its collation and
    /// its `pg_statistic` row.
    fn stat_var(&mut self, rel: &Rel, att: i64) -> Option<StatVar> {
        let typ = rel.columns.iter().find(|c| c.0 == att)?.2;
        let mut coll = type_collation(self.h.cr_base_type(typ));
        // A catalog's collatable column is "C" (its `attcollation`).
        if rel.catalog && coll != 0 {
            coll = C_COLLATION;
        }
        let stats = if rel.stats.contains(&att) {
            self.h.cr_column_stats(rel.oid, att)
        } else {
            None
        };
        Some(StatVar {
            rel: rel.clone(),
            att,
            typ,
            coll,
            stats,
        })
    }

    /// `get_variable_range`: the column's least and greatest value by
    /// `sortop`, from its histogram (the one sorted by `sortop` in the
    /// collation, else any), and its most common values when they hold
    /// the histogram's ends or, with none, nearly every row.
    fn variable_range(&mut self, var: &StatVar, sortop: i64, coll: i64) -> Option<(Bson, Bson)> {
        let st = var.stats.as_ref()?;
        // `get_opcode`, then `get_typlenbyval`.
        self.oper_oid(sortop);
        self.type_oid(var.typ);
        let lt = |a: &Bson, b: &Bson| op_holds(sortop, a, b);
        let widen = |vals: &[Bson], range: &mut Option<(Bson, Bson)>| {
            for v in vals {
                match range {
                    None => *range = Some((v.clone(), v.clone())),
                    Some((lo, hi)) => {
                        if lt(v, lo) {
                            *lo = v.clone();
                        }
                        if lt(hi, v) {
                            *hi = v.clone();
                        }
                    }
                }
            }
        };
        let mut range = None;
        if let Some(h) = st.slot(STATISTIC_KIND_HISTOGRAM, sortop) {
            if h.coll == coll && !h.values.is_empty() {
                range = Some((h.values[0].clone(), h.values[h.values.len() - 1].clone()));
            }
        }
        if range.is_none() {
            if let Some(h) = st.slot(STATISTIC_KIND_HISTOGRAM, 0) {
                widen(&h.values, &mut range);
            }
        }
        if let Some(mcv) = st.slot(STATISTIC_KIND_MCV, 0) {
            let sumcommon: f64 = mcv.numbers.iter().sum();
            if range.is_some() || sumcommon + st.nullfrac > 0.99999 {
                widen(&mcv.values, &mut range);
            }
        }
        range
    }

    /// `scalarineqsel` of `var op constant`: the operator's function
    /// (`get_opcode`), then the histogram (`ineq_histogram_selectivity`),
    /// whose binary search asks the column's index for its actual ends
    /// when it reaches the first or last bin.
    fn scalarineqsel(&mut self, op: i64, var: &StatVar, coll: i64, konst: &Bson) {
        let Some(st) = var.stats.as_ref() else {
            return;
        };
        self.oper_oid(op);
        let Some(h) = st.slot(STATISTIC_KIND_HISTOGRAM, 0) else {
            return;
        };
        let n = h.values.len();
        if n <= 1 || h.coll != coll || !self.comparison_ops_are_compatible(h.op, op) {
            return;
        }
        let mut values = h.values.clone();
        let staop = h.op;
        if n == 2 {
            self.actual_variable_range(var, staop, coll, true, true, &mut values);
        }
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let probe = (lo + hi) / 2;
            if probe == 0 && n > 2 {
                self.actual_variable_range(var, staop, coll, true, false, &mut values);
            } else if probe == n - 1 && n > 2 {
                self.actual_variable_range(var, staop, coll, false, true, &mut values);
            }
            if op_holds(op, &values[probe], konst) {
                lo = probe + 1;
            } else {
                hi = probe;
            }
        }
    }

    /// `comparison_ops_are_compatible`: the same operator, or one of the
    /// first's B-tree or hash families holds the second
    /// (`op_in_opfamily`).
    fn comparison_ops_are_compatible(&mut self, op1: i64, op2: i64) -> bool {
        if op1 == op2 {
            return true;
        }
        self.amop_list(op1);
        let mut members: Vec<(char, i64, i64)> = builtin()
            .amop_rows
            .get(&op1)
            .map(|v| v.iter().map(|r| (r.purpose, r.family, r.method)).collect())
            .unwrap_or_default();
        members.sort();
        for (_, fam, method) in members {
            if method != BTREE_AM && method != HASH_AM {
                continue;
            }
            let found = builtin()
                .amop_by_opr
                .get(&op2)
                .is_some_and(|v| v.iter().any(|(p, f)| *p == 's' && *f == fam));
            self.search(
                Cache::AmopOpid,
                vec![K::O(op2), K::N("s".to_string()), K::O(fam)],
                |_| found,
            );
            if found {
                return true;
            }
        }
        false
    }

    /// `get_actual_variable_range`: the first B-tree of the relation
    /// (no predicate, its collation the clause's) whose leading column is
    /// the variable and whose family sorts by `sortop`, scanned from each
    /// end asked for to its first live entry
    /// (`get_actual_variable_endpoint`, an index-only read that visits the
    /// heap only off an all-visible block). The ends found replace the
    /// histogram's. A table's own index is not counted here, so its ends
    /// stay the histogram's.
    fn actual_variable_range(
        &mut self,
        var: &StatVar,
        sortop: i64,
        coll: i64,
        min: bool,
        max: bool,
        values: &mut [Bson],
    ) -> bool {
        for ix in var.rel.indexes.clone() {
            if ix.am != BTREE_AM || ix.keys.first() != Some(&var.att) || var.coll != coll {
                continue;
            }
            let Some(o) = ix.classes.first().and_then(|c| self.h.cr_opclass(*c)) else {
                continue;
            };
            // `get_op_opfamily_strategy`.
            let strategy = builtin()
                .amop_rows
                .get(&sortop)
                .and_then(|v| v.iter().find(|r| r.family == o.family && r.purpose == 's'))
                .map_or(0, |r| r.strategy);
            self.search(
                Cache::AmopOpid,
                vec![K::O(sortop), K::N("s".to_string()), K::O(o.family)],
                |_| strategy != 0,
            );
            if strategy != 1 && strategy != 5 {
                continue;
            }
            self.type_oid(var.typ);
            if !var.rel.catalog {
                return false;
            }
            let Some((least, greatest)) = self.h.cr_column_extremes(&var.rel, var.att) else {
                return false;
            };
            // In the sort operator's order: `>` sorts greatest first.
            let (first, last) = if strategy == 1 {
                (least, greatest)
            } else {
                (greatest, least)
            };
            let key = |v: &Bson| match v {
                Bson::String(s) => K::N(s.clone()),
                v => K::O(crate::bson_i64(v).unwrap_or_default()),
            };
            if min {
                self.exec
                    .push(Scan::IndexOnly(ix.oid, vec![key(&first)], 1));
                values[0] = first;
            }
            if max {
                self.exec.push(Scan::IndexOnly(ix.oid, vec![key(&last)], 1));
                let n = values.len();
                values[n - 1] = last;
            }
            return true;
        }
        false
    }

    /// `oper`: the exact match first, then the candidates.
    fn oper(&mut self, name: &[String], lt: i64, rt: i64) -> Option<cf::OperFact> {
        let (schema, opname) = match name {
            [n] => (None, n.clone()),
            [s, n] => (Some(s.clone()), n.clone()),
            _ => return None,
        };
        // `make_oper_cache_key` reads the search path (or the schema).
        let path = match &schema {
            Some(s) => vec![self.explicit_namespace(s)?],
            None => self.active_path(),
        };
        // `binary_oper_exact`.
        let (mut l, mut r) = (lt, rt);
        let mut was_unknown = false;
        if l == UNKNOWN && r != UNKNOWN {
            l = r;
            was_unknown = true;
        } else if r == UNKNOWN && l != UNKNOWN {
            r = l;
            was_unknown = true;
        }
        let exact = self.opername_get_oprid(&schema, &path, &opname, l, r);
        let found = match exact {
            Some(o) => Some(o),
            None => {
                if was_unknown {
                    self.ptype(l);
                }
                // `OpernameGetCandidates` and `oper_select_candidate`.
                let candidates: Vec<cf::OperFact> = self
                    .h
                    .cr_operators_named(&opname)
                    .into_iter()
                    .filter(|o| o.kind == 'b' && path.contains(&o.nsp))
                    .collect();
                let members: Vec<Key> = self
                    .h
                    .cr_operators_named(&opname)
                    .iter()
                    .map(|o| {
                        vec![
                            K::N(o.name.clone()),
                            K::O(o.left),
                            K::O(o.right),
                            K::O(o.nsp),
                        ]
                    })
                    .collect();
                if self.silent == 0 {
                    self.be.search_list(
                        &self.ct,
                        Cache::OperNameNsp,
                        vec![K::N(opname.clone())],
                        || members,
                    );
                }
                let cands: Vec<(i64, Vec<i64>)> = candidates
                    .iter()
                    .map(|o| (o.oid, vec![o.left, o.right]))
                    .collect();
                self.select_candidate(&[lt, rt], cands)
                    .and_then(|oid| candidates.into_iter().find(|o| o.oid == oid))
            }
        }?;
        self.oper_oid(found.oid);
        Some(found)
    }

    /// `OpernameGetOprid`.
    fn opername_get_oprid(
        &mut self,
        schema: &Option<String>,
        path: &[i64],
        name: &str,
        l: i64,
        r: i64,
    ) -> Option<cf::OperFact> {
        let all: Vec<cf::OperFact> = self
            .h
            .cr_operators_named(name)
            .into_iter()
            .filter(|o| o.left == l && o.right == r)
            .collect();
        if schema.is_some() {
            let nsp = path[0];
            let hit = all.iter().find(|o| o.nsp == nsp).cloned();
            self.search(
                Cache::OperNameNsp,
                vec![K::N(name.to_string()), K::O(l), K::O(r), K::O(nsp)],
                |_| hit.is_some(),
            );
            return hit;
        }
        let members: Vec<Key> = all
            .iter()
            .map(|o| vec![K::N(o.name.clone()), K::O(l), K::O(r), K::O(o.nsp)])
            .collect();
        if self.silent == 0 {
            self.be.search_list(
                &self.ct,
                Cache::OperNameNsp,
                vec![K::N(name.to_string()), K::O(l), K::O(r)],
                || members,
            );
        }
        path.iter()
            .find_map(|nsp| all.iter().find(|o| o.nsp == *nsp).cloned())
    }

    /// A function call: `ParseFuncOrColumn` / `func_get_detail`.
    fn func_call(&mut self, f: &pb::FuncCall, scope: &Scope, in_target: bool) -> i64 {
        let names = names_of(&f.funcname);
        let args: Vec<i64> = f
            .args
            .iter()
            .map(|a| {
                a.node
                    .as_ref()
                    .map_or(UNKNOWN, |n| self.expr(n, scope, in_target))
            })
            .collect();
        let argv: Vec<i64> = if f.agg_star { Vec::new() } else { args.clone() };
        let best = self.parser(|m| m.resolve_function(&names, &argv));
        let Some(p) = best else {
            return UNKNOWN;
        };
        self.proc_oid(p.oid);
        if p.kind == 'a' {
            self.aggs += 1;
            // `transformAggregateCall`, and the planner's
            // `get_agg_clause_costs`: the aggregate's row, its transition
            // and final functions' costs, its state type's width.
            self.search(Cache::AggFnoid, vec![K::O(p.oid)], |_| true);
            let parts = builtin().aggregates.get(&p.oid).copied();
            if let Some((trans, fin, ttype)) = parts.filter(|_| !self.analyze_only) {
                self.proc_oid(trans);
                self.proc_oid(fin);
                self.type_oid(ttype);
            }
        }
        for (a, d) in argv.iter().zip(p.args.iter()) {
            self.coerce(*a, *d, COERCION_IMPLICIT);
        }
        self.ptype(p.ret);
        // `pg_table_is_visible(c.oid)` restricting a scan of `pg_class`:
        // the executor calls it on each row the scan's other quals pass.
        if !in_target && p.oid == TABLE_IS_VISIBLE {
            if let [arg] = f.args.as_slice() {
                if let Some(N::ColumnRef(c)) = arg.node.as_ref() {
                    let names = names_of(&c.fields);
                    let rel = scope
                        .rels
                        .iter()
                        .find(|(alias, _)| names.len() < 2 || names[names.len() - 2] == *alias);
                    if let (Some("oid"), Some((_, rel))) = (names.last().map(String::as_str), rel) {
                        if rel.oid == RELATION_RELATION {
                            self.needs.entry(rel.oid).or_default().visible = true;
                        }
                    }
                }
            }
        }
        // A SQL function's body is parsed when the planner inlines it, or
        // when the executor first calls it.
        let body = if self.analyze_only
            || self.active_fns.contains(&p.oid)
            || self.active_fns.len() > 16
        {
            None
        } else {
            self.h.cr_sql_function_body(p.oid)
        };
        if let Some((body, params)) = body {
            self.active_fns.push(p.oid);
            let saved = std::mem::replace(&mut self.params, params);
            if let Ok(parsed) = pg_query::parse(&body) {
                for raw in &parsed.protobuf.stmts {
                    if let Some(s) = raw.stmt.as_ref().and_then(|s| s.node.as_ref()) {
                        let saved_needs = std::mem::take(&mut self.needs);
                        self.statement_in_function(s);
                        self.needs = saved_needs;
                    }
                }
            }
            self.params = saved;
            self.active_fns.pop();
        }
        p.ret
    }

    /// `func_get_detail`: the function the name and argument types select,
    /// with the catalog reads its search makes.
    fn resolve_function(&mut self, names: &[String], argv: &[i64]) -> Option<cf::ProcFact> {
        let (schema, name) = match names {
            [n] => (None, n.clone()),
            [s, n] => (Some(s.clone()), n.clone()),
            _ => return None,
        };
        let path = match &schema {
            Some(s) => vec![self.explicit_namespace(s)?],
            None => self.active_path(),
        };
        let all = self.function_candidates(&name);
        let nargs = argv.len();
        let candidates: Vec<cf::ProcFact> = all
            .into_iter()
            .filter(|p| path.contains(&p.nsp))
            .filter(|p| {
                p.nargs == nargs
                    || (p.variadic != 0 && nargs + 1 >= p.nargs)
                    || (nargs < p.nargs && p.nargs - nargs <= p.ndefaults)
            })
            .collect();
        let exact = candidates
            .iter()
            .find(|p| p.args.len() == argv.len() && p.args == argv)
            .cloned();
        let best = match exact {
            Some(p) => Some(p),
            None => {
                if argv.len() == 1 && schema.is_none() {
                    // `FuncNameAsType`: is the name a type's?
                    for nsp in path.clone() {
                        let oid = self.h.cr_type_in(nsp, &name);
                        self.search(
                            Cache::TypeNameNsp,
                            vec![K::N(name.clone()), K::O(nsp)],
                            |_| oid.is_some(),
                        );
                        if oid.is_some() {
                            break;
                        }
                    }
                }
                let cands: Vec<(i64, Vec<i64>)> = candidates
                    .iter()
                    .filter(|p| p.args.len() == argv.len())
                    .map(|p| (p.oid, p.args.clone()))
                    .collect();
                self.select_candidate(argv, cands)
                    .and_then(|oid| candidates.iter().find(|p| p.oid == oid).cloned())
            }
        };
        best
    }

    /// `FuncnameGetCandidates`: every function of the name, one list
    /// search of `PROCNAMEARGSNSP`.
    fn function_candidates(&mut self, name: &str) -> Vec<cf::ProcFact> {
        let all = self.functions_named(name);
        let members: Vec<Key> = all
            .iter()
            .map(|p| {
                vec![
                    K::N(p.name.clone()),
                    K::N(
                        p.args
                            .iter()
                            .map(i64::to_string)
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                    K::O(p.nsp),
                ]
            })
            .collect();
        if self.silent == 0 {
            self.be.search_list(
                &self.ct,
                Cache::ProcNameArgsNsp,
                vec![K::N(name.to_string())],
                || members,
            );
        }
        all
    }

    /// The oid `regclassin` makes of `text`, looked up silently: the cast
    /// itself counted its lookups (`reg_input`).
    fn regclass_const(&mut self, text: &str) -> Option<i64> {
        let text = text.trim();
        if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
            return text.parse().ok();
        }
        let names = qualified_names(text)?;
        self.silent += 1;
        let spaces = match names.as_slice() {
            [_] => self.active_path(),
            [s, _] => self.h.cr_namespace_oid(s).into_iter().collect(),
            _ => Vec::new(),
        };
        let name = names.last()?;
        let oid = spaces
            .into_iter()
            .find_map(|nsp| self.rel_in(nsp, name).map(|r| r.oid));
        self.silent -= 1;
        oid
    }

    /// The name lookups of a reg* type's input function on `text`
    /// (`regclassin`, `regtypein`, `regprocin`, `regnamespacein` in
    /// `regproc.c`); an all-digits string is an oid and looks nothing up.
    fn reg_input(&mut self, typ: i64, text: &str) {
        let text = text.trim();
        if text.is_empty() || text == "-" || text.bytes().all(|b| b.is_ascii_digit()) {
            return;
        }
        match typ {
            REGCLASS => {
                // `makeRangeVarFromNameList` + `RangeVarGetRelid(NoLock)`.
                let Some(names) = qualified_names(text) else {
                    return;
                };
                let (schema, name) = match names.as_slice() {
                    [n] => (None, n.clone()),
                    [s, n] => (Some(s.clone()), n.clone()),
                    _ => return,
                };
                let spaces = match schema {
                    Some(s) => match self.explicit_namespace(&s) {
                        Some(n) => vec![n],
                        None => return,
                    },
                    None => self.active_path(),
                };
                for nsp in spaces {
                    let rel = self.rel_in(nsp, &name);
                    let key = vec![K::N(name.clone()), K::O(nsp)];
                    self.search(Cache::RelNameNsp, key, |_| rel.is_some());
                    if rel.is_some() {
                        return;
                    }
                }
            }
            REGPROC => {
                // `stringToQualifiedNameList`, then `FuncnameGetCandidates`.
                let Some(names) = qualified_names(text) else {
                    return;
                };
                let name = match names.as_slice() {
                    [n] => n.clone(),
                    [s, n] => {
                        if self.explicit_namespace(s).is_none() {
                            return;
                        }
                        n.clone()
                    }
                    _ => return,
                };
                self.function_candidates(&name);
            }
            REGNAMESPACE => {
                // `get_namespace_oid`: no permission check.
                let Some(names) = qualified_names(text) else {
                    return;
                };
                if let [n] = names.as_slice() {
                    let oid = self.h.cr_namespace_oid(n);
                    self.search(Cache::NamespaceName, vec![K::N(n.clone())], |_| {
                        oid.is_some()
                    });
                }
            }
            REGTYPE => {
                // `parseTypeString`: the string parsed as a cast's type.
                let Ok(parsed) = pg_query::parse(&format!("SELECT NULL::{text}")) else {
                    return;
                };
                let tn = parsed.protobuf.stmts.first().and_then(|st| {
                    let Some(N::SelectStmt(sel)) = st.stmt.as_ref()?.node.as_ref() else {
                        return None;
                    };
                    let Some(N::ResTarget(rt)) = sel.target_list.first()?.node.as_ref() else {
                        return None;
                    };
                    let Some(N::TypeCast(tc)) = node(&rt.val) else {
                        return None;
                    };
                    tc.type_name.clone()
                });
                if let Some(tn) = tn {
                    self.parser(|m| m.type_name(&tn));
                }
            }
            _ => {}
        }
    }

    /// A SQL function's body: analysed and planned, its result not sent.
    fn statement_in_function(&mut self, s: &N) {
        if let N::SelectStmt(sel) = s {
            if sel.from_clause.is_empty() {
                for t in &sel.target_list {
                    if let Some(N::ResTarget(rt)) = t.node.as_ref() {
                        if let Some(v) = node(&rt.val) {
                            self.expr(v, &Scope::default(), true);
                        }
                    }
                }
                return;
            }
            self.select(sel, false);
        }
    }

    /// `func_match_argtypes` and `func_select_candidate`: the candidate the
    /// arguments select, looking up what the heuristics look up.
    fn select_candidate(&mut self, input: &[i64], cands: Vec<(i64, Vec<i64>)>) -> Option<i64> {
        // `can_coerce_type` against each.
        let mut ok = Vec::new();
        for (oid, args) in cands {
            if self.can_coerce(input, &args) {
                ok.push((oid, args));
            }
        }
        if ok.len() <= 1 {
            return ok.first().map(|c| c.0);
        }
        let nargs = input.len();
        let mut base = Vec::new();
        let mut nunknowns = 0;
        for t in input {
            if *t == UNKNOWN {
                base.push(UNKNOWN);
                nunknowns += 1;
            } else {
                self.ptype(*t);
                base.push(self.h.cr_base_type(*t));
            }
        }
        // Most exact matches.
        let keep = |cands: &Vec<(i64, Vec<i64>)>, score: &dyn Fn(&Vec<i64>) -> usize| {
            let best = cands.iter().map(|c| score(&c.1)).max().unwrap_or(0);
            cands
                .iter()
                .filter(|c| score(&c.1) == best)
                .cloned()
                .collect::<Vec<_>>()
        };
        let exact = |args: &Vec<i64>| {
            (0..nargs)
                .filter(|i| base[*i] != UNKNOWN && args[*i] == base[*i])
                .count()
        };
        let mut c = keep(&ok, &exact);
        if c.len() == 1 {
            return Some(c[0].0);
        }
        // Preferred types in the input's category.
        let cats: Vec<char> = base.iter().map(|t| self.category(*t).0).collect();
        let mut prefs: HashMap<i64, (char, bool)> = HashMap::new();
        for (_, args) in &c {
            for (i, a) in args.iter().enumerate() {
                if base[i] != UNKNOWN {
                    let cp = self.category(*a);
                    prefs.insert(*a, cp);
                }
            }
        }
        let preferred = |args: &Vec<i64>| {
            (0..nargs)
                .filter(|i| {
                    base[*i] != UNKNOWN
                        && (args[*i] == base[*i]
                            || prefs
                                .get(&args[*i])
                                .is_some_and(|(cat, pref)| *pref && *cat == cats[*i]))
                })
                .count()
        };
        c = keep(&c, &preferred);
        if c.len() == 1 || nunknowns == 0 {
            return (c.len() == 1).then(|| c[0].0);
        }
        // The unknown inputs' categories.
        let mut slot: Vec<Option<(char, bool)>> = vec![None; nargs];
        let mut resolved = true;
        for i in 0..nargs {
            if base[i] != UNKNOWN {
                continue;
            }
            let mut cat: Option<(char, bool)> = None;
            let mut conflict = false;
            for (_, args) in &c {
                let (ccat, cpref) = self.category(args[i]);
                match cat {
                    None => cat = Some((ccat, cpref)),
                    Some((sc, sp)) if sc == ccat => cat = Some((sc, sp || cpref)),
                    Some(_) if ccat == 'S' => cat = Some((ccat, cpref)),
                    Some(_) => conflict = true,
                }
            }
            if conflict && cat.map(|c| c.0) != Some('S') {
                resolved = false;
                break;
            }
            slot[i] = cat;
        }
        if resolved {
            let mut kept = Vec::new();
            for cand in &c {
                let mut keepit = true;
                for i in 0..nargs {
                    if base[i] != UNKNOWN {
                        continue;
                    }
                    let (ccat, cpref) = self.category(cand.1[i]);
                    let (scat, spref) = slot[i].unwrap_or((' ', false));
                    if ccat != scat || (spref && !cpref) {
                        keepit = false;
                        break;
                    }
                }
                if keepit {
                    kept.push(cand.clone());
                }
            }
            if !kept.is_empty() {
                c = kept;
            }
            if c.len() == 1 {
                return Some(c[0].0);
            }
        }
        // Last gasp: the known type for the unknowns.
        if nunknowns < nargs {
            let known: HashSet<i64> = base.iter().copied().filter(|t| *t != UNKNOWN).collect();
            if known.len() == 1 {
                let k = *known.iter().next().unwrap_or(&0);
                let full: Vec<i64> = vec![k; nargs];
                let m: Vec<_> = c
                    .iter()
                    .filter(|cand| self_coercible(&full, &cand.1))
                    .cloned()
                    .collect();
                if m.len() == 1 {
                    return Some(m[0].0);
                }
            }
        }
        None
    }

    /// `get_type_category_preferred`.
    fn category(&mut self, t: i64) -> (char, bool) {
        self.ptype(t);
        self.h.cr_type_category(t)
    }

    /// `can_coerce_type`, implicitly.
    fn can_coerce(&mut self, input: &[i64], target: &[i64]) -> bool {
        if input.len() != target.len() {
            return false;
        }
        for (i, t) in input.iter().zip(target) {
            if i == t || *t == cf::ANY || cf::is_polymorphic(*t) || *i == UNKNOWN {
                continue;
            }
            if !self.coercion_pathway(*t, *i, COERCION_IMPLICIT) {
                return false;
            }
        }
        true
    }

    /// `find_coercion_pathway`: the base types, then `pg_cast`, in the
    /// coercion context `ccontext` ([`COERCION_IMPLICIT`],
    /// [`COERCION_ASSIGNMENT`] or [`COERCION_EXPLICIT`]).
    fn coercion_pathway(&mut self, target: i64, source: i64, ccontext: u8) -> bool {
        self.ptype(target);
        self.ptype(source);
        let t = self.h.cr_base_type(target);
        let s = self.h.cr_base_type(source);
        if s == t {
            return true;
        }
        let cast = self.h.cr_cast(s, t);
        self.search(Cache::CastSourceTarget, vec![K::O(s), K::O(t)], |_| {
            cast.is_some()
        });
        match cast {
            Some((_, context, _)) => {
                let needs = match context {
                    'i' => COERCION_IMPLICIT,
                    'a' => COERCION_ASSIGNMENT,
                    _ => COERCION_EXPLICIT,
                };
                ccontext >= needs
            }
            // CoerceViaIO to a string type in an assignment or explicit
            // cast, from one only in an explicit cast; an implicit
            // coercion has no I/O path, so the category is not asked.
            None => {
                (ccontext >= COERCION_ASSIGNMENT && self.category(t).0 == 'S')
                    || (ccontext >= COERCION_EXPLICIT && self.category(s).0 == 'S')
            }
        }
    }

    /// The planner's reads of a `CoerceViaIO` (a cast with no `pg_cast`
    /// entry between two typed values): `eval_const_expressions` fetches
    /// the source type's output function and the target's input function
    /// (`simplify_function`). Over a constant, an immutable output function
    /// folds to a `cstring` constant; when the input function cannot fold
    /// (stable, as the reg* and date/time ones are), the rebuilt
    /// `CoerceViaIO` reads from that `cstring`, so `cost_qual_eval` looks up
    /// `cstring`'s output function as well (traced on PostgreSQL 15.19:
    /// `add_function_cost` of `cstring_out` for `'now'::text::regproc`).
    fn io_coercion(&mut self, input: i64, target: i64, constant: bool) {
        if input == UNKNOWN || input == target || target == 0 || input == 0 {
            return;
        }
        let (s, t) = (self.h.cr_base_type(input), self.h.cr_base_type(target));
        if s == t || self.h.cr_cast(s, t).is_some() {
            return;
        }
        let b = builtin();
        let (Some(out), Some(inp)) = (b.types.get(&input), b.types.get(&target)) else {
            return;
        };
        let (outfunc, infunc) = (out.output, inp.input);
        if outfunc == 0 || infunc == 0 {
            return;
        }
        self.ptype(input);
        self.proc_oid(outfunc);
        self.ptype(target);
        self.proc_oid(infunc);
        let immutable = |f: i64| b.procs.get(&f).is_some_and(|p| p.volatile == 'i');
        if constant && immutable(outfunc) && !immutable(infunc) {
            self.ptype(CSTRING);
            if let Some(c) = b.types.get(&CSTRING) {
                self.proc_oid(c.output);
            }
        }
    }

    /// `coerce_type`: an untyped literal takes the target's input function;
    /// anything else goes through `pg_cast`.
    fn coerce(&mut self, input: i64, target: i64, ccontext: u8) {
        if input == target || target == cf::ANY || cf::is_polymorphic(target) || target == 0 {
            return;
        }
        if input == UNKNOWN {
            self.ptype(target);
            return;
        }
        if self.parser(|m| m.coercion_pathway(target, input, ccontext)) {
            if let Some((func, _, _)) = self.h.cr_cast(input, target) {
                if func != 0 {
                    // `build_coercion_expression`.
                    self.proc_oid(func);
                }
            }
            // The coercion node's type, for its collation.
            self.ptype(target);
        }
    }
}

/// A constant the planner folds: a literal, or casts of one.
fn is_constant(n: &N) -> bool {
    match n {
        N::AConst(c) => c.val.is_some(),
        N::TypeCast(tc) => node(&tc.arg).is_some_and(is_constant),
        _ => false,
    }
}

/// A string constant, seen through casts to a string type
/// (`'now'::text::regproc`).
fn string_literal(n: &N) -> Option<String> {
    match n {
        N::AConst(c) => match c.val.as_ref()? {
            pb::a_const::Val::Sval(s) => Some(s.sval.clone()),
            _ => None,
        },
        N::TypeCast(tc) => {
            let names = names_of(&tc.type_name.as_ref()?.names);
            match names.last().map(String::as_str) {
                Some("text" | "varchar" | "bpchar" | "name") => string_literal(node(&tc.arg)?),
                _ => None,
            }
        }
        _ => None,
    }
}

/// `stringToQualifiedNameList`: dotted identifiers, an unquoted one
/// folded to lower case, a quoted one kept as written.
fn qualified_names(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    loop {
        let mut cur = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            loop {
                match chars.next()? {
                    '"' if chars.peek() == Some(&'"') => {
                        chars.next();
                        cur.push('"');
                    }
                    '"' => break,
                    c => cur.push(c),
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == '.' || c.is_whitespace() {
                    break;
                }
                cur.extend(c.to_lowercase());
                chars.next();
            }
        }
        if cur.is_empty() {
            return None;
        }
        out.push(cur);
        match chars.next() {
            None => return Some(out),
            Some('.') => {}
            Some(_) => return None,
        }
    }
}

const REGPROC: i64 = 24;
const CSTRING: i64 = 2275;
const REGCLASS: i64 = 2205;
const REGTYPE: i64 = 2206;
const REGNAMESPACE: i64 = 4089;

fn self_coercible(input: &[i64], target: &[i64]) -> bool {
    input
        .iter()
        .zip(target)
        .all(|(i, t)| i == t || cf::is_polymorphic(*t) || *t == cf::ANY)
}

/// `C_COLLATION_OID` and `DEFAULT_COLLATION_OID`.
const C_COLLATION: i64 = 950;
const DEFAULT_COLLATION: i64 = 100;
/// The database encoding (`GetDatabaseEncoding`): UTF8.
const DATABASE_ENCODING: i64 = 6;

/// `pg_statistic`'s slot kinds (`STATISTIC_KIND_*`).
const STATISTIC_KIND_MCV: i64 = 1;
const STATISTIC_KIND_HISTOGRAM: i64 = 2;

/// One `pg_statistic` slot: `stakindN`, `staopN`, `stacollN`,
/// `stanumbersN`, `stavaluesN`.
#[derive(Debug, Clone)]
pub(crate) struct StatSlot {
    pub kind: i64,
    pub op: i64,
    pub coll: i64,
    pub numbers: Vec<f64>,
    pub values: Vec<Bson>,
}

/// A column's `pg_statistic` row, as the planner reads it.
#[derive(Debug, Clone)]
pub(crate) struct ColumnStats {
    pub nullfrac: f64,
    pub slots: Vec<StatSlot>,
}

impl ColumnStats {
    /// `get_attstatsslot`: the first slot of the kind (and, unless 0, the
    /// operator).
    fn slot(&self, kind: i64, op: i64) -> Option<&StatSlot> {
        self.slots
            .iter()
            .find(|s| s.kind == kind && (op == 0 || s.op == op))
    }
}

/// `examine_variable`'s answer for one column.
#[derive(Debug, Clone)]
struct StatVar {
    rel: Rel,
    att: i64,
    typ: i64,
    coll: i64,
    stats: Option<ColumnStats>,
}

/// A number's value as a double.
fn num_f64(v: &Bson) -> Option<f64> {
    match v {
        Bson::Double(f) => Some(*f),
        v => crate::bson_i64(v).map(|n| n as f64),
    }
}

/// Two statistics values compared as their type's B-tree does under "C":
/// numbers by value, strings by their bytes.
fn compare_values(a: &Bson, b: &Bson) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Bson::String(x), Bson::String(y)) => Some(x.as_bytes().cmp(y.as_bytes())),
        (Bson::Boolean(x), Bson::Boolean(y)) => Some(x.cmp(y)),
        (Bson::Double(x), _) => x.partial_cmp(&num_f64(b)?),
        (_, Bson::Double(y)) => num_f64(a)?.partial_cmp(y),
        _ => Some(crate::bson_i64(a)?.cmp(&crate::bson_i64(b)?)),
    }
}

/// Whether the B-tree comparison operator `op` holds of `a op b`, by its
/// strategy in its family (`<`, `<=`, `=`, `>=`, `>`).
fn op_holds(op: i64, a: &Bson, b: &Bson) -> bool {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let strategy = builtin()
        .amop_rows
        .get(&op)
        .and_then(|v| v.iter().find(|r| r.method == BTREE_AM && r.purpose == 's'))
        .map_or(0, |r| r.strategy);
    let Some(o) = compare_values(a, b) else {
        return false;
    };
    match strategy {
        1 => o == Less,
        2 => o != Greater,
        3 => o == Equal,
        4 => o != Less,
        5 => o == Greater,
        _ => false,
    }
}

/// `typcollation` of a base type: `name` sorts by "C", the string types by
/// the database's default, every other type has none.
fn type_collation(base: i64) -> i64 {
    match base {
        19 => C_COLLATION,
        25 | 1042 | 1043 => DEFAULT_COLLATION,
        _ => 0,
    }
}

/// A pattern-match operator whose function has `like_regex_support`
/// (`like_support.c`): the case-sensitive LIKE and regular-expression
/// operators, whose fixed prefix the model reads, and the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatternOp {
    Like,
    Regex,
    /// ILIKE, `~*` and `^@`: their prefixes are not walked.
    Other,
}

fn pattern_operator(opr: i64) -> Option<PatternOp> {
    match opr {
        1207 | 1209 | 1211 | 2016 => Some(PatternOp::Like),
        639 | 641 | 1055 => Some(PatternOp::Regex),
        1226 | 1228 | 1234 | 1625 | 1627 | 1629 | 3877 => Some(PatternOp::Other),
        _ => None,
    }
}

/// `Pattern_Prefix_Status`, with the exact match's string.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Prefix {
    None,
    Partial,
    Exact(String),
}

/// `pattern_fixed_prefix`: `like_fixed_prefix` for LIKE, and for a regular
/// expression what `pg_regprefix` finds in the anchored literal patterns
/// clients write (`^(name)$`, `^name`); a pattern of any other shape is
/// taken to have no fixed prefix.
fn fixed_prefix(op: PatternOp, patt: &str) -> Prefix {
    match op {
        PatternOp::Like => {
            let b = patt.as_bytes();
            let mut out = Vec::new();
            let mut pos = 0;
            while pos < b.len() {
                if b[pos] == b'%' || b[pos] == b'_' {
                    break;
                }
                if b[pos] == b'\\' {
                    pos += 1;
                    if pos >= b.len() {
                        break;
                    }
                }
                out.push(b[pos]);
                pos += 1;
            }
            if pos == b.len() {
                Prefix::Exact(String::from_utf8_lossy(&out).into_owned())
            } else if !out.is_empty() {
                Prefix::Partial
            } else {
                Prefix::None
            }
        }
        PatternOp::Regex => regex_prefix(patt),
        PatternOp::Other => Prefix::None,
    }
}

fn regex_prefix(patt: &str) -> Prefix {
    let Some(mut body) = patt.strip_prefix('^') else {
        return Prefix::None;
    };
    let anchored = body.ends_with('$') && !body.ends_with("\\$");
    if anchored {
        body = &body[..body.len() - 1];
    }
    // A group around the whole of it.
    while body.starts_with('(') && !body.starts_with("(?") && body.ends_with(')') {
        let inner = &body[1..body.len() - 1];
        let mut depth = 0i32;
        let balanced = inner.chars().all(|c| {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            depth >= 0
        }) && depth == 0;
        if !balanced {
            break;
        }
        body = inner;
    }
    // An alternation at the top: no prefix all branches share is taken.
    let mut depth = 0i32;
    let mut escaped = false;
    for c in body.chars() {
        match (escaped, c) {
            (true, _) => escaped = false,
            (false, '\\') => escaped = true,
            (false, '(') => depth += 1,
            (false, ')') => depth -= 1,
            (false, '|') if depth == 0 => return Prefix::None,
            _ => {}
        }
    }
    let mut out = String::new();
    let mut chars = body.chars().peekable();
    let mut whole = true;
    while let Some(c) = chars.next() {
        let lit = match c {
            '\\' => match chars.peek() {
                Some(n) if !n.is_ascii_alphanumeric() => chars.next(),
                _ => None,
            },
            '^' | '$' | '.' | '[' | ']' | '(' | ')' | '|' | '*' | '+' | '?' | '{' | '}' => None,
            c => Some(c),
        };
        match lit {
            Some(l) => out.push(l),
            None => {
                whole = false;
                break;
            }
        }
    }
    if whole && anchored && !out.is_empty() {
        Prefix::Exact(out)
    } else if !out.is_empty() {
        Prefix::Partial
    } else {
        Prefix::None
    }
}

/// `match_pattern_prefix` / `patternsel_common`: the equality operator an
/// exact match becomes, by the pattern's left type.
fn pattern_equality(left: i64) -> Option<i64> {
    match left {
        19 => Some(254),
        25 => Some(98),
        1042 => Some(1054),
        17 => Some(1955),
        _ => None,
    }
}

/// A catalog index as the model reads it.
fn catalog_index(oid: i64) -> Option<Index> {
    let ix = builtin().indexes.get(&oid)?;
    let rel = builtin().relations.get(&oid)?;
    Some(Index {
        oid,
        natts: ix.natts,
        keys: ix.keys.clone(),
        classes: ix.classes.clone(),
        am: rel.relam,
        in_init_file: rel.in_init_file,
        unique: ix.unique,
        ..Index::default()
    })
}

// ---------------------------------------------------------------- the facts

impl PgHandler {
    pub(crate) fn cr_current_user(&self) -> String {
        self.session_user_name()
    }

    fn virtual_rows_for(&self, name: &str) -> Option<crate::CatalogRows> {
        // Uncached: the statement's own read of the catalog, in its
        // transaction, must not find rows read before it began.
        self.catalog_rows(name)
    }

    fn catalog_def(&self, name: &str) -> Option<secantus_pgcatalog::TableDef> {
        Self::virtual_table(name)
    }

    pub(crate) fn cr_is_superuser(&self, user: &str) -> bool {
        self.is_superuser(user)
    }

    pub(crate) fn cr_search_path_setting(&self) -> String {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("search_path")
            .cloned()
            .unwrap_or_else(|| "\"$user\", public".to_string())
    }

    /// A schema's oid by name.
    pub(crate) fn cr_namespace_oid(&self, name: &str) -> Option<i64> {
        match name {
            "pg_catalog" => return Some(PG_CATALOG),
            "public" => return Some(PUBLIC),
            "pg_toast" => return Some(99),
            "information_schema" => {
                return Some(secantus_pgplan::initdb::information_schema_namespace())
            }
            _ => {}
        }
        if !secantus_pgplan::schemas::schema_exists(name) {
            return None;
        }
        self.namespaces()
            .into_iter()
            .find(|(n, _)| n == name)
            .map(|(_, o)| o)
    }

    /// `pg_namespace`'s rows' oids in its heap's order, where it holds
    /// `initdb`'s rows and no other: the order `initdb` left them in
    /// ([`crate::catalog_heap::initdb_namespace_order`]). A schema created
    /// since is not placed in the heap (RP-291), so its row's place, and
    /// what a scan reads before it, is not known.
    pub(crate) fn cr_namespace_heap_order(&self) -> Option<&'static [i64]> {
        let def = self.catalog_def("pg_namespace")?;
        let field = def.field_of("oid")?;
        let rows = self.catalog_rows_keyed("pg_namespace", None)?;
        let mut oids: Vec<i64> = rows
            .iter()
            .filter_map(|r| r.get(&field).and_then(crate::bson_i64))
            .collect();
        oids.sort_unstable();
        let order = &crate::catalog_heap::initdb_namespace_order()[..];
        let mut initdb = order.to_vec();
        initdb.sort_unstable();
        (oids == initdb).then_some(order)
    }

    /// The four `ApplySetting` scans' rows: (database, role), (0, role),
    /// (database, 0), (0, 0).
    pub(crate) fn cr_role_settings(&self, db: i64, role: i64) -> Vec<i64> {
        let Some(def) = Self::virtual_table("pg_db_role_setting") else {
            return vec![0; 4];
        };
        let rows = self.system_catalog_rows("pg_db_role_setting", &def);
        let field = |n: &str| def.field_of(n).unwrap_or_default();
        let (fd, fr) = (field("setdatabase"), field("setrole"));
        let count = |d: i64, r: i64| {
            rows.iter()
                .filter(|row| {
                    row.get(&fd).and_then(crate::bson_i64) == Some(d)
                        && row.get(&fr).and_then(crate::bson_i64) == Some(r)
                })
                .count() as i64
        };
        vec![count(db, role), count(0, role), count(db, 0), count(0, 0)]
    }

    /// A catalog relation by oid.
    pub(crate) fn cr_catalog(&self, oid: i64) -> Option<Rel> {
        let c = builtin().relations.get(&oid)?;
        let mut rel = Rel {
            oid,
            name: c.name.clone(),
            nsp: if c.nsp == "pg_catalog" {
                PG_CATALOG
            } else {
                self.cr_namespace_oid(&c.nsp).unwrap_or(0)
            },
            kind: c.kind,
            catalog: true,
            in_init_file: c.in_init_file,
            natts: c.natts,
            measured: c.analyzed,
            tablespace: c.tablespace,
            ..Rel::default()
        };
        if let Some(cols) = crate::catalog_meta::system_relation_columns(&c.name) {
            rel.columns = cols
                .into_iter()
                .enumerate()
                .map(|(i, (n, t, _))| (i as i64 + 1, n, t))
                .collect();
        }
        if c.has_stats {
            rel.stats = rel.columns.iter().map(|c| c.0).collect();
        }
        rel.indexes = builtin()
            .indexes_of
            .get(&oid)
            .map(|v| v.iter().filter_map(|i| catalog_index(*i)).collect())
            .unwrap_or_default();
        Some(rel)
    }

    /// The relation `name` in schema `nsp`.
    pub(crate) fn cr_relation_in(&self, nsp: i64, name: &str) -> Option<Rel> {
        let b = builtin();
        if nsp == PG_CATALOG {
            let oid = *b
                .relation_by_name
                .get(&("pg_catalog".to_string(), name.to_string()))?;
            return self.cr_catalog(oid);
        }
        if nsp == secantus_pgplan::initdb::information_schema_namespace() {
            let oid = *b
                .relation_by_name
                .get(&("information_schema".to_string(), name.to_string()))?;
            return self.cr_catalog(oid);
        }
        let schema = if nsp == PUBLIC {
            "public".to_string()
        } else {
            self.namespaces()
                .into_iter()
                .find(|(_, o)| *o == nsp)
                .map(|(n, _)| n)?
        };
        let key = if schema == "public" {
            name.to_string()
        } else {
            format!("{schema}.{name}")
        };
        if let Some(view) = self.cr_view(&key, name, nsp) {
            return Some(view);
        }
        let defs = self.shared_table_defs().ok()?;
        if let Some(def) = self.table_def_named(&defs, &key) {
            let oid = self.relation_oid(&key)?;
            let mut columns = Vec::new();
            for (i, c) in def.columns.iter().enumerate() {
                let typ = self.cr_type_named(&c.pg_type);
                columns.push((i64::from(def.attnum(i)), c.name.clone(), typ));
            }
            let natts = (def.columns.len() + def.dropped_attnums().len()) as i64;
            let relstats = self.relstats(&key);
            let pages = relstats
                .as_ref()
                .and_then(|d| d.get("relpages").and_then(crate::bson_i64))
                .unwrap_or(0);
            let tuples = relstats
                .as_ref()
                .and_then(|d| match d.get("reltuples") {
                    Some(Bson::Double(f)) => Some(*f),
                    Some(v) => crate::bson_i64(v).map(|n| n as f64),
                    None => None,
                })
                .unwrap_or(-1.0);
            let stats: HashSet<i64> = relstats
                .as_ref()
                .and_then(|d| d.get_document("columns").ok())
                .map(|cols| {
                    columns
                        .iter()
                        .filter(|(_, n, _)| {
                            def.column(n).is_some_and(|c| cols.contains_key(c.field()))
                        })
                        .map(|c| c.0)
                        .collect()
                })
                .unwrap_or_default();
            let indexes = self
                .index_relations()
                .into_iter()
                .filter(|ix| ix.table.name == key && !ix.exclusion)
                .map(|ix| {
                    let keys: Vec<i64> = ix.keys.iter().map(|k| i64::from(*k)).collect();
                    let classes = ix
                        .keys
                        .iter()
                        .map(|k| {
                            let typ = columns
                                .iter()
                                .find(|c| c.0 == i64::from(*k))
                                .map_or(0, |c| c.2);
                            default_opclass(typ, BTREE_AM)
                        })
                        .collect();
                    let attname = |k: &i32| {
                        columns
                            .iter()
                            .find(|c| c.0 == i64::from(*k))
                            .map_or_else(|| "expr".to_string(), |c| c.1.clone())
                    };
                    Index {
                        oid: ix.oid,
                        name: ix.name.rsplit('.').next().unwrap_or(&ix.name).to_string(),
                        attnames: ix.keys.iter().chain(&ix.include).map(attname).collect(),
                        natts: (ix.keys.len() + ix.include.len()) as i64,
                        keys,
                        classes,
                        am: BTREE_AM,
                        in_init_file: false,
                        unique: ix.unique,
                    }
                })
                .collect();
            let defaults = def
                .columns
                .iter()
                .filter(|c| c.default.is_some() || c.sequence.is_some())
                .count() as i64;
            return Some(Rel {
                oid,
                name: name.to_string(),
                nsp,
                kind: 'r',
                catalog: false,
                in_init_file: false,
                natts,
                columns,
                measured: pages > 0 && tuples >= 0.0,
                stats,
                indexes,
                tablespace: 0,
                defaults,
                checks: def.check_constraints.len() as i64,
                view: None,
                toast: PgHandler::needs_toast(def),
            });
        }
        None
    }

    /// A user view: its rule's query, and its columns as that query
    /// yields them.
    fn cr_view(&self, key: &str, name: &str, nsp: i64) -> Option<Rel> {
        let views = self.views_shared().ok()?;
        let (_, sql) = views.iter().find(|(n, _)| n == key)?;
        let oid = self
            .relation_oid(key)
            .unwrap_or_else(|| self.view_relid(key));
        let mut be = Backend::default();
        let mut m = Model::new(self, &mut be, Counter::new(None, 0));
        m.stored = true;
        m.silent = 1;
        let parsed = pg_query::parse(sql).ok()?;
        let cols = match parsed
            .protobuf
            .stmts
            .first()
            .and_then(|r| r.stmt.as_ref())
            .and_then(|s| s.node.as_ref())
        {
            Some(N::SelectStmt(sel)) => m.target_columns(sel),
            _ => Vec::new(),
        };
        let columns: Vec<(i64, String, i64)> = cols
            .into_iter()
            .enumerate()
            .map(|(i, (n, t))| (i as i64 + 1, n, t))
            .collect();
        Some(Rel {
            oid,
            name: name.to_string(),
            nsp,
            kind: 'v',
            natts: columns.len() as i64,
            columns,
            view: Some(sql.clone()),
            ..Rel::default()
        })
    }

    /// A column type's oid from its name.
    fn cr_type_named(&self, name: &str) -> i64 {
        let bare = name.split('(').next().unwrap_or(name).trim();
        let b = builtin();
        if let Some(o) = b.type_by_name.get(&(bare.to_string(), PG_CATALOG)) {
            return *o;
        }
        if let Some(o) = secantus_pgplan::pgtypes::oid_of_name(bare) {
            return o;
        }
        self.type_oid_by_name(bare).unwrap_or(0)
    }

    /// The type `name` in schema `nsp`.
    pub(crate) fn cr_type_in(&self, nsp: i64, name: &str) -> Option<i64> {
        if nsp == PG_CATALOG {
            return builtin()
                .type_by_name
                .get(&(name.to_string(), PG_CATALOG))
                .copied();
        }
        if nsp == PUBLIC {
            if let Some(o) = self.relation_oid(name) {
                return Some(o);
            }
            return self.type_oid_by_name(name).filter(|o| *o >= 16384);
        }
        None
    }

    pub(crate) fn cr_base_type(&self, t: i64) -> i64 {
        match builtin().types.get(&t) {
            Some(f) if f.typtype == 'd' && f.basetype != 0 => f.basetype,
            Some(_) => t,
            None => t,
        }
    }

    pub(crate) fn cr_type_category(&self, t: i64) -> (char, bool) {
        if let Some(f) = builtin().types.get(&t) {
            return (f.category, f.preferred);
        }
        ('U', false)
    }

    pub(crate) fn cr_cast(&self, s: i64, t: i64) -> Option<(i64, char, char)> {
        builtin().casts.get(&(s, t)).copied()
    }

    pub(crate) fn cr_operator(&self, oid: i64) -> Option<cf::OperFact> {
        builtin().opers.get(&oid).cloned()
    }

    pub(crate) fn cr_operators_named(&self, name: &str) -> Vec<cf::OperFact> {
        let b = builtin();
        b.opers_by_name
            .get(name)
            .map(|v| v.iter().filter_map(|o| b.opers.get(o).cloned()).collect())
            .unwrap_or_default()
    }

    /// Every function of the name: PostgreSQL's, then the user's.
    pub(crate) fn cr_functions_named(&self, name: &str) -> Vec<cf::ProcFact> {
        let b = builtin();
        let mut out: Vec<cf::ProcFact> = b
            .procs_by_name
            .get(name)
            .map(|v| v.iter().filter_map(|o| b.procs.get(o).cloned()).collect())
            .unwrap_or_default();
        if let Ok(fns) = self.functions() {
            for f in fns.into_iter().filter(|f| f.name == name) {
                let args: Vec<i64> = f
                    .param_types
                    .iter()
                    .map(|t| self.cr_type_named(t))
                    .collect();
                out.push(cf::ProcFact {
                    oid: self.function_oid(&f.key),
                    name: f.name.clone(),
                    nsp: self.cr_namespace_oid(&f.schema).unwrap_or(PUBLIC),
                    kind: if f.is_procedure { 'p' } else { 'f' },
                    nargs: args.len(),
                    args,
                    ret: self.cr_type_named(&f.return_type),
                    ..cf::ProcFact::default()
                });
            }
        }
        out
    }

    /// A user SQL function's body and parameter types.
    pub(crate) fn cr_sql_function_body(&self, oid: i64) -> Option<(String, Vec<i64>)> {
        if oid < 16384 {
            return None;
        }
        let docs = self.type_catalog_docs(Self::FUNCTION_COLLECTION).ok()?;
        let d = docs.iter().find(|d| {
            d.get("oid").and_then(crate::bson_i64) == Some(oid)
                || self.function_oid(d.get_str("_id").unwrap_or_default()) == oid
        })?;
        if d.get_str("language").unwrap_or_default() != "sql" {
            return None;
        }
        let params = d
            .get_array("param_types")
            .map(|a| {
                a.iter()
                    .map(|v| self.cr_type_named(v.as_str().unwrap_or_default()))
                    .collect()
            })
            .unwrap_or_default();
        Some((d.get_str("body").unwrap_or_default().to_string(), params))
    }

    /// What the type cache finds for `typ`, without reading anything.
    pub(crate) fn cr_type_ops(&self, typ: i64) -> TypeOps {
        let b = builtin();
        let base = self.cr_base_type(typ);
        let pick = |am: i64| -> Option<(i64, i64)> {
            let classes = b.opclasses_by_am.get(&am)?;
            let all: Vec<&cf::OpclassFact> = classes
                .iter()
                .filter_map(|o| b.opclasses.get(o))
                .filter(|o| o.default)
                .collect();
            all.iter()
                .find(|o| o.intype == base)
                .or_else(|| {
                    all.iter().find(|o| {
                        b.casts
                            .get(&(base, o.intype))
                            .is_some_and(|(_, c, m)| *c == 'i' && *m == 'b')
                    })
                })
                .map(|o| (o.family, o.intype))
        };
        let btree = pick(BTREE_AM);
        let hash = pick(HASH_AM);
        let member = |fs: Option<(i64, i64)>, s: i64| {
            fs.and_then(|(f, t)| b.amop_strategy.get(&(f, t, t, s)).copied())
                .unwrap_or(0)
        };
        let mut eq = member(btree, 3);
        if eq == 0 {
            eq = member(hash, 1);
        }
        TypeOps {
            btree,
            hash,
            eq,
            lt: member(btree, 1),
            gt: member(btree, 5),
        }
    }

    pub(crate) fn cr_opclass(&self, oid: i64) -> Option<cf::OpclassFact> {
        builtin().opclasses.get(&oid).cloned()
    }

    /// How many extended statistics objects are on `rel`.
    pub(crate) fn cr_statext_count(&self, rel: i64) -> i64 {
        if rel < 16384 {
            return 0;
        }
        let Some(def) = Self::virtual_table("pg_statistic_ext") else {
            return 0;
        };
        let Some(rows) = self.virtual_rows_for("pg_statistic_ext") else {
            return 0;
        };
        let f = def.field_of("stxrelid").unwrap_or_default();
        rows.iter()
            .filter(|r| r.get(&f).and_then(crate::bson_i64) == Some(rel))
            .count() as i64
    }

    /// The `pg_collation` row of a name, encoding and schema: its oid.
    pub(crate) fn cr_collation(&self, name: &str, encoding: i64, nsp: i64) -> Option<i64> {
        let def = Self::virtual_table("pg_collation")?;
        let rows = self.virtual_rows_for("pg_collation")?;
        let f = |c: &str| def.field_of(c).unwrap_or_default();
        let (fname, fenc, fnsp, foid) = (
            f("collname"),
            f("collencoding"),
            f("collnamespace"),
            f("oid"),
        );
        let found = rows.iter().find_map(|r| {
            let hit = r.get_str(&fname).ok() == Some(name)
                && r.get(&fenc).and_then(crate::bson_i64) == Some(encoding)
                && r.get(&fnsp).and_then(crate::bson_i64) == Some(nsp);
            hit.then(|| r.get(&foid).and_then(crate::bson_i64))
                .flatten()
        });
        found
    }

    /// The rows of `pg_class` an index scan's equalities on the index's
    /// leading columns return (every row without an index): `(oid, relname,
    /// relnamespace)`.
    pub(crate) fn cr_class_rows(
        &self,
        rel: &Rel,
        ix: Option<&Index>,
        eq: &[(i64, Bson)],
    ) -> Vec<(i64, String, i64)> {
        let Some(def) = self.catalog_def(&rel.name) else {
            return Vec::new();
        };
        let f = |c: &str| def.field_of(c).unwrap_or_default();
        let conds: Vec<(String, Bson)> = eq
            .iter()
            .filter_map(|(a, v)| {
                let col = rel.columns.iter().find(|c| c.0 == *a)?;
                Some((f(&col.1), v.clone()))
            })
            .collect();
        let pins: bson::Document = match ix {
            Some(ix) => ix
                .keys
                .iter()
                .map_while(|k| {
                    let col = rel.columns.iter().find(|c| c.0 == *k)?;
                    let (_, v) = eq.iter().find(|(a, _)| a == k)?;
                    Some((f(&col.1), v.clone()))
                })
                .collect(),
            None => bson::Document::new(),
        };
        let key = crate::catalog_key(&rel.name, &pins);
        let Some(rows) = self.catalog_rows_keyed(&rel.name, key.as_ref()) else {
            return Vec::new();
        };
        let (foid, fname, fnsp) = (f("oid"), f("relname"), f("relnamespace"));
        rows.iter()
            .filter(|r| {
                conds.iter().all(|(f, v)| match (r.get(f), v) {
                    (Some(Bson::String(a)), Bson::String(b)) => a == b,
                    (Some(a), Bson::Int64(b)) => crate::bson_i64(a) == Some(*b),
                    _ => false,
                })
            })
            .filter_map(|r| {
                Some((
                    r.get(&foid).and_then(crate::bson_i64)?,
                    r.get_str(&fname).ok()?.to_string(),
                    r.get(&fnsp).and_then(crate::bson_i64)?,
                ))
            })
            .collect()
    }

    /// How many rows a catalog holds: what a sequential scan returns.
    /// A column's `pg_statistic` row, its slots parsed.
    pub(crate) fn cr_column_stats(&self, rel: i64, att: i64) -> Option<ColumnStats> {
        let d = self.column_statistic(rel, att)?;
        let f64_of = |b: &Bson| num_f64(b).unwrap_or(0.0);
        let int = |k: &str| d.get(k).and_then(crate::bson_i64).unwrap_or(0);
        let mut slots = Vec::new();
        for n in 1..=5 {
            let kind = int(&format!("stakind{n}"));
            if kind == 0 {
                continue;
            }
            let list = |k: String| match d.get(&k) {
                Some(Bson::Array(a)) => a.clone(),
                _ => Vec::new(),
            };
            slots.push(StatSlot {
                kind,
                op: int(&format!("staop{n}")),
                coll: int(&format!("stacoll{n}")),
                numbers: list(format!("stanumbers{n}")).iter().map(f64_of).collect(),
                values: list(format!("stavalues{n}")),
            });
        }
        Some(ColumnStats {
            nullfrac: d.get("stanullfrac").map_or(0.0, f64_of),
            slots,
        })
    }

    /// A catalog column's least and greatest live value, as its index's
    /// two ends hold them.
    pub(crate) fn cr_column_extremes(&self, rel: &Rel, att: i64) -> Option<(Bson, Bson)> {
        let def = self.catalog_def(&rel.name)?;
        let name = &rel.columns.iter().find(|c| c.0 == att)?.1;
        let field = def.field_of(name)?;
        let rows = self.catalog_rows_keyed(&rel.name, None)?;
        let mut range: Option<(Bson, Bson)> = None;
        for v in rows.iter().filter_map(|r| r.get(&field)) {
            if matches!(v, Bson::Null) {
                continue;
            }
            range = match range {
                None => Some((v.clone(), v.clone())),
                Some((lo, hi)) => {
                    let lo = if compare_values(v, &lo) == Some(std::cmp::Ordering::Less) {
                        v.clone()
                    } else {
                        lo
                    };
                    let hi = if compare_values(v, &hi) == Some(std::cmp::Ordering::Greater) {
                        v.clone()
                    } else {
                        hi
                    };
                    Some((lo, hi))
                }
            };
        }
        range
    }

    pub(crate) fn cr_catalog_rows(&self, rel: &Rel) -> i64 {
        // Counted, not filled: a count needs no column's value (RP-715).
        self.catalog_row_count(&rel.name).map_or(0, |n| n as i64)
    }

    /// How many of a catalog's rows an index scan's equality on the index's
    /// leading columns returns.
    pub(crate) fn cr_catalog_matches(
        &self,
        rel: &Rel,
        ix: &Index,
        eq: &[(i64, Bson)],
        range: &[(i64, &'static str, Bson)],
    ) -> i64 {
        let def = self.catalog_def(&rel.name);
        let mut conds = Vec::new();
        let mut bounds: Vec<(String, &str, Bson)> = Vec::new();
        for k in &ix.keys {
            match eq.iter().find(|(a, _)| a == k) {
                Some((_, v)) => {
                    let col = rel.columns.iter().find(|c| c.0 == *k).map(|c| c.1.clone());
                    let field = col
                        .as_deref()
                        .and_then(|c| def.as_ref().and_then(|d| d.field_of(c)))
                        .unwrap_or_default();
                    conds.push((field, v.clone()));
                }
                None => {
                    // `_bt_first` / `_bt_checkkeys`: the first column the
                    // equalities do not fix bounds the scan by its
                    // inequalities.
                    let col = rel.columns.iter().find(|c| c.0 == *k).map(|c| c.1.clone());
                    let field = col
                        .as_deref()
                        .and_then(|c| def.as_ref().and_then(|d| d.field_of(c)))
                        .unwrap_or_default();
                    bounds.extend(
                        range
                            .iter()
                            .filter(|(a, _, _)| a == k)
                            .map(|(_, o, v)| (field.clone(), *o, v.clone())),
                    );
                    break;
                }
            }
        }
        // An equality on the relation's oid builds that relation's rows
        // alone (RP-715), as the scan reads no others.
        let pins: bson::Document = conds.iter().cloned().collect();
        let key = crate::catalog_key(&rel.name, &pins);
        // Uncached, as `virtual_rows_for`.
        let Some(rows) = self.catalog_rows_keyed(&rel.name, key.as_ref()) else {
            return 0;
        };
        rows.iter()
            .filter(|r| {
                conds.iter().all(|(f, v)| match (r.get(f), v) {
                    (Some(Bson::String(a)), Bson::String(b)) => a == b,
                    (Some(a), Bson::Int64(b)) => crate::bson_i64(a) == Some(*b),
                    _ => false,
                }) && bounds.iter().all(|(f, o, v)| {
                    let ord = match (r.get(f), v) {
                        (Some(Bson::String(a)), Bson::String(b)) => a.as_str().cmp(b.as_str()),
                        (Some(a), Bson::Int64(b)) => match crate::bson_i64(a) {
                            Some(a) => a.cmp(b),
                            None => return false,
                        },
                        _ => return false,
                    };
                    match *o {
                        "<" => ord.is_lt(),
                        "<=" => ord.is_le(),
                        ">" => ord.is_gt(),
                        _ => ord.is_ge(),
                    }
                })
            })
            .count() as i64
    }
}

/// `GetDefaultOpClass`, for a column's index: the exact type's default,
/// else a binary-coercible one's.
pub(crate) fn default_opclass(typ: i64, am: i64) -> i64 {
    let b = builtin();
    let classes = b.opclasses_by_am.get(&am).cloned().unwrap_or_default();
    classes
        .iter()
        .filter_map(|c| b.opclasses.get(c))
        .find(|o| o.default && o.intype == typ)
        .or_else(|| {
            classes.iter().filter_map(|c| b.opclasses.get(c)).find(|o| {
                o.default
                    && b.casts
                        .get(&(typ, o.intype))
                        .is_some_and(|(_, ctx, m)| *ctx == 'i' && *m == 'b')
            })
        })
        .map_or(0, |o| o.oid)
}

// ------------------------------------------------------------ the session

/// Whether a statement's first word makes it one whose catalog changes this
/// model sends invalidations for: it is parsed every time, not remembered.
pub(crate) fn changes_catalogs(sql: &str) -> bool {
    // Compared in place, without lower-casing a copy: every statement asks
    // twice (RP-014).
    let first = sql
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or_default();
    [
        "create", "alter", "drop", "vacuum", "analyze", "analyse", "comment", "grant", "revoke",
        "truncate", "reindex", "cluster",
    ]
    .iter()
    .any(|word| first.eq_ignore_ascii_case(word))
}

/// Whether a statement may read the scan counters (`pg_stat_*` and
/// `pg_statio_*` views, `pg_stat_get_*` functions). PostgreSQL makes a
/// statement's parse and plan catalog reads before it executes, and its
/// counters are read live, so such a statement's answer includes its own
/// catalog reads (RP-909): it is walked before it runs, not after.
pub(crate) fn reads_counters(sql: &str) -> bool {
    sql.as_bytes()
        .windows(7)
        .any(|w| w.eq_ignore_ascii_case(b"pg_stat"))
}

impl PgHandler {
    fn catcache_counter(&self) -> Counter {
        Counter::new(
            self.tracking().then(|| self.stats()),
            std::sync::Arc::as_ptr(&self.storage) as usize,
        )
    }

    fn catcache_ids(&self) -> (usize, i32) {
        (
            std::sync::Arc::as_ptr(&self.storage) as usize,
            self.backend_pid.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// A session began: `InitPostgres`'s reads.
    pub(crate) fn catalog_reads_start(&self) {
        let (store, _) = self.catcache_ids();
        let ct = self.catcache_counter();
        let db_oid = self.stats().db;
        let user = self.session_user_name();
        let role_oid = self.role(&user).ok().flatten().map_or(10, |r| r.oid);
        let db = self.db().to_string();
        let mut be = self.catcache.lock().unwrap_or_else(|e| e.into_inner());
        be.attach(store);
        // The relation cache init files: missing after a start until a
        // backend writes them (RP-292).
        let cold = crate::catcache::init_files_missing(store, db_oid);
        let mut m = Model::new(self, &mut be, ct);
        m.backend_start(db_oid, &db, role_oid, cold);
        let scans = m.ct.take_scans();
        if cold.0 || cold.1 {
            crate::catcache::init_files_written(store, db_oid);
        }
        self.catalog_index_pages(&mut be, scans);
    }

    /// What a statement that changes the catalogs will leave if it
    /// succeeds, read from the catalogs as they stand before it runs.
    pub(crate) fn catalog_effects(&self, sql: &str) -> Effects {
        let mut effects = Effects::default();
        if self.catcache_ids().1 == 0 || !changes_catalogs(sql) {
            return effects;
        }
        let Ok(parsed) = pg_query::parse(sql) else {
            return effects;
        };
        for raw in &parsed.protobuf.stmts {
            if let Some(stmt) = raw.stmt.as_ref().and_then(|s| s.node.as_ref()) {
                let (invals, dead) = ddl_effects(self, stmt);
                effects.invals.extend(invals);
                effects.dead.extend(dead);
                if let N::AlterTableStmt(a) = stmt {
                    if let Some(rv) = a.relation.as_ref() {
                        // Unqualified: the name in every schema, for the
                        // walk to take the first along its path.
                        let spaces: Vec<i64> = if rv.schemaname.is_empty() {
                            let mut v = vec![PG_CATALOG, PUBLIC];
                            v.extend(self.namespaces().into_iter().map(|(_, o)| o));
                            v.dedup();
                            v
                        } else {
                            self.cr_namespace_oid(&rv.schemaname).into_iter().collect()
                        };
                        for nsp in spaces {
                            if let Some(rel) = self.cr_relation_in(nsp, &rv.relname) {
                                effects.pre.push(rel);
                            }
                        }
                    }
                }
                self.placed_effects(stmt, &mut effects);
            }
        }
        effects
    }

    /// The tables whose catalog rows the statement writes or deletes, as
    /// `catalog_places.rs` places them: a CREATE TABLE of the shapes
    /// measured (plain columns, PRIMARY KEY, UNIQUE and CHECK constraints,
    /// defaults; not a temporary, partitioned, inheriting or typed table,
    /// a serial or identity column, a foreign key or an exclusion
    /// constraint, whose other catalog writes move rows not placed yet),
    /// and a DROP TABLE of tables this server has.
    fn placed_effects(&self, stmt: &N, effects: &mut Effects) {
        match stmt {
            N::CreateStmt(c) => {
                let Some(rv) = c.relation.as_ref() else {
                    return;
                };
                let constraint_ok = |n: &pb::Node| match n.node.as_ref() {
                    Some(N::Constraint(k)) => {
                        let t = k.contype;
                        t != pb::ConstrType::ConstrForeign as i32
                            && t != pb::ConstrType::ConstrExclusion as i32
                            && t != pb::ConstrType::ConstrIdentity as i32
                            && t != pb::ConstrType::ConstrGenerated as i32
                    }
                    _ => true,
                };
                let plain = rv.relpersistence != "t"
                    && c.inh_relations.is_empty()
                    && c.partbound.is_none()
                    && c.partspec.is_none()
                    && c.of_typename.is_none()
                    && c.table_elts.iter().all(|e| match e.node.as_ref() {
                        Some(N::ColumnDef(cd)) => {
                            let serial = cd.type_name.as_ref().is_some_and(|t| {
                                names_of(&t.names).len() == 1
                                    && matches!(
                                        names_of(&t.names)[0].as_str(),
                                        "smallserial"
                                            | "serial2"
                                            | "serial"
                                            | "serial4"
                                            | "bigserial"
                                            | "serial8"
                                    )
                            });
                            !serial
                                && cd.identity.is_empty()
                                && cd.generated.is_empty()
                                && cd.constraints.iter().all(constraint_ok)
                        }
                        Some(N::Constraint(_)) => constraint_ok(e),
                        _ => false,
                    });
                if !plain {
                    return;
                }
                let nsp = if rv.schemaname.is_empty() {
                    Some(PUBLIC)
                } else {
                    self.cr_namespace_oid(&rv.schemaname)
                };
                // IF NOT EXISTS over a table that is there writes nothing.
                if nsp.is_some_and(|n| self.cr_relation_in(n, &rv.relname).is_some()) {
                    return;
                }
                effects
                    .created
                    .push((rv.schemaname.clone(), rv.relname.clone()));
            }
            N::DropStmt(d) if d.remove_type == pb::ObjectType::ObjectTable as i32 => {
                // A view on the table goes with it under CASCADE.
                self.snapshot_objects(effects);
                for o in &d.objects {
                    let Some(N::List(l)) = o.node.as_ref() else {
                        continue;
                    };
                    let parts = names_of(&l.items);
                    let (schema, name) = match parts.as_slice() {
                        [name] => ("", name.as_str()),
                        [schema, name] => (schema.as_str(), name.as_str()),
                        _ => continue,
                    };
                    let nsp = if schema.is_empty() {
                        Some(PUBLIC)
                    } else {
                        self.cr_namespace_oid(schema)
                    };
                    if let Some(rel) = nsp.and_then(|n| self.cr_relation_in(n, name)) {
                        effects.dropped.push(rel.oid);
                    }
                }
            }
            N::CreatedbStmt(c) => {
                // An option that sets a locale changes the row's length.
                let plain = c.options.iter().all(|o| match o.node.as_ref() {
                    Some(N::DefElem(d)) => !matches!(
                        d.defname.as_str(),
                        "locale"
                            | "lc_collate"
                            | "lc_ctype"
                            | "icu_locale"
                            | "locale_provider"
                            | "collation_version"
                    ),
                    _ => false,
                });
                let exists = self
                    .databases
                    .lookup(&self.storage, &c.dbname)
                    .ok()
                    .flatten()
                    .is_some();
                if plain && !exists {
                    effects.created_db = Some(c.dbname.clone());
                }
            }
            N::ViewStmt(v) => {
                let replaces = v.replace
                    && v.view.as_ref().is_some_and(|rv| {
                        let nsp = if rv.schemaname.is_empty() {
                            Some(PUBLIC)
                        } else {
                            self.cr_namespace_oid(&rv.schemaname)
                        };
                        nsp.is_some_and(|n| self.cr_relation_in(n, &rv.relname).is_some())
                    });
                effects.plain_view = !replaces
                    && v.options.is_empty()
                    && v.with_check_option == pb::ViewCheckOption::NoCheckOption as i32
                    && v.view.as_ref().is_some_and(|rv| rv.relpersistence != "t");
                self.snapshot_objects(effects);
            }
            N::CreateFunctionStmt(_) | N::DropStmt(_) | N::DropOwnedStmt(_) => {
                self.snapshot_objects(effects);
            }
            N::DropdbStmt(d) => {
                effects.dropped_db = self
                    .databases
                    .lookup(&self.storage, &d.dbname)
                    .ok()
                    .flatten()
                    .map(|d| d.oid);
            }
            _ => {}
        }
    }

    /// The catalog reads of one statement. Walked once it has run: the
    /// catalog facts are read in the session's state as the statement left
    /// it, never ahead of what the statement itself sets up (a catalog read
    /// before the statement ran once cached rows it then answered from).
    /// A statement that reads the counters is walked before it runs
    /// ([`reads_counters`]).
    pub(crate) fn catalog_reads(&self, sql: &str, pre: &[Rel]) {
        let (store, pid) = self.catcache_ids();
        // A statement this long is not parsed a second time to be walked:
        // its catalog reads go uncounted (RP-290).
        if pid == 0 || sql.len() > MAX_WALKED_TEXT {
            return;
        }
        let ct = self.catcache_counter();
        let version = crate::catalog_cache()
            .version
            .load(std::sync::atomic::Ordering::SeqCst);
        // The statement as this session would resolve it: its text, under
        // the search path and the role (`recomputeNamespacePath`'s inputs).
        let path = self.cr_search_path_setting();
        let user = self.session_user_name();
        let key = text_key(sql, &path, &user);
        let ddl = changes_catalogs(sql);
        let mut be = self.catcache.lock().unwrap_or_else(|e| e.into_inner());
        // `AcceptInvalidationMessages`, at the statement's start.
        be.accept(store, pid);
        if !ddl {
            if let Some(m) = be.memo(key, version) {
                for s in m.scans.clone() {
                    ct.scan(s);
                }
                let scans = ct.take_scans();
                self.catalog_index_pages(&mut be, scans);
                return;
            }
        }
        // The same statement with other literals of the same kinds reads
        // what it read, unless it scans a catalog by those values.
        let shape = if ddl {
            None
        } else {
            literal_shape(sql).map(|n| text_key(&n, &path, &user))
        };
        if let Some(shape) = shape {
            if be.memo(shape, version).is_some_and(|m| m.scans.is_empty()) {
                be.remember(key, version, Vec::new());
                return;
            }
        }
        let Ok(parsed) = pg_query::parse(sql) else {
            return;
        };
        let mut scans = Vec::new();
        for raw in &parsed.protobuf.stmts {
            let Some(stmt) = raw.stmt.as_ref().and_then(|s| s.node.as_ref()) else {
                continue;
            };
            let mut m = Model::new(self, &mut be, self.catcache_counter());
            m.pre = pre.to_vec();
            m.statement(stmt);
            let made = m.ct.take_scans();
            scans.extend(std::mem::take(&mut m.exec));
            self.catalog_index_pages(&mut be, made);
        }
        for s in &scans {
            ct.scan(s.clone());
        }
        let made = ct.take_scans();
        self.catalog_index_pages(&mut be, made);
        if !ddl {
            if let (Some(shape), true) = (shape, scans.is_empty()) {
                be.remember(shape, version, Vec::new());
            }
            be.remember(key, version, scans);
        }
    }

    /// The statement ended: a catalog change it made reaches this backend's
    /// caches now, the others' when its transaction commits.
    pub(crate) fn catalog_reads_done(&self, effects: Effects, ok: bool) {
        if !ok {
            return;
        }
        let (store, pid) = self.catcache_ids();
        let db = self.stats().db;
        for (schema, name) in &effects.created {
            self.place_created_table(store, db, pid, schema, name);
        }
        if let Some(before) = &effects.objects_before {
            self.place_views_and_functions(store, db, pid, before, effects.plain_view);
        }
        for oid in &effects.dropped {
            crate::catalog_places::drop_group(
                store,
                db,
                pid,
                *oid,
                &[
                    RELATION_RELATION,
                    TYPE_RELATION,
                    ATTRIBUTE_RELATION,
                    INDEX_RELATION,
                ],
            );
        }
        if let Some(name) = &effects.created_db {
            // `createdb`'s `pg_database` row, in the cluster's one heap.
            if let Some(oid) = self
                .databases
                .lookup(&self.storage, name)
                .ok()
                .flatten()
                .map(|d| d.oid)
            {
                crate::catalog_places::write(
                    store,
                    db,
                    pid,
                    oid,
                    &[crate::catalog_places::Write {
                        catalog: DATABASE_RELATION,
                        len: crate::catalog_places::DATABASE_LEN,
                        keys: vec![
                            (2671, vec![Bson::String(name.clone())]),
                            (2672, vec![Bson::Int64(oid)]),
                        ],
                        update_of: None,
                    }],
                );
            }
        }
        if let Some(oid) = effects.dropped_db {
            crate::catalog_places::drop_database(store, pid, oid);
        }
        if effects.invals.is_empty() && effects.dead.is_empty() {
            return;
        }
        let mut be = self.catcache.lock().unwrap_or_else(|e| e.into_inner());
        be.local(effects.invals);
        be.left_dead(effects.dead);
    }

    /// The catalog rows CREATE TABLE wrote for `name`, placed as
    /// PostgreSQL 15 writes them (`catalog_places.rs`), measured on a fresh
    /// database: `heap_create_with_catalog`'s row type and array type in
    /// `pg_type`, the table's `pg_class` row, its columns' `pg_attribute`
    /// rows and then the six system columns' (`ctid` down to `tableoid`);
    /// then, for a table that needs one, `create_toast_table`'s TOAST table
    /// (no row type) with its three columns and its index of two, and the
    /// HOT update of the table's `pg_class` row that sets `reltoastrelid`;
    /// then each index of its constraints: its `pg_class` row, its columns
    /// and its `pg_index` row. `index_update_stats` updates the `pg_class`
    /// rows in place, which moves nothing.
    fn place_created_table(&self, store: usize, db: i64, pid: i32, schema: &str, name: &str) {
        use crate::catalog_places::{pg_index_len, Write, ATTRIBUTE_LEN, CLASS_LEN, TYPE_LEN};
        let nsp = if schema.is_empty() {
            PUBLIC
        } else {
            match self.cr_namespace_oid(schema) {
                Some(n) => n,
                None => return,
            }
        };
        let Some(rel) = self.cr_relation_in(nsp, name) else {
            return;
        };
        let key = if nsp == PUBLIC {
            name.to_string()
        } else {
            format!("{schema}.{name}")
        };
        let Some(rowtype) = self
            .composites()
            .ok()
            .and_then(|c| c.iter().find(|(n, _, _)| *n == key).map(|c| c.1))
        else {
            return;
        };
        let o = Bson::Int64;
        let n = |v: &str| Bson::String(v.to_string());
        let class = |oid: i64, relname: &str| Write {
            catalog: RELATION_RELATION,
            len: CLASS_LEN,
            keys: vec![
                (2662, vec![o(oid)]),
                (2663, vec![n(relname), o(nsp)]),
                (3455, vec![o(0), o(oid)]),
            ],
            update_of: None,
        };
        let attribute = |rel: i64, attnum: i64, attname: &str| Write {
            catalog: ATTRIBUTE_RELATION,
            len: ATTRIBUTE_LEN,
            keys: vec![
                (2658, vec![o(rel), n(attname)]),
                (2659, vec![o(rel), o(attnum)]),
            ],
            update_of: None,
        };
        // A TOAST table's rows: this server keeps no TOAST relation, so
        // nothing looks them up; they take their space.
        let unkeyed = |catalog: i64, len: u32| Write {
            catalog,
            len,
            keys: Vec::new(),
            update_of: None,
        };
        const SYSTEM: [(i64, &str); 6] = [
            (-1, "ctid"),
            (-2, "xmin"),
            (-3, "cmin"),
            (-4, "xmax"),
            (-5, "cmax"),
            (-6, "tableoid"),
        ];
        let mut w = vec![
            Write {
                catalog: TYPE_RELATION,
                len: TYPE_LEN,
                keys: vec![(2703, vec![o(rowtype)]), (2704, vec![n(name), o(nsp)])],
                update_of: None,
            },
            Write {
                catalog: TYPE_RELATION,
                len: TYPE_LEN,
                keys: vec![
                    (
                        2703,
                        vec![o(rowtype + secantus_pgplan::USER_TYPE_ARRAY_OID_OFFSET)],
                    ),
                    (2704, vec![n(&format!("_{name}")), o(nsp)]),
                ],
                update_of: None,
            },
            class(rel.oid, name),
        ];
        let table_row = w.len() - 1;
        for (attnum, attname, _) in &rel.columns {
            w.push(attribute(rel.oid, *attnum, attname));
        }
        for (attnum, attname) in SYSTEM {
            w.push(attribute(rel.oid, attnum, attname));
        }
        if rel.toast {
            w.push(unkeyed(RELATION_RELATION, CLASS_LEN));
            for _ in 0..3 + SYSTEM.len() {
                w.push(unkeyed(ATTRIBUTE_RELATION, ATTRIBUTE_LEN));
            }
            w.push(unkeyed(RELATION_RELATION, CLASS_LEN));
            w.push(unkeyed(ATTRIBUTE_RELATION, ATTRIBUTE_LEN));
            w.push(unkeyed(ATTRIBUTE_RELATION, ATTRIBUTE_LEN));
            w.push(unkeyed(INDEX_RELATION, pg_index_len(2)));
            w.push(Write {
                update_of: Some((table_row, true)),
                ..class(rel.oid, name)
            });
        }
        for ix in &rel.indexes {
            w.push(class(ix.oid, &ix.name));
            for (i, attname) in ix.attnames.iter().enumerate() {
                w.push(attribute(ix.oid, i as i64 + 1, attname));
            }
            w.push(Write {
                catalog: INDEX_RELATION,
                len: pg_index_len(ix.natts as u32),
                keys: vec![(2678, vec![o(rel.oid)]), (2679, vec![o(ix.oid)])],
                update_of: None,
            });
        }
        crate::catalog_places::write(store, db, pid, rel.oid, &w);
    }

    /// A statement that may make or drop a view or a function needs the
    /// ones there are before it runs.
    fn snapshot_objects(&self, effects: &mut Effects) {
        if effects.objects_before.is_none() {
            effects.objects_before = self.placed_objects();
        }
    }

    /// The user views and functions there are now; `None` when either
    /// list cannot be read, and then nothing is placed or dropped.
    fn placed_objects(&self) -> Option<PlacedObjects> {
        let mut o = PlacedObjects::default();
        for (key, _) in self.views_shared().ok()?.iter() {
            let oid = self
                .relation_oid(key)
                .unwrap_or_else(|| self.view_relid(key));
            o.views.insert(oid, key.clone());
        }
        for d in self
            .type_catalog_docs(Self::FUNCTION_COLLECTION)
            .ok()?
            .iter()
        {
            let key = d.get_str("_id").unwrap_or_default();
            let oid = d
                .get("oid")
                .and_then(crate::bson_i64)
                .unwrap_or_else(|| Self::index_oid(&format!("fn:{key}")));
            o.procs.insert(oid);
        }
        Some(o)
    }

    /// What a statement made and dropped of views and functions, against
    /// `before`: each new one's rows placed (a view only when `plain_view`
    /// says its rows are the measured shape), each gone one's deleted.
    fn place_views_and_functions(
        &self,
        store: usize,
        db: i64,
        pid: i32,
        before: &PlacedObjects,
        plain_view: bool,
    ) {
        let Some(after) = self.placed_objects() else {
            return;
        };
        for (oid, key) in &after.views {
            if plain_view && !before.views.contains_key(oid) {
                self.place_created_view(store, db, pid, *oid, key);
            }
        }
        for oid in after.procs.difference(&before.procs) {
            self.place_created_function(store, db, pid, *oid);
        }
        for oid in before.views.keys().filter(|o| !after.views.contains_key(o)) {
            crate::catalog_places::drop_group(
                store,
                db,
                pid,
                *oid,
                &[
                    RELATION_RELATION,
                    TYPE_RELATION,
                    ATTRIBUTE_RELATION,
                    REWRITE_RELATION,
                ],
            );
        }
        for oid in before.procs.difference(&after.procs) {
            crate::catalog_places::drop_group(store, db, pid, *oid, &[PROCEDURE_RELATION]);
        }
    }

    /// The catalog rows CREATE VIEW wrote for the view `key` (oid `oid`),
    /// as PostgreSQL 15 writes them (`DefineView`), measured on a fresh
    /// database: `heap_create_with_catalog`'s row type and array type in
    /// `pg_type`, the view's `pg_class` row and its columns' `pg_attribute`
    /// rows (a view has no system columns), then `InsertRule`'s
    /// `pg_rewrite` row for its `_RETURN` rule, its `ev_action` compressed
    /// as `heap_toast_insert_or_update` compresses a row too long for its
    /// page, and `SetRelationRuleStatus`'s HOT update of the `pg_class`
    /// row (`relhasrules`).
    fn place_created_view(&self, store: usize, db: i64, pid: i32, oid: i64, key: &str) {
        use crate::catalog_places::{row_len, Varlena, Write, ATTRIBUTE_LEN, CLASS_LEN, TYPE_LEN};
        let (nsp, name) = match key.split_once('.') {
            None => (PUBLIC, key),
            Some((schema, name)) => match self.cr_namespace_oid(schema) {
                Some(n) => (n, name),
                None => return,
            },
        };
        let Some(rel) = self.cr_view(key, name, nsp) else {
            return;
        };
        let Some(doc) = self
            .type_catalog_docs(Self::VIEW_COLLECTION)
            .ok()
            .and_then(|docs| {
                docs.iter()
                    .find(|d| d.get_str("_id") == Ok(key))
                    .map(|d| bson::Document::clone(d))
            })
        else {
            return;
        };
        let (Ok(qual), Ok(action)) = (
            doc.get_str("ev_qual").or(Ok::<&str, ()>("<>")),
            doc.get_str("ev_action"),
        ) else {
            return;
        };
        let Some(rewrite_len) = row_len(
            8,
            false,
            crate::catalog_places::REWRITE_FIXED,
            &[Varlena::text(qual), Varlena::text(action)],
        ) else {
            return;
        };
        let o = Bson::Int64;
        let n = |v: &str| Bson::String(v.to_string());
        let rowtype = self.view_type_relid(key);
        let class = Write {
            catalog: RELATION_RELATION,
            len: CLASS_LEN,
            keys: vec![
                (2662, vec![o(oid)]),
                (2663, vec![n(name), o(nsp)]),
                // A view has no storage: `relfilenode` 0.
                (3455, vec![o(0), o(0)]),
            ],
            update_of: None,
        };
        let mut w = vec![
            Write {
                catalog: TYPE_RELATION,
                len: TYPE_LEN,
                keys: vec![(2703, vec![o(rowtype)]), (2704, vec![n(name), o(nsp)])],
                update_of: None,
            },
            Write {
                catalog: TYPE_RELATION,
                len: TYPE_LEN,
                keys: vec![
                    (
                        2703,
                        vec![o(rowtype + secantus_pgplan::USER_TYPE_ARRAY_OID_OFFSET)],
                    ),
                    (2704, vec![n(&format!("_{name}")), o(nsp)]),
                ],
                update_of: None,
            },
            class.clone(),
        ];
        let view_row = w.len() - 1;
        for (attnum, attname, _) in &rel.columns {
            w.push(Write {
                catalog: ATTRIBUTE_RELATION,
                len: ATTRIBUTE_LEN,
                keys: vec![
                    (2658, vec![o(oid), n(attname)]),
                    (2659, vec![o(oid), o(*attnum)]),
                ],
                update_of: None,
            });
        }
        w.push(Write {
            catalog: REWRITE_RELATION,
            len: rewrite_len,
            keys: vec![
                (2692, vec![o(self.view_rule_relid(key))]),
                (2693, vec![o(oid), n("_RETURN")]),
            ],
            update_of: None,
        });
        w.push(Write {
            update_of: Some((view_row, true)),
            ..class
        });
        crate::catalog_places::write(store, db, pid, oid, &w);
    }

    /// The `pg_proc` row CREATE FUNCTION wrote for function `oid`
    /// (`ProcedureCreate`), its length from the row `pg_proc` answers. A
    /// row with parameter defaults, transforms, a SQL-standard body or an
    /// ACL is not placed: its length is not measured yet (RP-291).
    fn place_created_function(&self, store: usize, db: i64, pid: i32, oid: i64) {
        use crate::catalog_places::{proc_len, ProcRow, Write};
        let Some(def) = Self::virtual_table("pg_proc") else {
            return;
        };
        let Some(rows) = self.catalog_rows_keyed("pg_proc", None) else {
            return;
        };
        let get = |d: &bson::Document, col: &str| -> Option<Bson> {
            match d.get(def.field_of(col)?) {
                None | Some(Bson::Null) => None,
                Some(v) => Some(v.clone()),
            }
        };
        let Some(row) = rows
            .iter()
            .find(|d| get(d, "oid").as_ref().and_then(crate::bson_i64) == Some(oid))
        else {
            return;
        };
        if ["proargdefaults", "protrftypes", "prosqlbody", "proacl"]
            .iter()
            .any(|c| get(row, c).is_some())
        {
            return;
        }
        let strings = |v: Option<Bson>| -> Option<Vec<String>> {
            match v? {
                Bson::Array(a) => Some(
                    a.iter()
                        .map(|x| x.as_str().unwrap_or_default().to_string())
                        .collect(),
                ),
                _ => None,
            }
        };
        let oids = |v: Option<Bson>| -> Vec<Bson> {
            match v {
                Some(Bson::Array(a)) => a
                    .iter()
                    .map(|x| Bson::Int64(crate::bson_i64(x).unwrap_or(0)))
                    .collect(),
                Some(Bson::String(s)) => s
                    .split_whitespace()
                    .filter_map(|x| x.parse().ok())
                    .map(Bson::Int64)
                    .collect(),
                _ => Vec::new(),
            }
        };
        let argtypes = oids(get(row, "proargtypes"));
        let all = match get(row, "proallargtypes") {
            Some(Bson::Array(a)) => Some(a.len()),
            _ => None,
        };
        let names = strings(get(row, "proargnames"));
        let config = strings(get(row, "proconfig"));
        let src = get(row, "prosrc");
        let bin = get(row, "probin");
        let Some(len) = proc_len(&ProcRow {
            nargs: argtypes.len(),
            all,
            names: names.as_deref(),
            src: src.as_ref().and_then(Bson::as_str).unwrap_or_default(),
            bin: bin.as_ref().and_then(Bson::as_str),
            config: config.as_deref(),
        }) else {
            return;
        };
        let (Some(name), Some(nsp)) = (
            get(row, "proname"),
            get(row, "pronamespace").as_ref().and_then(crate::bson_i64),
        ) else {
            return;
        };
        crate::catalog_places::write(
            store,
            db,
            pid,
            oid,
            &[Write {
                catalog: PROCEDURE_RELATION,
                len,
                keys: vec![
                    (2690, vec![Bson::Int64(oid)]),
                    (2691, vec![name, Bson::Array(argtypes), Bson::Int64(nsp)]),
                ],
                update_of: None,
            }],
        );
    }

    /// The transaction ended.
    pub(crate) fn catcache_end_xact(&self, commit: bool) {
        let (store, pid) = self.catcache_ids();
        crate::catalog_places::end_xact(store, pid, commit);
        self.catcache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .end_xact(store, self.stats().db, pid, commit);
    }
}

/// What a statement's catalog changes leave: the invalidations it sends,
/// and the catalog index entries of the rows it deleted or updated out of
/// place.
#[derive(Debug, Default)]
pub(crate) struct Effects {
    pub(crate) invals: Vec<Inval>,
    pub(crate) dead: Vec<(i64, Key)>,
    /// The relations an ALTER TABLE changes, as they stand before it.
    pub(crate) pre: Vec<Rel>,
    /// The tables a CREATE TABLE makes whose catalog rows are placed
    /// (`catalog_places.rs`): each one's schema, if named, and name.
    pub(crate) created: Vec<(String, String)>,
    /// The tables a DROP TABLE deletes, by oid.
    pub(crate) dropped: Vec<i64>,
    /// The database a CREATE DATABASE makes, and the one a DROP DATABASE
    /// deletes (its oid).
    pub(crate) created_db: Option<String>,
    pub(crate) dropped_db: Option<i64>,
    /// The user views and functions before a statement that may make or
    /// drop one (CREATE VIEW, CREATE FUNCTION, a DROP), whose catalog rows
    /// are placed: what it made and what it dropped are what differs once
    /// it has run.
    pub(crate) objects_before: Option<PlacedObjects>,
    /// The statement is a CREATE VIEW whose rows are the measured shape:
    /// not temporary, no options, no CHECK OPTION, not replacing a view.
    pub(crate) plain_view: bool,
}

/// The user views and functions, by oid: each view's name as the server
/// keys it (`schema.name`, or the name in `public`).
#[derive(Debug, Default, PartialEq)]
pub(crate) struct PlacedObjects {
    pub(crate) views: std::collections::BTreeMap<i64, String>,
    pub(crate) procs: std::collections::BTreeSet<i64>,
}

/// A statement's text with each literal replaced by a representative of
/// its kind -- a string, an int4, an int8, a numeric, a decimal -- for the
/// memo: what the walk reads depends on a literal's type, not its value.
/// `None` for a text whose literals this cannot place: a dollar quote, an
/// escape or bit string, a comment, a parameter, or ORDER BY / GROUP BY,
/// where a number names a column.
fn literal_shape(sql: &str) -> Option<String> {
    let lower = sql.to_ascii_lowercase();
    // A reg* type's input function looks its literal up by name, so the
    // literal decides what the statement reads (RP-316).
    const REG_TYPES: [&str; 10] = [
        "regclass",
        "regcollation",
        "regconfig",
        "regdictionary",
        "regnamespace",
        "regoper",
        "regproc",
        "regrole",
        "regtype",
        "to_reg",
    ];
    if REG_TYPES.iter().any(|t| lower.contains(t)) {
        return None;
    }
    // A pattern's literal decides whether its fixed prefix becomes an index
    // condition (`match_pattern_prefix`), and so what the planner reads.
    if sql.contains('~')
        || sql.contains("^@")
        || lower.contains("like")
        || lower.contains("similar")
    {
        return None;
    }
    if lower.contains("order by")
        || lower.contains("group by")
        || sql.contains('$')
        || sql.contains("--")
        || sql.contains("/*")
        || sql.contains('"')
    {
        return None;
    }
    let b = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    let mut changed = false;
    while i < b.len() {
        let c = b[i];
        if c == b'\'' {
            // A string prefixed by E, B, X, U& or N is not plain.
            if i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'&' || b[i - 1] == b'_') {
                return None;
            }
            let mut j = i + 1;
            loop {
                if j >= b.len() {
                    return None;
                }
                if b[j] == b'\'' {
                    if j + 1 < b.len() && b[j + 1] == b'\'' {
                        j += 2;
                        continue;
                    }
                    break;
                }
                j += 1;
            }
            out.push_str("'s'");
            i = j + 1;
            changed = true;
        } else if c.is_ascii_digit()
            && (i == 0
                || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] == b'.'))
        {
            let mut j = i;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j < b.len() && (b[j] == b'.' || b[j] == b'e' || b[j] == b'E') {
                return None;
            }
            if j < b.len() && (b[j].is_ascii_alphabetic() || b[j] == b'_') {
                return None;
            }
            let digits = &sql[i..j];
            let kind = match digits.parse::<i64>() {
                Ok(v) if i32::try_from(v).is_ok() => "1",
                Ok(_) => "4294967296",
                Err(_) => "99999999999999999999",
            };
            out.push_str(kind);
            i = j;
            changed = true;
        } else {
            out.push(c as char);
            i += 1;
        }
    }
    (changed && sql.is_ascii()).then_some(out)
}

/// A statement's text, hashed, for the memo.
pub(crate) fn text_key(sql: &str, path: &str, user: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    thread_local! {
        /// The last key made, by its inputs compared in place: a statement
        /// run over and over is not hashed each time (RP-014).
        static LAST: std::cell::RefCell<Option<(String, String, String, u64)>> =
            const { std::cell::RefCell::new(None) };
    }
    if let Some(key) = LAST.with(|l| {
        l.borrow()
            .as_ref()
            .filter(|(s, p, u, _)| s == sql && p == path && u == user)
            .map(|(_, _, _, k)| *k)
    }) {
        return key;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    sql.hash(&mut h);
    path.hash(&mut h);
    user.hash(&mut h);
    let key = h.finish();
    LAST.with(|l| {
        *l.borrow_mut() = Some((sql.to_string(), path.to_string(), user.to_string(), key))
    });
    key
}

/// The invalidations a DDL statement sends, from its parse tree, given the
/// relation it names as it stood before.
pub(crate) fn ddl_effects(h: &PgHandler, stmt: &N) -> (Vec<Inval>, Vec<(i64, Key)>) {
    let mut out = Vec::new();
    let mut dead: Vec<(i64, Key)> = Vec::new();
    let rel_of = |rv: &pb::RangeVar| -> Option<Rel> {
        let nsp = if rv.schemaname.is_empty() {
            PUBLIC
        } else {
            h.cr_namespace_oid(&rv.schemaname)?
        };
        h.cr_relation_in(nsp, &rv.relname)
    };
    let pg_class_row = |out: &mut Vec<Inval>, rel: &Rel| {
        out.push(Inval::Cat(Cache::RelOid, vec![K::O(rel.oid)]));
        out.push(Inval::Cat(
            Cache::RelNameNsp,
            vec![K::N(rel.name.clone()), K::O(rel.nsp)],
        ));
    };
    match stmt {
        N::AlterTableStmt(a) => {
            let Some(rv) = a.relation.as_ref() else {
                return (out, dead);
            };
            let Some(rel) = rel_of(rv) else {
                return (out, dead);
            };
            out.push(Inval::Rel(rel.oid));
            for c in &a.cmds {
                let Some(N::AlterTableCmd(cmd)) = c.node.as_ref() else {
                    continue;
                };
                if cmd.subtype == pb::AlterTableType::AtAddColumn as i32 {
                    // `relnatts` changes: the table's pg_class row; a new
                    // attribute row.
                    pg_class_row(&mut out, &rel);
                    out.push(Inval::Cat(
                        Cache::AttNum,
                        vec![K::O(rel.oid), K::O(rel.natts + 1)],
                    ));
                    // The name's negative entry, left by the collision check.
                    if let Some(N::ColumnDef(cd)) = cmd.def.as_ref().and_then(|d| d.node.as_ref()) {
                        out.push(Inval::Cat(
                            Cache::AttName,
                            vec![K::O(rel.oid), K::N(cd.colname.clone())],
                        ));
                    }
                } else if cmd.subtype == pb::AlterTableType::AtDropColumn as i32 {
                    if let Some((att, _, _)) = rel.columns.iter().find(|c| c.1 == cmd.name) {
                        out.push(Inval::Cat(Cache::AttNum, vec![K::O(rel.oid), K::O(*att)]));
                        out.push(Inval::Cat(
                            Cache::AttName,
                            vec![K::O(rel.oid), K::N(cmd.name.clone())],
                        ));
                        // The attribute's row is updated with a new name, out
                        // of place: its old index entries are dead.
                        dead.push((2659, vec![K::O(rel.oid), K::O(*att)]));
                        dead.push((2658, vec![K::O(rel.oid), K::N(cmd.name.clone())]));
                    }
                } else {
                    pg_class_row(&mut out, &rel);
                    out.push(Inval::CatPrefix(Cache::AttNum, vec![K::O(rel.oid)]));
                }
            }
        }
        N::CreateStmt(c) => {
            if let Some(rv) = c.relation.as_ref() {
                let nsp = if rv.schemaname.is_empty() {
                    PUBLIC
                } else {
                    h.cr_namespace_oid(&rv.schemaname).unwrap_or(PUBLIC)
                };
                out.push(Inval::Cat(
                    Cache::RelNameNsp,
                    vec![K::N(rv.relname.clone()), K::O(nsp)],
                ));
                out.push(Inval::Cat(
                    Cache::TypeNameNsp,
                    vec![K::N(rv.relname.clone()), K::O(nsp)],
                ));
            }
        }
        N::DropStmt(d) => {
            for o in &d.objects {
                let Some(N::List(l)) = o.node.as_ref() else {
                    continue;
                };
                let names = names_of(&l.items);
                let (schema, name) = match names.as_slice() {
                    [n] => (String::new(), n.clone()),
                    [s, n] => (s.clone(), n.clone()),
                    _ => continue,
                };
                let rv = pb::RangeVar {
                    schemaname: schema,
                    relname: name,
                    ..Default::default()
                };
                if let Some(rel) = rel_of(&rv) {
                    out.push(Inval::Rel(rel.oid));
                    pg_class_row(&mut out, &rel);
                    out.push(Inval::CatPrefix(Cache::AttNum, vec![K::O(rel.oid)]));
                    out.push(Inval::CatPrefix(Cache::StatRelAttInh, vec![K::O(rel.oid)]));
                    // Its rows are deleted: their index entries are dead.
                    dead.push((2662, vec![K::O(rel.oid)]));
                    dead.push((2663, vec![K::N(rel.name.clone()), K::O(rel.nsp)]));
                    for k in 1..=rel.natts {
                        dead.push((2659, vec![K::O(rel.oid), K::O(k)]));
                    }
                    for (_, name, _) in &rel.columns {
                        dead.push((2658, vec![K::O(rel.oid), K::N(name.clone())]));
                    }
                    if rel.kind != 'v' || rel.view.is_some() {
                        dead.push((2704, vec![K::N(rel.name.clone()), K::O(rel.nsp)]));
                    }
                    if rel.kind == 'r' {
                        dead.push((2704, vec![K::N(format!("_{}", rel.name)), K::O(rel.nsp)]));
                    }
                    for ix in &rel.indexes {
                        out.push(Inval::Rel(ix.oid));
                        dead.push((2662, vec![K::O(ix.oid)]));
                        dead.push((2679, vec![K::O(ix.oid)]));
                        dead.push((2678, vec![K::O(rel.oid)]));
                        for k in 1..=ix.natts {
                            dead.push((2659, vec![K::O(ix.oid), K::O(k)]));
                        }
                    }
                }
            }
        }
        N::IndexStmt(i) => {
            if let Some(rel) = i.relation.as_ref().and_then(rel_of) {
                out.push(Inval::Rel(rel.oid));
                pg_class_row(&mut out, &rel);
            }
        }
        N::VacuumStmt(v) => {
            for r in &v.rels {
                let Some(N::VacuumRelation(vr)) = r.node.as_ref() else {
                    continue;
                };
                if let Some(rel) = vr.relation.as_ref().and_then(rel_of) {
                    out.push(Inval::Rel(rel.oid));
                    pg_class_row(&mut out, &rel);
                    out.push(Inval::CatPrefix(Cache::StatRelAttInh, vec![K::O(rel.oid)]));
                }
            }
        }
        N::CreateFunctionStmt(f) => {
            let names = names_of(&f.funcname);
            if let Some(name) = names.last() {
                out.push(Inval::Cat(Cache::ProcNameArgsNsp, vec![K::N(name.clone())]));
            }
        }
        _ => {}
    }
    (out, dead)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_s_kind_is_its_shape() {
        let a = literal_shape("select v from t where id = 7 and n = 'a''b'");
        let b = literal_shape("select v from t where id = 12 and n = 'zz'");
        assert_eq!(a, b);
        assert_eq!(
            a.as_deref(),
            Some("select v from t where id = 1 and n = 's'")
        );
        // int4, int8 and numeric literals are different types.
        assert_ne!(
            literal_shape("select 1"),
            literal_shape("select 5000000000")
        );
        assert_eq!(literal_shape("select t1.a from t1"), None);
        // A number naming a column, a decimal, an escape string: no shape.
        assert_eq!(literal_shape("select a from t order by 1"), None);
        assert_eq!(literal_shape("select 1.5"), None);
        assert_eq!(literal_shape("select E'x'"), None);
        // A reg* literal is a name the input function looks up.
        assert_eq!(literal_shape("select 'pg_class'::regclass::oid"), None);
    }

    #[test]
    fn a_statement_naming_a_statistics_view_reads_the_counters() {
        assert!(reads_counters(
            "SELECT idx_scan FROM pg_catalog.PG_STAT_xact_sys_tables"
        ));
        assert!(reads_counters("select pg_stat_get_numscans(1259)"));
        assert!(reads_counters(
            "select heap_blks_read from pg_statio_sys_tables"
        ));
        assert!(!reads_counters("SELECT attname FROM pg_attribute"));
        assert!(!reads_counters("pg_sta"));
    }

    #[test]
    fn a_pattern_s_literal_has_no_shape() {
        assert_eq!(literal_shape("select a from t where a ~ '^(x)$'"), None);
        assert_eq!(literal_shape("select a from t where a like 'x'"), None);
    }

    #[test]
    fn a_pattern_s_fixed_prefix_is_found_as_postgresql_finds_it() {
        let exact = |s: &str| Prefix::Exact(s.to_string());
        // `like_fixed_prefix`: `%` and `_` are wildcards, a backslash
        // escapes, and a pattern without a wildcard is an exact match.
        assert_eq!(fixed_prefix(PatternOp::Like, "pg\\_am"), exact("pg_am"));
        assert_eq!(fixed_prefix(PatternOp::Like, "abc"), exact("abc"));
        assert_eq!(fixed_prefix(PatternOp::Like, "rpc_t"), Prefix::Partial);
        assert_eq!(fixed_prefix(PatternOp::Like, "%t"), Prefix::None);
        // `pg_regprefix` on an anchored literal: whole, or a prefix.
        assert_eq!(fixed_prefix(PatternOp::Regex, "^(rpc_t)$"), exact("rpc_t"));
        assert_eq!(fixed_prefix(PatternOp::Regex, "^rpc_t$"), exact("rpc_t"));
        assert_eq!(fixed_prefix(PatternOp::Regex, "^a\\.b$"), exact("a.b"));
        assert_eq!(fixed_prefix(PatternOp::Regex, "^(rpc.*)$"), Prefix::Partial);
        assert_eq!(fixed_prefix(PatternOp::Regex, "^rpc_t"), Prefix::Partial);
        assert_eq!(fixed_prefix(PatternOp::Regex, "rpc_t"), Prefix::None);
        assert_eq!(fixed_prefix(PatternOp::Regex, "^(a|b)$"), Prefix::None);
        assert_eq!(fixed_prefix(PatternOp::Regex, "^((abc))$"), exact("abc"));
        assert_eq!(fixed_prefix(PatternOp::Regex, "^ab+c$"), Prefix::Partial);
        assert_eq!(fixed_prefix(PatternOp::Regex, "^ab\\$"), Prefix::Partial);
        assert_eq!(fixed_prefix(PatternOp::Other, "^(x)$"), Prefix::None);
    }

    #[test]
    fn a_reg_literal_s_names_are_parsed_as_postgresql_parses_them() {
        assert_eq!(
            qualified_names("Pg_Catalog.\"My \"\"T\"\"\""),
            Some(vec!["pg_catalog".to_string(), "My \"T\"".to_string()])
        );
        assert_eq!(qualified_names("a..b"), None);
        assert_eq!(qualified_names("\"open"), None);
        assert_eq!(
            string_literal(&N::AConst(pb::AConst {
                val: Some(pb::a_const::Val::Sval(pb::String { sval: "now".into() })),
                ..Default::default()
            })),
            Some("now".to_string())
        );
    }
}
