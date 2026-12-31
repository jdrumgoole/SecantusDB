//! Each B-tree index's pages (RP-196), kept beside its table's heap: the
//! [`crate::btree_model`] of every index, fed by the heap's writes. A
//! non-HOT tuple version adds an index tuple to each of the table's
//! B-trees (a partial index's when its predicate holds), VACUUM's index
//! pass removes the TIDs its heap pass found dead, and CREATE INDEX, a
//! rewrite or a first touch builds one from the rows as they stand.
//!
//! The pages are what `pg_relation_size` of an index answers, and what
//! CREATE INDEX, a VACUUM that ran its index pass, and ANALYZE record in
//! the index's `pg_class` row.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use bson::{Bson, Document};
use pgwire::error::PgWireResult;

use crate::btree_model::{BTree, Extent, Shape};
use crate::PgHandler;

/// The B-tree operator families that are "equal image"
/// (`btequalimage`), which deduplication needs; PostgreSQL 15.19's list
/// by the column types they serve.
fn equal_image(pg_type: &str) -> bool {
    matches!(
        pg_type,
        "int2"
            | "int4"
            | "int8"
            | "oid"
            | "text"
            | "varchar"
            | "bpchar"
            | "name"
            | "bool"
            | "bytea"
            | "char"
            | "date"
            | "timestamp"
            | "timestamptz"
            | "time"
            | "timetz"
            | "uuid"
            | "inet"
            | "cidr"
            | "macaddr"
            | "macaddr8"
            | "money"
            | "bit"
            | "varbit"
            | "tid"
            | "pg_lsn"
            | "xid8"
            | "oidvector"
    ) || secantus_pgplan::is_user_enum(pg_type)
}

/// One B-tree index of a table, as the model needs it.
#[derive(Debug)]
pub(crate) struct IndexShape {
    pub(crate) oid: i64,
    pub(crate) name: String,
    /// The stored fields its tuples hold: its key columns', then its
    /// INCLUDE columns'.
    fields: Vec<String>,
    /// Each field's type, typmod and `(typlen, typalign)`; `None` for an
    /// expression's, sized by its value.
    types: Vec<Option<crate::heap::Laid>>,
    nkey: usize,
    desc: Vec<bool>,
    nulls_first: Vec<bool>,
    unique: bool,
    dedup: bool,
    /// A partial index's predicate, as a storage filter.
    predicate: Option<Document>,
    /// One no storage filter expresses (`a % 2 = 0`), evaluated per row
    /// (RP-236).
    computed: Option<secantus_pgplan::ColumnExpr>,
    /// An expression index's key expressions, one per key column: each
    /// row's key is computed from them, as `FormIndexDatum` does (RP-1796).
    /// The hidden field that stores them is written only after a row is
    /// stamped, so it cannot be read for the key.
    exprs: Option<Vec<secantus_pgplan::ColumnExpr>>,
}

impl Shape for IndexShape {
    fn nkeyatts(&self) -> usize {
        self.nkey
    }

    fn cmp_attr(&self, attr: usize, a: &Bson, b: &Bson) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let (an, bn) = (matches!(a, Bson::Null), matches!(b, Bson::Null));
        let first = self.nulls_first.get(attr).copied().unwrap_or(false);
        let ord = match (an, bn) {
            (true, true) => return Ordering::Equal,
            (true, false) => {
                return if first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (false, true) => {
                return if first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            // Integers, the common key, compare as integers.
            _ => match (a, b) {
                (Bson::Int32(x), Bson::Int32(y)) => x.cmp(y),
                (Bson::Int64(x), Bson::Int64(y)) => x.cmp(y),
                (Bson::Int32(x), Bson::Int64(y)) => i64::from(*x).cmp(y),
                (Bson::Int64(x), Bson::Int32(y)) => x.cmp(&i64::from(*y)),
                // As `compare_values` orders them, without its walk through
                // the other kinds (a uuid or text key's every comparison).
                (Bson::String(x), Bson::String(y)) => x.cmp(y),
                (Bson::Binary(x), Bson::Binary(y)) if !secantus_pgplan::vector::is_vector(a) => {
                    x.bytes.cmp(&y.bytes)
                }
                _ => crate::compare_values(a, b),
            },
        };
        if self.desc.get(attr).copied().unwrap_or(false) {
            ord.reverse()
        } else {
            ord
        }
    }

    fn tuple_size(&self, attrs: &[Bson]) -> i64 {
        crate::heap::index_tuple_len(&self.types[..attrs.len()], attrs) as i64
    }

    fn dedup(&self) -> bool {
        self.dedup
    }

    fn unique(&self) -> bool {
        self.unique
    }
}

impl IndexShape {
    /// A row's index tuple key, or `None` when a partial index's predicate
    /// leaves the row out.
    /// Its key columns' stored fields.
    /// A UNIQUE (or primary-key) index.
    /// `_bt_allequalimage`: no INCLUDE columns, and every key column's
    /// operator class is "equal image".
    pub(crate) fn allequalimage(&self) -> bool {
        self.dedup
    }

    pub(crate) fn is_unique(&self) -> bool {
        self.unique
    }

    pub(crate) fn key_fields(&self) -> &[String] {
        &self.fields[..self.nkey.min(self.fields.len())]
    }

    /// Its INCLUDE columns' stored fields, after the keys.
    pub(crate) fn include_fields(&self) -> &[String] {
        &self.fields[self.nkey.min(self.fields.len())..]
    }

    /// Key column `i` is `DESC`.
    pub(crate) fn descending(&self, i: usize) -> bool {
        self.desc.get(i).copied().unwrap_or(false)
    }

    /// Key column `i` is `NULLS FIRST`.
    pub(crate) fn nulls_first(&self, i: usize) -> bool {
        self.nulls_first.get(i).copied().unwrap_or(false)
    }

    /// Is it partial, or over an expression? (A scan of it the SSI model
    /// does not follow.)
    /// A partial index's predicate as a storage filter, when it is no more
    /// than that (no computed part, and every field typed).
    pub(crate) fn plain_predicate(&self) -> Option<&Document> {
        if self.computed.is_some()
            || self.exprs.is_some()
            || !self.types.iter().all(Option::is_some)
        {
            return None;
        }
        self.predicate.as_ref()
    }

    /// The order a forward scan of this index reads its keys in, as sort
    /// keys over the stored fields; `None` for an index that is not plain.
    pub(crate) fn order_keys(
        &self,
        def: &secantus_pgcatalog::TableDef,
    ) -> Option<Vec<secantus_pgplan::OrderKey>> {
        if !self.is_plain() {
            return None;
        }
        Some(
            self.key_fields()
                .iter()
                .enumerate()
                .map(|(i, f)| secantus_pgplan::OrderKey {
                    junk: false,
                    field: f.clone(),
                    ascending: !self.desc.get(i).copied().unwrap_or(false),
                    nulls: if self.nulls_first.get(i).copied().unwrap_or(false) {
                        secantus_pgplan::Nulls::First
                    } else {
                        secantus_pgplan::Nulls::Last
                    },
                    jsonb: def
                        .columns
                        .iter()
                        .any(|c| &c.field() == f && c.pg_type == "jsonb"),
                    bpchar: def
                        .columns
                        .iter()
                        .any(|c| &c.field() == f && c.pg_type == "bpchar"),
                    expr: None,
                })
                .collect(),
        )
    }

    /// A partial index: one with a predicate, a storage filter's or a
    /// computed one.
    pub(crate) fn is_partial(&self) -> bool {
        self.predicate.is_some() || self.computed.is_some()
    }

    /// The columns a partial index's predicate reads, whether a storage
    /// filter or a computed one; `None` where that cannot be told.
    pub(crate) fn predicate_reads(&self) -> Option<Vec<String>> {
        let mut out = Vec::new();
        if let Some(p) = &self.predicate {
            crate::filter_fields(p, &mut out)?;
        }
        if let Some(e) = &self.computed {
            let mut keys = HashSet::new();
            if !secantus_pgplan::joins::expr_reads(e, &mut keys) {
                return None;
            }
            out.extend(keys);
        }
        Some(out)
    }

    pub(crate) fn is_plain(&self) -> bool {
        self.predicate.is_none()
            && self.computed.is_none()
            && self.exprs.is_none()
            && self.types.iter().all(Option::is_some)
    }

    pub(crate) fn key_of(&self, doc: &Document) -> Option<Vec<Bson>> {
        if let Some(p) = &self.predicate {
            let empty = secantus_core::vars::Vars::new();
            if !secantus_core::query::matches(doc, p, &empty, None).unwrap_or(false) {
                return None;
            }
        }
        if let Some(e) = &self.computed {
            if !matches!(
                secantus_pgplan::apply_row_expr(e, doc),
                Ok(Bson::Boolean(true))
            ) {
                return None;
            }
        }
        if let Some(exprs) = &self.exprs {
            // A key whose expression errors was refused when the row was
            // written; NULL keeps the model total.
            let mut key: Vec<Bson> = exprs
                .iter()
                .map(|e| secantus_pgplan::apply_row_expr(e, doc).unwrap_or(Bson::Null))
                .collect();
            key.extend(self.include_fields().iter().map(|f| field_value(doc, f)));
            return Some(key);
        }
        Some(self.fields.iter().map(|f| field_value(doc, f)).collect())
    }
}

/// A stored field's value, `_id.a` read inside a composite key's `_id`
/// when the row is not flattened.
fn field_value(doc: &Document, field: &str) -> Bson {
    if let Some(v) = doc.get(field) {
        return v.clone();
    }
    if let Some(sub) = field.strip_prefix("_id.") {
        if let Some(Bson::Document(id)) = doc.get("_id") {
            return id.get(sub).cloned().unwrap_or(Bson::Null);
        }
    }
    Bson::Null
}

thread_local! {
    /// A heap rewrite in progress: its rows are stamped as new tuples, but
    /// the indexes are rebuilt after it, not added to.
    static REWRITING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// A rewrite happened in this statement, so its indexes are rebuilt.
    static REWROTE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run a heap rewrite: no index tuples are added while it runs, and the
/// statement reindexes the table after (`ATRewriteTable`, `reindex_relation`).
pub(crate) fn rewriting<T>(f: impl FnOnce() -> T) -> T {
    let was = REWRITING.with(|r| r.replace(true));
    let out = f();
    REWRITING.with(|r| r.set(was));
    REWROTE.with(|r| r.set(true));
    out
}

/// Whether a rewrite happened since the last ask.
pub(crate) fn take_rewrote() -> bool {
    REWROTE.with(|r| r.replace(false))
}

/// An index: its store, database and oid.
type Key = (usize, String, i64);

type Models = HashMap<Key, BTree>;

fn models() -> &'static Mutex<Models> {
    static MODELS: OnceLock<Mutex<Models>> = OnceLock::new();
    MODELS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The indexes whose model a DROP ended since the last checkpoint: what is
/// saved of one still says it is the index's, and lacks what the model had
/// changed. A DROP rolled back asks for it again.
fn forgotten() -> std::sync::MutexGuard<'static, HashSet<Key>> {
    static FORGOTTEN: OnceLock<Mutex<HashSet<Key>>> = OnceLock::new();
    FORGOTTEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Of each index with no model yet, whose saved pages are its own: its saved
/// extent, once a statement has asked, and the lookups
/// ([`PgHandler::btree_key_scanned`]) that did without its pages.
fn extents() -> std::sync::MutexGuard<'static, HashMap<Key, (Extent, u32)>> {
    static EXTENTS: OnceLock<Mutex<HashMap<Key, (Extent, u32)>>> = OnceLock::new();
    EXTENTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A store is opened: one closed before at the same address left its models.
pub(crate) fn forget_store(store: usize) {
    models()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(s, _, _), _| *s != store);
    forgotten().retain(|(s, _, _)| *s != store);
    extents().retain(|(s, _, _), _| *s != store);
}

/// By store, database and -- for a block that changed the catalog, whose
/// shapes are its own -- the backend.
type ShapeMemo =
    HashMap<(usize, String, Option<i32>), (u64, Arc<HashMap<String, Vec<Arc<IndexShape>>>>)>;

fn shape_memo() -> &'static Mutex<ShapeMemo> {
    static MEMO: OnceLock<Mutex<ShapeMemo>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(HashMap::new()))
}

impl PgHandler {
    pub(crate) fn store_id(&self) -> usize {
        Arc::as_ptr(&self.storage) as usize
    }

    /// Every B-tree of this database's tables, by table, memoised for the
    /// catalog version (the index list reads every table's catalog).
    fn btree_shapes_all(&self) -> Arc<HashMap<String, Vec<Arc<IndexShape>>>> {
        let version = crate::catalog_cache()
            .version
            .load(std::sync::atomic::Ordering::SeqCst);
        // Not while a statement changes the catalog, whose version moves
        // only at its end. A block that changed it keeps a memo of its own:
        // every catalog-changing statement moves the version, its own
        // uncommitted ones too.
        let mid_ddl = self
            .catalog_statements
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0;
        let own = self
            .block_wrote_catalog()
            .then(|| self.backend_pid.load(std::sync::atomic::Ordering::Relaxed));
        let key = (self.store_id(), self.db().to_string(), own);
        if !mid_ddl {
            if let Some((v, m)) = shape_memo()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
            {
                if *v == version {
                    return Arc::clone(m);
                }
            }
        }
        let mut by_table: HashMap<String, Vec<Arc<IndexShape>>> = HashMap::new();
        for ix in self.index_relations() {
            if let Some(shape) = self.btree_shape(&ix) {
                by_table
                    .entry(ix.table.name.clone())
                    .or_default()
                    .push(Arc::new(shape));
            }
        }
        let m = Arc::new(by_table);
        if !mid_ddl {
            shape_memo()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, (version, Arc::clone(&m)));
        }
        m
    }

    pub(crate) fn btree_shapes(&self, table: &str) -> Vec<Arc<IndexShape>> {
        if table.starts_with("__") {
            return Vec::new();
        }
        // While a statement changes the catalog, only this table's
        // (RP-921): nothing is memoised then, and every table's list
        // re-reads the whole catalog.
        if self.in_catalog_statement() {
            return self
                .table_index_relations_of(table)
                .iter()
                .filter_map(|ix| self.btree_shape(ix))
                .map(Arc::new)
                .collect();
        }
        self.btree_shapes_all()
            .get(table)
            .cloned()
            .unwrap_or_default()
    }

    fn btree_shape(&self, ix: &crate::IndexRelation) -> Option<IndexShape> {
        // One a failed CONCURRENTLY build left takes no tuples and serves no
        // scan (`indisready` / `indisvalid` false, RP-1454).
        if !ix.ready {
            return None;
        }
        let def = &ix.table;
        let column_type = |field: &str| -> Option<crate::heap::Laid> {
            def.columns
                .iter()
                .find(|c| c.field() == field || (c.pk && c.key_field() == field))
                .map(|c| crate::heap::Laid::of(&c.pg_type, c.typmod))
        };
        let (mut fields, mut desc, mut nulls_first) = (Vec::new(), Vec::new(), Vec::new());
        let mut include: Vec<String> = Vec::new();
        let mut predicate = None;
        let mut computed = None;
        let mut exprs: Option<Vec<secantus_pgplan::ColumnExpr>> = None;
        let mut unique = ix.unique;
        if ix.primary {
            // A written-`bpchar` key is keyed trimmed in its key field
            // (RP-693), which a WHERE comparing it reads (RP-1588).
            for c in secantus_pgplan::ordered_pk_columns(def) {
                fields.push(c.key_field());
                desc.push(false);
                nulls_first.push(false);
            }
            if let Ok(inc) = def.extra.get_array("pk_include") {
                for c in inc.iter().filter_map(Bson::as_str) {
                    if let Some(f) = def.field_of(c) {
                        include.push(f);
                    }
                }
            }
        } else if ix.exclusion {
            // An EXCLUDE constraint's index is a B-tree only when it says so.
            let u = def.unique_constraints.iter().find(|u| u.name == ix.name)?;
            if u.exclusion_method.as_deref().unwrap_or("gist") != "btree" {
                return None;
            }
            for c in &u.columns {
                fields.push(def.field_of(c)?);
                desc.push(false);
                nulls_first.push(false);
            }
            unique = false;
        } else {
            // A partition's copy is built from its ancestor's definition.
            let (owner, name) = ix
                .origin
                .as_ref()
                .map_or((&def.name, &ix.name), |(t, n)| (t, n));
            let stored = self
                .storage
                .list_indexes(self.db(), owner)
                .ok()?
                .into_iter()
                .find(|d| d.get_str("name") == Ok(name.as_str()))?;
            let opt = |k: &str| {
                stored.get(k).cloned().or_else(|| {
                    stored
                        .get_document("options")
                        .ok()
                        .and_then(|o| o.get(k).cloned())
                })
            };
            if opt("sqlMethod")
                .as_ref()
                .and_then(Bson::as_str)
                .is_some_and(|m| m != "btree")
            {
                return None;
            }
            // An expression index: its key columns are its expressions
            // (`sqlExpressions`, every key, a plain column's too), each
            // computed per row; its predicate is the SQL one, evaluated per
            // row, not the storage filter on the hidden field (RP-1796).
            if let Some((sqls, _)) = Self::index_expressions(&stored) {
                let planned = sqls
                    .iter()
                    .map(|e| secantus_pgplan::plan_check_expression(e, def).ok())
                    .collect::<Option<Vec<_>>>()?;
                let key = stored.get_document("key").ok()?;
                let (hidden, dir) = key.iter().next()?;
                let d = matches!(dir, Bson::Int32(n) if *n < 0)
                    || matches!(dir, Bson::Int64(n) if *n < 0);
                // Each key labelled with the field that stores it, a plain
                // column's own (RP-1797), which an ORDER BY's keys are
                // matched against; one field for all where the key document
                // holds fewer (a column named twice).
                let stored_fields: Vec<String> = key.keys().cloned().collect();
                let label = |i: usize| {
                    if stored_fields.len() == planned.len() {
                        stored_fields[i].clone()
                    } else {
                        hidden.clone()
                    }
                };
                let key_sql: Vec<String> = opt("sqlKeys")
                    .and_then(|b| b.as_array().cloned())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_ascii_uppercase))
                    .collect();
                for i in 0..planned.len() {
                    let sql = key_sql.get(i).map(String::as_str).unwrap_or("");
                    let di = sql.ends_with(" DESC")
                        || sql.contains(" DESC ")
                        || (planned.len() == 1 && d);
                    let nf = if sql.contains(" NULLS FIRST") {
                        true
                    } else if sql.contains(" NULLS LAST") {
                        false
                    } else {
                        di
                    };
                    fields.push(label(i));
                    desc.push(di);
                    nulls_first.push(nf);
                }
                if let Some(Bson::Array(inc)) = opt("include") {
                    for c in inc.iter().filter_map(Bson::as_str) {
                        include.push(def.field_of(c).unwrap_or_else(|| c.to_string()));
                    }
                }
                if let Some(Bson::String(sql)) = opt("sqlPredicate") {
                    computed = Some(secantus_pgplan::plan_check_expression(&sql, def).ok()?);
                }
                exprs = Some(planned);
            }
            let key = stored.get_document("key").ok()?;
            let key_sql: Vec<String> = opt("sqlKeys")
                .and_then(|b| b.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            for (i, (f, dir)) in key.iter().enumerate().filter(|_| exprs.is_none()) {
                let sql = key_sql.get(i).map(|s| s.to_ascii_uppercase());
                // An index on one expression keeps its field ascending in
                // storage; its key as written says `DESC`.
                let d = matches!(dir, Bson::Int32(n) if *n < 0)
                    || matches!(dir, Bson::Int64(n) if *n < 0)
                    || sql
                        .as_deref()
                        .is_some_and(|s| s.ends_with(" DESC") || s.contains(" DESC NULLS "));
                let nf = match sql.as_deref() {
                    Some(s) if s.contains(" NULLS FIRST") => true,
                    Some(s) if s.contains(" NULLS LAST") => false,
                    _ => d,
                };
                fields.push(f.clone());
                desc.push(d);
                nulls_first.push(nf);
            }
            if let (None, Some(Bson::Array(inc))) = (&exprs, opt("include")) {
                for c in inc.iter().filter_map(Bson::as_str) {
                    include.push(def.field_of(c).unwrap_or_else(|| c.to_string()));
                }
            }
            // The SQL predicate, not the clauses that keep a unique
            // index's NULLs distinct in storage.
            if let (Some(Bson::String(sql)), None) =
                (opt("sqlPredicate"), opt("partialFilterExpression"))
            {
                computed = secantus_pgplan::plan_check_expression(&sql, def).ok();
            }
            if opt("sqlPredicate").is_some() && exprs.is_none() {
                if let Some(Bson::Document(p)) = opt("partialFilterExpression") {
                    let pred = if opt("sqlNullsDistinct").is_some() {
                        p.get_array("$and")
                            .ok()
                            .and_then(|a| a.last())
                            .and_then(Bson::as_document)
                            .cloned()
                            .unwrap_or(p)
                    } else {
                        p
                    };
                    predicate = Some(pred);
                }
            }
        }
        let nkey = fields.len();
        let mut types: Vec<Option<crate::heap::Laid>> = match &exprs {
            // Each expression's tuple attribute is its result type's.
            Some(es) => es
                .iter()
                .map(|e| {
                    Some(crate::heap::Laid::of(
                        secantus_pgplan::column_expr_type(e),
                        -1,
                    ))
                })
                .collect(),
            None => fields.iter().map(|f| column_type(f)).collect(),
        };
        let dedup = include.is_empty()
            && types
                .iter()
                .all(|t| t.as_ref().is_some_and(|l| equal_image(&l.pg_type)));
        // A key column's tuple attribute is its opclass's `opckeytype` where
        // it has one: `name_ops`, the only B-tree opclass a `name` takes,
        // keeps a `cstring`, its bytes and a NUL (an INCLUDE column keeps
        // its own type, `ConstructTupleDescriptor`).
        for t in types.iter_mut().flatten() {
            if t.pg_type.trim_start_matches("pg_catalog.") == "name" {
                *t = crate::heap::Laid::of("cstring", -1);
            }
        }
        for f in include {
            types.push(column_type(&f));
            fields.push(f);
        }
        Some(IndexShape {
            oid: ix.oid,
            name: ix.name.clone(),
            fields,
            types,
            nkey,
            desc,
            nulls_first,
            unique,
            dedup,
            predicate,
            computed,
            exprs,
        })
    }

    /// The model of `shape`, built from `table`'s rows as CREATE INDEX
    /// would when there is none yet.
    pub(crate) fn with_btree<T>(
        &self,
        table: &str,
        shape: &IndexShape,
        f: impl FnOnce(&mut BTree) -> T,
    ) -> PgWireResult<T> {
        let key = (self.store_id(), self.db().to_string(), shape.oid);
        {
            let mut m = models().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = m.get_mut(&key) {
                return Ok(f(t));
            }
        }
        let kept = !forgotten().contains(&key);
        let model = match self.saved_btree(shape.oid) {
            Some((saved, true)) if kept => saved,
            Some((saved, _)) => self.reconcile_btree(table, shape, saved)?,
            None => BTree::build(shape, self.btree_entries(table, shape)?),
        };
        let mut m = models().lock().unwrap_or_else(|e| e.into_inner());
        let t = m.entry(key).or_insert(model);
        Ok(f(t))
    }

    /// [`Self::with_btree`] for its extent alone. An index whose saved pages
    /// are its own ([`crate::heap_store::RUN`]) has it beside them, and the
    /// pages, as many as the table's rows make them, are not read.
    pub(crate) fn btree_extent(&self, table: &str, shape: &IndexShape) -> PgWireResult<Extent> {
        let key = (self.store_id(), self.db().to_string(), shape.oid);
        let loaded = models()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .map(BTree::extent);
        if let Some(extent) = loaded {
            return Ok(extent);
        }
        if !forgotten().contains(&key) {
            let known = extents().get(&key).map(|(extent, _)| *extent);
            if let Some(extent) = known {
                return Ok(extent);
            }
            if let Some(extent) = self.saved_extent(shape.oid) {
                extents().insert(key, (extent, 0));
                return Ok(extent);
            }
        }
        self.with_btree(table, shape, |t| t.extent())
    }

    /// The extent saved of index `oid`, if it is the index's.
    fn saved_extent(&self, oid: i64) -> Option<Extent> {
        let tree = bson::doc! { "_id": oid.to_string() };
        let found = self
            .storage
            .find_matching(self.db(), COLLECTION, &tree)
            .ok()?;
        let tree = crate::decode_doc(found.first()?).ok()?;
        self.of_this_run(&tree)
            .then(|| BTree::extent_from(&tree))
            .flatten()
    }

    /// Whether the index `tree` was saved of has changed since only as its
    /// models say ([`crate::heap_store::RUN`]).
    fn of_this_run(&self, tree: &Document) -> bool {
        let of = tree.get_i64("run").ok();
        of.is_some() && crate::heap_store::run(&self.storage, self.db()).is_ok_and(|run| run == of)
    }

    /// The model the last checkpoint saved of index `oid`, and whether the
    /// index is still that.
    fn saved_btree(&self, oid: i64) -> Option<(BTree, bool)> {
        let docs: Vec<Document> = self
            .storage
            .find_matching(self.db(), COLLECTION, &bson::doc! { "index": oid })
            .ok()?
            .iter()
            .filter_map(|b| crate::decode_doc(b).ok())
            .collect();
        let current = docs
            .iter()
            .any(|d| !d.contains_key("block") && self.of_this_run(d));
        Some((BTree::from_docs(&docs)?, current))
    }

    /// A saved model made true to the rows: a row placed after the save
    /// (not heap-only) takes the tuple its insert would have; a tuple whose
    /// row went after the save stays, dead, as it would until VACUUM.
    fn reconcile_btree(
        &self,
        table: &str,
        shape: &IndexShape,
        mut t: BTree,
    ) -> PgWireResult<BTree> {
        let have = t.tids();
        let heap_only = self.heap_only_tids(table);
        let mut missing: Vec<(Vec<Bson>, i64)> = self
            .btree_entries(table, shape)?
            .into_iter()
            .filter(|(_, c)| !have.contains(c) && !heap_only.contains(c))
            .collect();
        missing.sort_by_key(|(_, c)| *c);
        for (key, ctid) in missing {
            t.insert(shape, key, ctid);
        }
        Ok(t)
    }

    /// The index tuples CREATE INDEX makes of `table`'s rows: `(key, ctid)`
    /// of each row the predicate admits.
    fn btree_entries(
        &self,
        table: &str,
        shape: &IndexShape,
    ) -> PgWireResult<Vec<(Vec<Bson>, i64)>> {
        self.prune_pages(table, None)?;
        self.map_rows(table, |_, _, d| {
            Some((shape.key_of(d)?, crate::heap::ctid_of(d)?))
        })
    }

    /// An index scan of `table` through `shape` for `filter` (an
    /// index-only one too, while the heap is not all-visible): it marks the
    /// entries it passes whose heap versions are dead to all
    /// (`kill_prior_tuple`, `_bt_killitems`), which a later insert into a
    /// full leaf then deletes before it splits (RP-196).
    pub(crate) fn btree_index_scanned(
        &self,
        table: &str,
        shape: &IndexShape,
        filter: &Document,
    ) -> PgWireResult<()> {
        if REWRITING.with(|r| r.get()) {
            return Ok(());
        }
        let dead = self.dead_index_tids(table)?;
        if dead.is_empty() {
            return Ok(());
        }
        let ranges = crate::serializable::index_scan_ranges(shape, filter);
        self.with_btree(table, shape, |t| {
            for (lo, hi) in &ranges {
                t.kill_items(
                    shape,
                    lo.as_ref().map(|(v, i)| (v, *i)),
                    hi.as_ref().map(|(v, i)| (v, *i)),
                    &|x| dead.contains(&x),
                );
            }
        })
    }

    /// [`Self::btree_index_scanned`] for a scan that returns at most one row
    /// -- a lookup by a unique key -- which learns of the versions behind
    /// that key's entries only: reading the whole heap's dead versions for
    /// every primary-key lookup is what kept them unmarked (RP-196).
    pub(crate) fn btree_key_scanned(
        &self,
        table: &str,
        shape: &IndexShape,
        filter: &Document,
        live: &[i64],
    ) -> PgWireResult<()> {
        if REWRITING.with(|r| r.get()) {
            return Ok(());
        }
        let key = (self.store_id(), self.db().to_string(), shape.oid);
        let loaded = models()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key);
        // The first lookups do not read the index's pages to learn that none
        // of its entries is dead. Later ones do, once: from then on the
        // entries of one key are fewer than the heap's pages.
        if !loaded {
            let few = extents().get_mut(&key).is_some_and(|(_, lookups)| {
                *lookups += 1;
                *lookups <= 32
            });
            if few && self.heap_none_dead(table)? {
                return Ok(());
            }
        }
        let ranges = crate::serializable::index_scan_ranges(shape, filter);
        let tids = self.with_btree(table, shape, |t| {
            ranges
                .iter()
                .flat_map(|(lo, hi)| {
                    t.tids_in(
                        shape,
                        lo.as_ref().map(|(v, i)| (v, *i)),
                        hi.as_ref().map(|(v, i)| (v, *i)),
                    )
                })
                .collect::<Vec<i64>>()
        })?;
        // The entry of the row the lookup returned is live; only the others
        // can name a dead version, and usually there are none.
        let others: Vec<i64> = tids.into_iter().filter(|t| !live.contains(t)).collect();
        if others.is_empty() {
            return Ok(());
        }
        let dead = self.dead_index_tids_among(table, &others)?;
        if dead.is_empty() {
            return Ok(());
        }
        self.with_btree(table, shape, |t| {
            for (lo, hi) in &ranges {
                t.kill_items(
                    shape,
                    lo.as_ref().map(|(v, i)| (v, *i)),
                    hi.as_ref().map(|(v, i)| (v, *i)),
                    &|x| dead.contains(&x),
                );
            }
        })
    }

    /// New tuple versions of `table` that are not heap-only: each B-tree
    /// takes an index tuple for each (`ExecInsertIndexTuples`).
    pub(crate) fn btree_insert_versions(
        &self,
        table: &str,
        versions: &[(&Document, Option<&Document>, i64)],
    ) -> PgWireResult<()> {
        if versions.is_empty() || REWRITING.with(|r| r.get()) {
            return Ok(());
        }
        let shapes = self.btree_shapes(table);
        if shapes.is_empty() {
            return Ok(());
        }
        for shape in shapes {
            // Each new tuple, and whether the UPDATE left this index's key as
            // it was (the executor's `indexUnchanged` hint).
            let keys: Vec<(Vec<Bson>, bool, i64)> = versions
                .iter()
                .filter_map(|(d, old, ctid)| {
                    let key = shape.key_of(d)?;
                    let unchanged = old.and_then(|o| shape.key_of(o)).is_some_and(|k| k == key);
                    Some((key, unchanged, *ctid))
                })
                .collect();
            if keys.is_empty() {
                continue;
            }
            // What the unique check and simple and bottom-up deletion may
            // remove: the heap is read, before the tree is changed and with no
            // B-tree held (RP-196), for the TIDs these inserts can ask about
            // only -- the whole heap read once per command made a run of
            // one-row inserts quadratic (RP-014).
            let pending: i64 = keys
                .iter()
                .map(|(key, _, _)| BTree::key_tuple_size(&*shape, key))
                .sum();
            // When no TID needs the heap's answer -- the common case, a new
            // key on a leaf with room -- the heap is not read (its answer
            // for no TIDs is that none is dead), so a single version goes in
            // under the same hold of the tree, from where the candidates'
            // search already landed (RP-014). Otherwise the tree is let go
            // while the heap is read, as below.
            let mut keys = Some(keys);
            let done = self.with_btree(table, &shape, |t| {
                let all = keys.as_ref().expect("the keys");
                let mut descents = Vec::with_capacity(all.len());
                let mut c: Vec<i64> = Vec::new();
                for (key, _, ctid) in all {
                    let (tids, descent) = t.candidate_tids_descending(&*shape, key, *ctid, pending);
                    c.extend(tids);
                    descents.push(descent);
                }
                c.sort_unstable();
                c.dedup();
                if !c.is_empty() || all.len() != 1 {
                    return Err(c);
                }
                let (key, unchanged, ctid) = keys.take().expect("the keys").pop().expect("one key");
                t.ssi_events.clear();
                t.insert_descended(
                    &*shape,
                    key,
                    ctid,
                    unchanged,
                    &|_| false,
                    descents.pop().flatten(),
                );
                Ok(std::mem::take(&mut t.ssi_events))
            })?;
            let events = match done {
                Ok(events) => events,
                Err(candidates) => {
                    let keys = keys.take().expect("the keys");
                    let dead = self.dead_index_tids_among(table, &candidates)?;
                    // A model built here is of the rows already stored, which
                    // these versions are not yet among.
                    self.with_btree(table, &shape, |t| {
                        t.ssi_events.clear();
                        for (key, unchanged, ctid) in keys {
                            t.insert_deleting(&*shape, key, ctid, unchanged, &|t| {
                                dead.contains(&t)
                            });
                        }
                        std::mem::take(&mut t.ssi_events)
                    })?
                }
            };
            // What SSI hears of the inserts (`_bt_doinsert`, `_bt_split`):
            // a split moves its page's locks to the new half too, whoever
            // splits, and each insert checks the page it landed on.
            for e in events {
                match e {
                    crate::btree_model::SsiEvent::Split(old, new) => {
                        self.ssi_page_split(shape.oid, old, new)
                    }
                    // A unique index checks after its uniqueness is
                    // decided, which a write conflict leaves undecided.
                    crate::btree_model::SsiEvent::Landed(leaf) if shape.unique() => {
                        self.ssi_defer_unique(shape.oid, leaf)
                    }
                    crate::btree_model::SsiEvent::Landed(leaf) => {
                        self.ssi_index_insert(shape.oid, leaf)?
                    }
                }
            }
        }
        Ok(())
    }

    /// `_bt_check_unique` before it raises a duplicate of `row`: an SSI
    /// conflict-in on the leaf each unique index would put its key on, so a
    /// SERIALIZABLE failure is not masked by the 23505. Every unique index
    /// is checked, where PostgreSQL stops at the violated one; the stored
    /// error names the index only by its storage name.
    pub(crate) fn ssi_duplicate(&self, table: &str, row: &Document) -> PgWireResult<()> {
        if !self.ssi_tracking() {
            return Ok(());
        }
        for shape in self.btree_shapes(table) {
            if !shape.unique() {
                continue;
            }
            let Some(key) = shape.key_of(row) else {
                continue;
            };
            if let Some(leaf) = self.with_btree(table, &shape, |t| t.unique_leaf(&*shape, &key))? {
                self.ssi_index_insert(shape.oid, leaf)?;
            }
        }
        Ok(())
    }

    /// The names of `table`'s B-trees.
    pub(crate) fn btree_names(&self, table: &str) -> Vec<String> {
        self.btree_shapes(table)
            .iter()
            .map(|s| s.name.clone())
            .collect()
    }

    fn set_model(&self, oid: i64, model: BTree) {
        let key = (self.store_id(), self.db().to_string(), oid);
        models()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, model);
    }

    /// Build `table`'s B-trees afresh from its rows -- those `only` names,
    /// or every one -- and record each as `index_update_stats` does: its
    /// pages and the heap tuples it indexed.
    fn btree_build_record(&self, table: &str, only: Option<&[String]>) -> PgWireResult<()> {
        for shape in self.btree_shapes(table) {
            if only.is_some_and(|names| !names.contains(&shape.name)) {
                continue;
            }
            let entries = self.btree_entries(table, &shape)?;
            let tuples = entries.len() as f64;
            let built = BTree::build(&*shape, entries);
            let pages = built.pages();
            self.set_model(shape.oid, built);
            self.record_index_size(table, &shape.name, pages, tuples)?;
        }
        Ok(())
    }

    /// The B-trees of `table` a statement made (not among `before`), each
    /// built over the rows and recorded: CREATE INDEX, CREATE TABLE's and
    /// ALTER TABLE's constraints.
    pub(crate) fn btree_built(&self, table: &str, before: &[String]) -> PgWireResult<()> {
        let new_hash: Vec<String> = self
            .hash_index_shapes(table)
            .into_iter()
            .map(|s| s.name)
            .filter(|n| !before.contains(n))
            .collect();
        if !new_hash.is_empty() {
            let sizes = self.hash_built(table, Some(&new_hash));
            self.record_hash_sizes(table, sizes)?;
        }
        let new_am: Vec<String> = self
            .am_shapes(table)
            .into_iter()
            .map(|s| s.name().to_string())
            .filter(|n| !before.contains(n))
            .collect();
        if !new_am.is_empty() {
            self.am_built(table, Some(&new_am));
        }
        for (name, index) in self.vector_indexes(table) {
            if !before.contains(&name) {
                self.record_vector_size(table, &name, &index)?;
            }
        }
        let new: Vec<String> = self
            .btree_names(table)
            .into_iter()
            .filter(|n| !before.contains(n))
            .collect();
        if new.is_empty() {
            return Ok(());
        }
        self.btree_build_record(table, Some(&new))
    }

    /// [`Self::hash_built`]'s sizes recorded, as `index_update_stats`
    /// records a build's.
    fn record_hash_sizes(&self, table: &str, sizes: Vec<(String, u32, f64)>) -> PgWireResult<()> {
        for (name, pages, tuples) in sizes {
            self.record_index_size(table, &name, pages, tuples)?;
        }
        Ok(())
    }

    /// The indexes of `table` with a page model: its B-trees, then its
    /// hash indexes (`btree_built`'s `before`).
    pub(crate) fn index_model_names(&self, table: &str) -> Vec<String> {
        let mut names = self.btree_names(table);
        names.extend(self.hash_index_shapes(table).into_iter().map(|s| s.name));
        names.extend(
            self.am_shapes(table)
                .into_iter()
                .map(|s| s.name().to_string()),
        );
        names.extend(self.vector_indexes(table).into_iter().map(|(n, _)| n));
        names
    }

    /// Every B-tree of `table` rebuilt and recorded: a rewrite of its heap
    /// (VACUUM FULL, CLUSTER, an ALTER that rewrites) reindexes it.
    pub(crate) fn btree_reindex(&self, table: &str) -> PgWireResult<()> {
        let sizes = self.hash_built(table, None);
        self.record_hash_sizes(table, sizes)?;
        self.am_built(table, None);
        for (name, index) in self.vector_indexes(table) {
            self.record_vector_size(table, &name, &index)?;
        }
        self.btree_build_record(table, None)
    }

    /// REINDEX INDEX: that B-tree rebuilt and recorded.
    pub(crate) fn btree_reindex_one(&self, table: &str, index: &str) -> PgWireResult<()> {
        let sizes = self.hash_built(table, Some(&[index.to_string()]));
        self.record_hash_sizes(table, sizes)?;
        self.am_built(table, Some(&[index.to_string()]));
        for (name, of) in self.vector_indexes(table) {
            if name == index {
                self.record_vector_size(table, &name, &of)?;
            }
        }
        self.btree_build_record(table, Some(&[index.to_string()]))
    }

    /// Every model of `table`'s B-trees built afresh from its rows,
    /// recording nothing: its heap was rewritten, so the saved pages and the
    /// ones in memory are both of the old one.
    pub(crate) fn btree_rebuild_models(&self, table: &str) -> PgWireResult<()> {
        self.hash_built(table, None);
        self.am_built(table, None);
        for shape in self.btree_shapes(table) {
            let built = BTree::build(&*shape, self.btree_entries(table, &shape)?);
            self.set_model(shape.oid, built);
        }
        Ok(())
    }

    /// TRUNCATE: each index starts afresh, and `pg_class` forgets its size
    /// (0 pages, -1 tuples, measured on 15.19).
    pub(crate) fn btree_truncated(&self, table: &str) -> PgWireResult<()> {
        self.btree_rebuild_models(table)?;
        self.hash_truncated(table);
        self.am_truncated(table);
        for name in self.btree_names(table) {
            self.record_index_size(table, &name, 0, -1.0)?;
        }
        for shape in self.hash_index_shapes(table) {
            self.record_index_size(table, &shape.name, 0, -1.0)?;
        }
        for (name, _) in self.vector_indexes(table) {
            self.record_index_size(table, &name, 0, -1.0)?;
        }
        Ok(())
    }

    /// ANALYZE: each index's pages as they stand, and the rows it covers
    /// (`totalindexrows`).
    pub(crate) fn btree_analyzed(&self, table: &str) -> PgWireResult<()> {
        for (name, index) in self.vector_indexes(table) {
            self.record_vector_size(table, &name, &index)?;
        }
        for shape in self.btree_shapes(table) {
            let rows = self.map_rows(table, |_, _, d| shape.key_of(d).map(|_| ()))?;
            let rows = rows.len();
            let pages = self.btree_extent(table, &shape)?.pages;
            self.record_index_size(table, &shape.name, pages, rows as f64)?;
        }
        // A hash index's pages as its metapage has them (RP-954).
        self.record_hash_sizes(table, self.hash_sizes(table))?;
        Ok(())
    }

    /// Forget every model of `table`'s indexes, which a DROP ends. Their
    /// saved pages stay -- a DROP rolled back reads them back -- and an oid
    /// is never drawn twice, so nothing else finds them.
    pub(crate) fn btree_forget(&self, table: &str) {
        let oids: Vec<i64> = self.btree_shapes(table).iter().map(|s| s.oid).collect();
        let mut m = models().lock().unwrap_or_else(|e| e.into_inner());
        for oid in oids {
            let key = (self.store_id(), self.db().to_string(), oid);
            m.remove(&key);
            extents().remove(&key);
            forgotten().insert(key);
        }
    }

    /// VACUUM's index pass over `table`'s B-trees: the TIDs its heap pass
    /// found dead leave each. Per index, its pages and the TIDs left, which
    /// `pg_class` records for every index the pass visited.
    pub(crate) fn btree_bulk_delete(
        &self,
        table: &str,
        dead: &std::collections::HashSet<i64>,
    ) -> PgWireResult<Vec<(String, u32, u64)>> {
        let mut out = Vec::new();
        self.am_bulk_delete(table, dead);
        if dead.is_empty() {
            return Ok(out);
        }
        self.hash_bulk_delete(table);
        // `hashvacuumcleanup` reports every hash index a bulk delete
        // visited (RP-954).
        for (name, pages, tuples) in self.hash_sizes(table) {
            out.push((name, pages, tuples as u64));
        }
        for shape in self.btree_shapes(table) {
            let (pages, tuples) = self.with_btree(table, &shape, |t| {
                t.bulk_delete(&*shape, &|c| dead.contains(&c));
                (t.pages(), t.tuples())
            })?;
            out.push((shape.name.clone(), pages, tuples));
        }
        Ok(out)
    }

    /// A VACUUM that ran no index pass: each GIN index's cleanup
    /// (`ginvacuumcleanup`, which always runs), and each B-tree's, which
    /// scans it -- and records it -- only when it has enough deleted pages
    /// to recycle.
    pub(crate) fn btree_cleanup(&self, table: &str) -> PgWireResult<Vec<(String, u32, u64)>> {
        self.am_bulk_delete(table, &HashSet::new());
        let mut out = Vec::new();
        for shape in self.btree_shapes(table) {
            let key = (self.store_id(), self.db().to_string(), shape.oid);
            let mut m = models().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = m.get_mut(&key) {
                if t.cleanup() {
                    out.push((shape.name.clone(), t.pages(), t.tuples()));
                }
            }
        }
        Ok(out)
    }

    /// An index's pages and TIDs, `None` when it is not a B-tree this
    /// server models.
    pub(crate) fn btree_size(
        &self,
        table: &str,
        index: &str,
    ) -> PgWireResult<Option<(u32, u64, u32)>> {
        let Some(shape) = self
            .btree_shapes(table)
            .into_iter()
            .find(|s| s.name == index)
        else {
            return Ok(None);
        };
        self.with_btree(table, &shape, |t| Some((t.pages(), t.tuples(), t.height())))
    }
}

impl PgHandler {
    /// `pg_class`'s key for an index of `table`: its name, qualified by the
    /// table's schema outside `public`, as the index's row is.
    pub(crate) fn index_relstats_key(table: &str, index: &str) -> String {
        let schema = secantus_pgplan::schemas::split_key(table).0;
        if schema == "public" {
            index.to_string()
        } else {
            format!("{schema}.{index}")
        }
    }

    /// Record an index's `relpages` and `reltuples`, as `index_update_stats`
    /// (a build) and `vac_update_relstats` (VACUUM, ANALYZE) write them.
    /// Neither reaches a partitioned table's index, which has no storage
    /// (RP-931): its row keeps the 0 pages, 0 tuples it was created with.
    pub(crate) fn record_index_size(
        &self,
        table: &str,
        index: &str,
        pages: u32,
        tuples: f64,
    ) -> PgWireResult<()> {
        if self
            .lookup_ref(table)
            .is_some_and(|def| crate::partition::is_partitioned(&def))
        {
            return Ok(());
        }
        let key = Self::index_relstats_key(table, index);
        let doc = bson::doc! {
            "_id": key.as_str(),
            "relpages": i64::from(pages),
            "reltuples": tuples,
            "index": true,
        };
        self.put_comment_doc(Self::RELSTATS_COLLECTION, &key, Some(doc))
    }
}

/// Each database's saved B-tree pages: a document per page and one per
/// tree, each tagged with its index's oid.
pub(crate) const COLLECTION: &str = "__sql_btree_pages__";

/// One index's checkpoint: its model's key, the documents to write, and
/// the ids they replace (`None`: every document of the index).
type Changes = ((usize, String, i64), Vec<Document>, Option<Vec<String>>);

/// How often the indexes' changed pages are written. They are many more
/// documents than the heaps', each write durable, so less often than the
/// heaps' second -- PostgreSQL's own `checkpoint_timeout` is five minutes.
/// A crash loses at most this much of the indexes' growth: the next touch
/// adds back every live row's tuple (`reconcile_btree`), not the splits
/// in between.
const INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Is it time for `store`'s indexes to be written? (Now, when `force`.)
fn due(store: usize, force: bool) -> bool {
    static LAST: OnceLock<Mutex<HashMap<usize, std::time::Instant>>> = OnceLock::new();
    let mut last = LAST
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if !force
        && last
            .get(&store)
            .is_some_and(|t| now.duration_since(*t) < INTERVAL)
    {
        return false;
    }
    last.insert(store, now);
    true
}

/// Write `storage`'s changed models, outside any user transaction, when
/// `due` says so (every one at a clean shutdown). A write that fails is
/// reported and the model left marked, for the next checkpoint; false then.
pub(crate) fn flush_store(storage: &Arc<secantus_storage::Storage>, force: bool) -> bool {
    let store = Arc::as_ptr(storage) as usize;
    if !due(store, force) {
        return true;
    }
    let mut all_written = true;
    let ended: Vec<Key> = forgotten()
        .iter()
        .filter(|(s, _, _)| *s == store)
        .cloned()
        .collect();
    for key in ended {
        match unmark(storage, &key.1, key.2) {
            Ok(()) => {
                forgotten().remove(&key);
            }
            Err(e) => {
                all_written = false;
                eprintln!(
                    "secantusd-pg: could not mark the pages of index {} in {}: {e}",
                    key.2, key.1
                );
            }
        }
    }
    let changed: Vec<Changes> = {
        let mut all = models().lock().unwrap_or_else(|e| e.into_inner());
        all.iter_mut()
            .filter(|((s, _, _), t)| *s == store && t.dirty)
            .map(|(key, t)| {
                let (docs, ids) = t.take_changes(key.2);
                (key.clone(), docs, ids)
            })
            .collect()
    };
    for ((s, db, oid), mut docs, ids) in changed {
        // The checkpointer's write, which no snapshot reads: not a commit
        // a REPEATABLE READ transaction must see (`without_commit_count`).
        let _all = secantus_core::process_memory::unrefused();
        let written = secantus_storage::without_commit_count(|| {
            storage.outside_user_transaction(|| -> Result<(), String> {
                let err = |e: secantus_storage::StorageError| e.to_string();
                // The run is named beside the heaps.
                let heaps = crate::heap_store::COLLECTION;
                if !storage.collection_exists(&db, heaps).map_err(err)? {
                    storage.create_collection(&db, heaps).map_err(err)?;
                }
                let run = crate::heap_store::begin_run(storage, &db).map_err(err)?;
                for tree in docs.iter_mut().filter(|d| !d.contains_key("block")) {
                    tree.insert("run", run);
                }
                let encoded = docs
                    .iter()
                    .map(crate::encode_doc)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
                if !storage.collection_exists(&db, COLLECTION).map_err(err)? {
                    storage.create_collection(&db, COLLECTION).map_err(err)?;
                }
                // The changed pages' documents, or every one of the index's.
                let which = match &ids {
                    None => bson::doc! { "index": oid },
                    Some(ids) => bson::doc! { "_id": { "$in": ids.clone() } },
                };
                storage
                    .delete_matching(
                        &db,
                        COLLECTION,
                        &which,
                        0,
                        &secantus_core::vars::Vars::new(),
                        None,
                    )
                    .map_err(err)?;
                storage
                    .insert(&db, COLLECTION, encoded, true)
                    .map_err(err)?;
                Ok(())
            })
        });
        if let Err(e) = written {
            all_written = false;
            eprintln!("secantusd-pg: could not write the pages of index {oid} in {db}: {e}");
            if let Some(t) = models()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&(s, db, oid))
            {
                t.rewrite_all();
            }
        }
    }
    all_written
}

/// What is saved of index `oid` is not the index's any more.
fn unmark(
    storage: &Arc<secantus_storage::Storage>,
    db: &str,
    oid: i64,
) -> secantus_storage::Result<()> {
    let _all = secantus_core::process_memory::unrefused();
    secantus_storage::without_commit_count(|| {
        storage.outside_user_transaction(|| {
            if !storage.collection_exists(db, COLLECTION)? {
                return Ok(());
            }
            storage
                .update_matching(
                    db,
                    COLLECTION,
                    &bson::doc! { "_id": oid.to_string() },
                    &bson::doc! { "$unset": { "run": "" } },
                    false,
                    false,
                    &[],
                    &secantus_core::vars::Vars::new(),
                    None,
                    None,
                    false,
                )
                .map(|_| ())
        })
    })
}

/// Forget a dropped database's models.
pub(crate) fn forget_database(storage: &Arc<secantus_storage::Storage>, db: &str) {
    let store = Arc::as_ptr(storage) as usize;
    models()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(s, d, _), _| !(*s == store && d == db));
    forgotten().retain(|(s, d, _)| !(*s == store && d == db));
    extents().retain(|(s, d, _), _| !(*s == store && d == db));
}
