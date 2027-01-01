//! Where a database's catalog rows written after `initdb` are (RP-291).
//!
//! PostgreSQL puts a catalog row DDL writes in the catalog's heap as it
//! puts any tuple (`heap_insert`, `RelationGetBufferForTuple`): the
//! backend's target block first, then the free space map, then a new
//! block; and an update of a row DDL just wrote goes beside it, a HOT
//! chain when no indexed column changed (`heap_update`). Each write
//! clears its page's visibility map bit. This server's catalogs are
//! computed, not stored as tuples, so the heaps are modelled here: each
//! database's catalogs start as `initdb` left them
//! ([`crate::catalog_heap::initdb_heap_model`]), and the DDL a statement
//! ran writes its rows into them, with each row's key in every index of
//! its catalog, for a scan that returns the row to read its block
//! (`catalog_btree.rs`).
//!
//! What is placed, and what not yet (both recorded in RP-291): CREATE
//! TABLE's rows in `pg_class`, `pg_type`, `pg_attribute` and `pg_index`
//! (the table, its row type and array type, its TOAST table and that
//! table's index, each index of its constraints), and the HOT update of
//! the table's `pg_class` row a TOAST table makes; CREATE VIEW's in
//! `pg_type`, `pg_class`, `pg_attribute` and `pg_rewrite` (its `_RETURN`
//! rule, at the length TOAST compression leaves it, [`row_len`]) with the
//! HOT update `relhasrules` makes; CREATE FUNCTION's `pg_proc` row
//! ([`proc_len`]); and a DROP's deletion of them.
//!
//! A dead row's space is given back as PostgreSQL gives it back: a read
//! of its page prunes it (`heap_page_prune_opt`) once its deleter is past
//! the removal horizon and the page is short of space. Its line pointer
//! stays, dead, until a VACUUM. The reads are those of the catalog scans
//! counted (`catalog_btree.rs`, [`read`]) and of the DDL itself, each
//! measured against the order of PostgreSQL 15.20's WAL records:
//! - the syscache lookup of a new object's name ([`name_index`]), and the
//!   check of each unique index its row goes in (`_bt_check_unique`),
//!   which read the rows that had the key before, until they are marked
//!   killed ([`Catalog::look_up`]);
//! - the read of a relation's new `pg_class` row that builds its relation
//!   cache entry at the next command (`ScanPgRelation`);
//! - the read of a row before it is updated or deleted.
//!
//! DDL's other catalog reads are not modelled, and prune nothing: one of
//! `pg_type` after CREATE VIEW's array type row among them. A row any
//! other DDL writes is not placed, nor are the other catalogs' rows, the
//! index entries in the index trees, VACUUM, or a restart: the places are
//! kept in memory.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use bson::Bson;

use crate::heap_page::{tid, untid, Heap};

/// One catalog row DDL wrote.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    /// Where its index entries point: the root of its HOT chain.
    pub(crate) ctid: i64,
    /// Its versions' places and lengths, oldest first. The last is the
    /// live one: the root, or the heap-only tuple a HOT update put on the
    /// root's page, which a heap scan meets in its place (`heapgettup`).
    versions: Vec<(i64, u32)>,
    /// Its key in each index of the catalog, by index oid.
    pub(crate) keys: Vec<(i64, Vec<Bson>)>,
    /// Neither deleted by a committed transaction nor written by one that
    /// rolled back.
    pub(crate) live: bool,
}

impl Row {
    /// Its live version's place and length.
    fn at(&self) -> (i64, u32) {
        self.versions.last().copied().unwrap_or((self.ctid, 0))
    }
}

/// The transactions a read of a catalog's pages judges its tuples by.
struct Xacts {
    running: HashSet<u64>,
    horizon: u64,
}

impl Xacts {
    fn now(store: usize) -> Self {
        let (running, horizon) = crate::xids::visibility(store);
        Xacts { running, horizon }
    }
}

/// One catalog's heap in one database.
struct Catalog {
    heap: Heap,
    rows: Vec<Row>,
    /// Each row's position by an index and its key's leading column: a
    /// scan finds its rows without walking the rest.
    by_lead: HashMap<(i64, String), Vec<usize>>,
    /// The rows of each statement's object (a table's oid), by position:
    /// a DROP finds them here, not by walking every row ever written.
    by_group: HashMap<i64, Vec<usize>>,
    /// By backend pid, the pages its open transaction marked a deletion
    /// or an update on: what its end settles, rather than every page that
    /// holds an unsettled deleter, of which the catalog keeps more the
    /// more objects it holds (RP-1765). PostgreSQL settles none at all at
    /// commit: a later visit reads the outcome from the commit log.
    marked: HashMap<i32, std::collections::BTreeSet<u32>>,
}

impl Catalog {
    /// Backend `pid` marked a deleter on `ctid`'s page.
    fn note_marked(&mut self, pid: i32, ctid: i64) {
        if let Some((block, _)) = untid(ctid) {
            self.marked.entry(pid).or_default().insert(block);
        }
    }

    /// The page of `ctid` read by an index fetch
    /// (`heapam_index_fetch_tuple`), which prunes it if it may.
    fn fetch(&mut self, ctid: i64, x: &Xacts) {
        if let Some((block, _)) = untid(ctid) {
            self.heap
                .prune_opt(block, x.horizon, &|xid| x.running.contains(&xid));
        }
    }

    /// A scan of `index` for exactly `key`: the page of each row with an
    /// entry there is read, and the entry of a row dead to every
    /// transaction is marked killed (`kill_prior_tuple`, or
    /// `_bt_check_unique`'s own marking), so that no later scan meets it.
    fn look_up(&mut self, index: i64, key: &[Bson], x: &Xacts) {
        let filed = (index, lead(key));
        let met: Vec<usize> = self
            .by_lead
            .get(&filed)
            .into_iter()
            .flatten()
            .copied()
            .filter(|i| {
                self.rows
                    .get(*i)
                    .is_some_and(|r| r.keys.iter().any(|(ix, k)| *ix == index && k == key))
            })
            .collect();
        let mut killed = HashSet::new();
        for i in met {
            let Some((ctid, live)) = self.rows.get(i).map(|r| (r.ctid, r.live)) else {
                continue;
            };
            self.fetch(ctid, x);
            let dead = || {
                !self
                    .heap
                    .vacuumable_among(&[ctid], x.horizon, &|xid| x.running.contains(&xid))
                    .is_empty()
            };
            if !live && dead() {
                killed.insert(i);
            }
        }
        if let Some(filed) = self.by_lead.get_mut(&filed) {
            filed.retain(|i| !killed.contains(i));
        }
    }

    /// `heap_delete` of `row` by backend `pid` as `xid`, its page read
    /// first by the scan that finds it.
    fn delete(&mut self, row: usize, pid: i32, xid: u64, x: &Xacts) {
        let Some((ctid, (at, len))) = self.rows.get(row).map(|r| (r.ctid, r.at())) else {
            return;
        };
        self.fetch(ctid, x);
        self.heap.delete(at, len, xid, Bson::Int32(pid));
        self.note_marked(pid, at);
    }

    /// The deletions and updates backend `pid`'s transaction made are
    /// settled: committed, or undone.
    fn settle(&mut self, pid: i32, commit: bool) {
        for block in self.marked.remove(&pid).unwrap_or_default() {
            let outcome: Vec<(u16, bool)> = self
                .heap
                .unsettled(block, u64::MAX, &|_| false)
                .into_iter()
                .filter(|(_, by)| *by == Bson::Int32(pid))
                .map(|(off, _)| (off, commit))
                .collect();
            if !outcome.is_empty() {
                self.heap.settle(block, &outcome);
            }
        }
    }
}

/// The index of `catalog` a new object's name is looked up in before its
/// row is written: `get_relname_relid`, `TYPENAMENSP` (`TypeCreate`),
/// `PROCNAMEARGSNSP` (`ProcedureCreate`), `RULERELNAME` (`InsertRule`),
/// `get_database_oid`.
fn name_index(catalog: i64) -> Option<i64> {
    match catalog {
        PG_CLASS => Some(2663),
        1247 => Some(2704),
        1255 => Some(2691),
        2618 => Some(2693),
        1262 => Some(2671),
        _ => None,
    }
}

const PG_CLASS: i64 = 1259;

/// An index key's leading column, as [`Catalog::by_lead`] files it.
fn lead(key: &[Bson]) -> String {
    format!("{:?}", key.first())
}

/// What an open transaction did, settled when it ends.
enum Pending {
    /// Rows it wrote: dead if it rolls back.
    Created(i64, i64),
    /// A group it deleted: dead once it commits.
    Dropped(i64, i64),
    /// A database it dropped: its heaps go once it commits.
    DroppedDatabase(i64),
}

#[derive(Default)]
struct State {
    /// By store and database oid, each catalog's heap by its oid.
    dbs: HashMap<(usize, i64), HashMap<i64, Catalog>>,
    /// By store and backend pid.
    pending: HashMap<(usize, i32), Vec<Pending>>,
}

fn state() -> std::sync::MutexGuard<'static, State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// One catalog row a statement writes, in the order PostgreSQL writes it.
#[derive(Debug, Clone)]
pub(crate) struct Write {
    pub(crate) catalog: i64,
    /// Its MAXALIGNed length (`heap_form_tuple`'s, which `PageAddItem`
    /// aligns).
    pub(crate) len: u32,
    /// Its key in each index of the catalog; none for a row whose object
    /// this server does not keep (a TOAST table's), placed for its space.
    pub(crate) keys: Vec<(i64, Vec<Bson>)>,
    /// An update of the write at this position in the same list, not an
    /// insert: its new version goes beside it, a HOT chain when `hot`.
    pub(crate) update_of: Option<(usize, bool)>,
}

/// The database whose copy of `catalog` a backend of `db` writes: a
/// shared catalog has one heap in the cluster, kept under database 0.
fn home(db: i64, catalog: i64) -> i64 {
    if crate::catalog_facts::is_shared_relation(catalog) {
        0
    } else {
        db
    }
}

/// Write `writes` as backend `pid` of database `db`, for the object
/// `group`, in order, as its transaction's xid (assigned now if it has
/// none, as any heap write assigns it).
pub(crate) fn write(store: usize, db: i64, pid: i32, group: i64, writes: &[Write]) {
    let xid = crate::xids::catalog_writer(store, pid).unwrap_or(0);
    let x = Xacts::now(store);
    let mut st = state();
    // Each write's row, by its place in its catalog's `rows`.
    let mut placed: Vec<Option<usize>> = Vec::with_capacity(writes.len());
    for w in writes {
        let cats = st.dbs.entry((store, home(db, w.catalog))).or_default();
        let Some(cat) = catalog(cats, w.catalog) else {
            placed.push(None);
            continue;
        };
        let updated = w
            .update_of
            .and_then(|(i, hot)| Some((placed.get(i).copied().flatten()?, hot)));
        let row = match updated {
            Some((row, hot)) => update(cat, row, pid, xid, group, w, hot, &x),
            None => insert(cat, pid, group, w, &x),
        };
        // `RelationBuildDesc` at the next command.
        if w.catalog == PG_CLASS {
            if let Some(ctid) = cat.rows.get(row).map(|r| r.ctid) {
                cat.fetch(ctid, &x);
            }
        }
        cat.heap.accessed.clear();
        cat.heap.inserting.clear();
        cat.heap.inserting_by_xid.clear();
        placed.push(Some(row));
    }
    let dbs: std::collections::BTreeSet<i64> = writes.iter().map(|w| home(db, w.catalog)).collect();
    let pending = st.pending.entry((store, pid)).or_default();
    for d in dbs {
        pending.push(Pending::Created(d, group));
    }
}

/// `CatalogTupleInsert` of `w`, after the lookup of its name. Its
/// position in `cat.rows`.
fn insert(cat: &mut Catalog, pid: i32, group: i64, w: &Write, x: &Xacts) -> usize {
    let name = name_index(w.catalog);
    if let Some((index, key)) = w.keys.iter().find(|(i, _)| Some(*i) == name) {
        cat.look_up(*index, key, x);
    }
    let (b, off) = cat.heap.place(pid, w.len, true);
    enter(cat, tid(b, off), group, w, x)
}

/// `CatalogTupleUpdate` of the row at `row` to `w`: a HOT update when
/// `hot` and its new version fits its page, else a new row with entries of
/// its own. The position in `cat.rows` of the row that holds it.
#[allow(clippy::too_many_arguments)]
fn update(
    cat: &mut Catalog,
    row: usize,
    pid: i32,
    xid: u64,
    group: i64,
    w: &Write,
    hot: bool,
    x: &Xacts,
) -> usize {
    let (root, (at, len)) = (cat.rows[row].ctid, cat.rows[row].at());
    cat.fetch(root, x);
    let new = cat
        .heap
        .update(pid, Some(at), len, w.len, hot, xid, Bson::Int32(pid));
    cat.note_marked(pid, at);
    if hot && untid(new).map(|t| t.0) == untid(at).map(|t| t.0) {
        // Reached through the chain's root: no entry of its own.
        cat.rows[row].versions.push((new, w.len));
        return row;
    }
    // Out of place: the old version is dead, the new one has entries of
    // its own.
    cat.rows[row].live = false;
    enter(cat, new, group, w, x)
}

/// The row `w` wrote at `ctid`, entered in its catalog's indexes
/// (`CatalogIndexInsert`): each unique one is checked for the key first.
fn enter(cat: &mut Catalog, ctid: i64, group: i64, w: &Write, x: &Xacts) -> usize {
    let indexes = &crate::catalog_facts::builtin().indexes;
    let row = cat.rows.len();
    for (index, key) in &w.keys {
        if indexes.get(index).is_some_and(|i| i.unique) {
            cat.look_up(*index, key, x);
        }
        cat.by_lead
            .entry((*index, lead(key)))
            .or_default()
            .push(row);
    }
    cat.by_group.entry(group).or_default().push(row);
    cat.rows.push(Row {
        ctid,
        versions: vec![(ctid, w.len)],
        keys: w.keys.clone(),
        live: true,
    });
    row
}

/// A scan counted elsewhere read `catalog`'s heap: the pages `blocks`, or
/// with `None` every page (a sequential scan). Each is pruned if it may
/// be (`heapgetpage`, `heapam_index_fetch_tuple`).
pub(crate) fn read(store: usize, db: i64, catalog: i64, blocks: Option<&[i64]>) {
    let key = (store, home(db, catalog));
    let prunable = |st: &State| {
        st.dbs
            .get(&key)
            .and_then(|c| c.get(&catalog))
            .is_some_and(|c| !c.heap.prunable.is_empty())
    };
    // Most scans meet no page with anything to prune.
    if !prunable(&state()) {
        return;
    }
    let x = Xacts::now(store);
    let mut st = state();
    let Some(cat) = st.dbs.get_mut(&key).and_then(|c| c.get_mut(&catalog)) else {
        return;
    };
    for block in cat.heap.prunable_blocks() {
        if blocks.is_none_or(|b| b.contains(&i64::from(block))) {
            cat.fetch(tid(block, 0), &x);
        }
    }
}

/// The catalog's heap in `cats`, built from `initdb`'s on first use.
fn catalog(cats: &mut HashMap<i64, Catalog>, oid: i64) -> Option<&mut Catalog> {
    if let std::collections::hash_map::Entry::Vacant(e) = cats.entry(oid) {
        e.insert(Catalog {
            heap: crate::catalog_heap::initdb_heap_model(oid)?,
            rows: Vec::new(),
            by_lead: HashMap::new(),
            by_group: HashMap::new(),
            marked: HashMap::new(),
        });
    }
    cats.get_mut(&oid)
}

/// Backend `pid` deleted the rows of `group` (a DROP) from `catalogs`:
/// marked with its xid now, dead once its transaction commits.
pub(crate) fn drop_group(store: usize, db: i64, pid: i32, group: i64, catalogs: &[i64]) {
    let xid = crate::xids::catalog_writer(store, pid).unwrap_or(0);
    let x = Xacts::now(store);
    let homes: std::collections::BTreeSet<i64> = catalogs.iter().map(|c| home(db, *c)).collect();
    let mut st = state();
    for oid in catalogs {
        let Some(cat) = st
            .dbs
            .get_mut(&(store, home(db, *oid)))
            .and_then(|c| c.get_mut(oid))
        else {
            continue;
        };
        let mut rows = cat.by_group.get(&group).cloned().unwrap_or_default();
        rows.retain(|i| cat.rows[*i].live);
        for row in rows {
            cat.delete(row, pid, xid, &x);
        }
    }
    let pending = st.pending.entry((store, pid)).or_default();
    for d in homes {
        pending.push(Pending::Dropped(d, group));
    }
}

/// Backend `pid` dropped database `oid`: once it commits, its
/// `pg_database` row is dead and its catalogs' heaps are gone.
pub(crate) fn drop_database(store: usize, pid: i32, oid: i64) {
    drop_group(store, 0, pid, oid, &[1262]);
    let mut st = state();
    let pending = st.pending.entry((store, pid)).or_default();
    pending.push(Pending::DroppedDatabase(oid));
}

/// Backend `pid`'s transaction ended.
pub(crate) fn end_xact(store: usize, pid: i32, commit: bool) {
    let mut st = state();
    let Some(done) = st.pending.remove(&(store, pid)) else {
        return;
    };
    let homes: std::collections::BTreeSet<i64> = done
        .iter()
        .filter_map(|p| match p {
            Pending::Created(db, _) | Pending::Dropped(db, _) => Some(*db),
            Pending::DroppedDatabase(_) => None,
        })
        .collect();
    for db in homes {
        for cat in st
            .dbs
            .get_mut(&(store, db))
            .into_iter()
            .flat_map(|c| c.values_mut())
        {
            cat.settle(pid, commit);
        }
    }
    for p in done {
        let (db, group, dies, aborted) = match p {
            Pending::Created(db, g) => (db, g, !commit, true),
            Pending::Dropped(db, g) => (db, g, commit, false),
            Pending::DroppedDatabase(db) => {
                if commit {
                    st.dbs.remove(&(store, db));
                }
                continue;
            }
        };
        if !dies {
            continue;
        }
        if let Some(cats) = st.dbs.get_mut(&(store, db)) {
            for cat in cats.values_mut() {
                for i in cat.by_group.get(&group).into_iter().flatten() {
                    let r = &mut cat.rows[*i];
                    r.live = false;
                    if aborted {
                        for (ctid, len) in &r.versions {
                            cat.heap.abort_insert(*ctid, *len);
                        }
                    }
                }
            }
        }
    }
}

/// The live rows of `catalog` with a key in `index` whose leading column
/// is `first` (every one with a key in it when `None`): each key and the
/// row's place.
pub(crate) fn rows(
    store: usize,
    db: i64,
    catalog: i64,
    index: i64,
    first: Option<&Bson>,
) -> Vec<(Vec<Bson>, i64)> {
    let st = state();
    let Some(cat) = st
        .dbs
        .get(&(store, home(db, catalog)))
        .and_then(|c| c.get(&catalog))
    else {
        return Vec::new();
    };
    let key_of = |r: &Row| {
        r.keys
            .iter()
            .find(|(i, _)| *i == index)
            .map(|k| (k.1.clone(), r.ctid))
    };
    match first {
        Some(v) => cat
            .by_lead
            .get(&(index, lead(std::slice::from_ref(v))))
            .into_iter()
            .flatten()
            .filter_map(|i| cat.rows.get(*i))
            .filter(|r| r.live)
            .filter_map(key_of)
            .collect(),
        None => cat
            .rows
            .iter()
            .filter(|r| r.live)
            .filter_map(key_of)
            .collect(),
    }
}

/// The live rows of `catalog` with a key in `index`, each key and where
/// its live version is, which a heap scan reads (`heapgettup`), not the
/// root of its HOT chain its index entries point at.
pub(crate) fn live_places(
    store: usize,
    db: i64,
    catalog: i64,
    index: i64,
) -> Vec<(Vec<Bson>, i64)> {
    let st = state();
    let Some(cat) = st
        .dbs
        .get(&(store, home(db, catalog)))
        .and_then(|c| c.get(&catalog))
    else {
        return Vec::new();
    };
    cat.rows
        .iter()
        .filter(|r| r.live)
        .filter_map(|r| {
            let (_, key) = r.keys.iter().find(|(i, _)| *i == index)?;
            Some((key.clone(), r.at().0))
        })
        .collect()
}

/// The visibility map's all-visible bit of `block` of `catalog` and the
/// heap's length, as the database's writes left them; `None` while no
/// write has reached the catalog.
pub(crate) fn heap_state(store: usize, db: i64, catalog: i64) -> Option<(Vec<bool>, u32)> {
    let st = state();
    let cat = st.dbs.get(&(store, home(db, catalog)))?.get(&catalog)?;
    Some((
        cat.heap.pages.iter().map(|p| p.all_visible).collect(),
        cat.heap.nblocks(),
    ))
}

/// The server's store is gone.
pub(crate) fn forget_store(store: usize) {
    let mut st = state();
    st.dbs.retain(|(s, _), _| *s != store);
    st.pending.retain(|(s, _), _| *s != store);
}

/// `heap_form_tuple`'s length of a `pg_index` row of `natts` columns
/// (no expressions, no predicate), MAXALIGNed: the header and its null
/// bitmap (21 columns) in 32 bytes, then the fixed columns (23 bytes) and
/// the four vectors, each aligned to 4 with its 4-byte varlena header and
/// array header (20 bytes). Measured on PostgreSQL 15: 166 for one
/// column, 176 for two.
pub(crate) fn pg_index_len(natts: u32) -> u32 {
    let align4 = |n: u32| (n + 3) & !3;
    let mut off = 23;
    for elem in [2, 4, 4, 2] {
        off = align4(off) + 24 + elem * natts;
    }
    (32 + off + 7) & !7
}

/// A `pg_class` row with no `relacl`, `reloptions` or `relpartbound`
/// (172 bytes), MAXALIGNed.
pub(crate) const CLASS_LEN: u32 = 176;
/// A table's row type or array type's `pg_type` row (180 bytes).
pub(crate) const TYPE_LEN: u32 = 184;
/// A `pg_database` row with no `daticulocale`, `datcollversion` or
/// `datacl`, its `datcollate` and `datctype` the modelled cluster's `C`
/// (132 bytes: the header and its null bitmap in 32, the fixed columns in
/// 96, each text a 1-byte header and its byte).
pub(crate) const DATABASE_LEN: u32 = 136;
/// A `pg_attribute` row with no `attacl`, `attoptions`, `attfdwoptions`
/// or `attmissingval`. (PostgreSQL 15.20 sets `attoptions` on a table's
/// columns, so its are longer; this server is 15.19's.)
pub(crate) const ATTRIBUTE_LEN: u32 = 144;

/// One variable-width column of a catalog row as `heap_form_tuple` is
/// handed it.
#[derive(Debug, Clone)]
pub(crate) struct Varlena<'a> {
    /// `VARSIZE`, its 4-byte header included.
    pub(crate) size: u32,
    /// Its `attstorage` is `extended` (`x`): it may be packed into a short
    /// header, compressed and moved out of line. Otherwise `plain`.
    pub(crate) extended: bool,
    /// Its bytes, which compressing it needs; `None` when they are not
    /// built, and then a row that must compress it is not placed.
    pub(crate) data: Option<&'a [u8]>,
}

impl<'a> Varlena<'a> {
    /// A `text` (or `pg_node_tree`) value.
    pub(crate) fn text(s: &'a str) -> Self {
        Varlena {
            size: 4 + s.len() as u32,
            extended: true,
            data: Some(s.as_bytes()),
        }
    }

    /// A one-dimensional array with no null element, of elements of
    /// `elem_len` bytes each (`-1` for `text`, with `texts` their
    /// lengths), as `construct_md_array` builds it: the 24-byte header
    /// (`ARR_OVERHEAD_NONULLS(1)`) and each element aligned as its type
    /// is -- a `text` with its 4-byte header to 4, a `char` unaligned.
    pub(crate) fn array(elem_len: i32, n: usize, texts: &[usize]) -> Self {
        let body: usize = if elem_len < 0 {
            texts.iter().map(|l| (4 + l + 3) & !3).sum()
        } else {
            n * elem_len as usize
        };
        Varlena {
            size: 24 + body as u32,
            extended: true,
            data: None,
        }
    }

    /// An `oidvector` of `n` (always one dimension, `plain` storage).
    pub(crate) fn oidvector(n: usize) -> Self {
        Varlena {
            size: 24 + 4 * n as u32,
            extended: false,
            data: None,
        }
    }
}

/// `TOAST_TUPLE_THRESHOLD` (and `TOAST_TUPLE_TARGET`) for 8 kB pages.
const TOAST_TUPLE_THRESHOLD: u32 = 2032;
/// `TOAST_POINTER_SIZE`: an out-of-line value's pointer in the row.
const TOAST_POINTER_SIZE: u32 = 18;
/// `VARHDRSZ_COMPRESSED`.
const VARHDRSZ_COMPRESSED: u32 = 8;

/// A column's value as the TOAST pass leaves it.
#[derive(Clone, Copy, PartialEq)]
enum Form {
    Plain,
    Compressed,
    External,
}

/// `heap_compute_data_size` of the varlena columns after `fixed` bytes of
/// fixed-width ones: a packable value of at most 127 bytes once its header
/// is one byte takes a short header and no alignment, an out-of-line one
/// its pointer, any other its 4-byte header aligned to 4.
fn data_size(fixed: u32, vars: &[(Varlena, Form, u32)]) -> u32 {
    let mut off = fixed;
    for (v, form, size) in vars {
        match form {
            Form::External => off += TOAST_POINTER_SIZE,
            Form::Plain if v.extended && *size - 3 <= 127 => off += *size - 3,
            _ => off = ((off + 3) & !3) + *size,
        }
    }
    off
}

/// The MAXALIGNed length of a catalog row (`heap_form_tuple`, then
/// `heap_toast_insert_or_update` when the row is longer than
/// `TOAST_TUPLE_THRESHOLD`): `natts` columns, `nulls` whether any is null
/// (for the null bitmap), the fixed-width columns' `fixed` bytes, then
/// each non-null variable-width column in order. Too long, the biggest
/// `extended` value is compressed (pglz, kept when it saves more than two
/// bytes), and moved out of line when still longer than the row may be;
/// then the biggest left in line are moved out until it fits. `None`
/// when a value that must be compressed has no bytes to compress.
pub(crate) fn row_len(natts: u32, nulls: bool, fixed: u32, vars: &[Varlena]) -> Option<u32> {
    let (hoff, cols) = toast_pass(natts, nulls, fixed, vars)?;
    Some((hoff + data_size(fixed, &cols) + 7) & !7)
}

/// The bytes each value [`row_len`]'s TOAST pass moves out of line keeps in
/// the TOAST table (`toast_save_datum`'s `data_todo`: compressed or not,
/// less its 4-byte header), in column order.
pub(crate) fn toasted_sizes(
    natts: u32,
    nulls: bool,
    fixed: u32,
    vars: &[Varlena],
) -> Option<Vec<u32>> {
    let (_, cols) = toast_pass(natts, nulls, fixed, vars)?;
    Some(
        cols.iter()
            .filter(|(_, form, _)| *form == Form::External)
            .map(|(_, _, size)| size - 4)
            .collect(),
    )
}

/// The rows `toast_save_datum` cuts a value of `size` bytes into
/// (`TOAST_MAX_CHUNK_SIZE`, 1996 bytes for 8 kB pages).
pub(crate) fn toast_chunks(size: u32) -> i64 {
    i64::from(size.div_ceil(1996))
}

/// A row's header length and its variable-width columns as
/// `heap_toast_insert_or_update` leaves them.
#[allow(clippy::type_complexity)]
fn toast_pass<'a>(
    natts: u32,
    nulls: bool,
    fixed: u32,
    vars: &[Varlena<'a>],
) -> Option<(u32, Vec<(Varlena<'a>, Form, u32)>)> {
    let bitmap = if nulls { natts.div_ceil(8) } else { 0 };
    let hoff = (23 + bitmap + 7) & !7;
    let mut cols: Vec<(Varlena, Form, u32)> = vars
        .iter()
        .map(|v| (v.clone(), Form::Plain, v.size))
        .collect();
    let max_data = TOAST_TUPLE_THRESHOLD - hoff;
    if hoff + data_size(fixed, &cols) > TOAST_TUPLE_THRESHOLD {
        // `toast_tuple_find_biggest_attribute`: bigger than a TOAST
        // pointer, and in the pass that compresses, not compressed nor
        // found incompressible.
        let biggest = |cols: &[(Varlena, Form, u32)], skip: &[bool], compressing: bool| {
            let mut best: Option<usize> = None;
            let mut best_size = (TOAST_POINTER_SIZE + 7) & !7;
            for (i, (v, form, size)) in cols.iter().enumerate() {
                if !v.extended
                    || *form == Form::External
                    || (compressing && (*form == Form::Compressed || skip[i]))
                {
                    continue;
                }
                if *size > best_size {
                    best = Some(i);
                    best_size = *size;
                }
            }
            best
        };
        let mut incompressible = vec![false; cols.len()];
        while data_size(fixed, &cols) > max_data {
            let Some(i) = biggest(&cols, &incompressible, true) else {
                break;
            };
            // `toast_tuple_try_compression`.
            let data = cols[i].0.data?;
            match crate::pglz::compressed_len(data) {
                Some(n) if (n as u32) + VARHDRSZ_COMPRESSED < cols[i].2 - 4 - 2 => {
                    cols[i].1 = Form::Compressed;
                    cols[i].2 = n as u32 + VARHDRSZ_COMPRESSED;
                }
                _ => incompressible[i] = true,
            }
            if cols[i].2 > max_data {
                cols[i].1 = Form::External;
            }
        }
        while data_size(fixed, &cols) > max_data {
            let Some(i) = biggest(&cols, &incompressible, false) else {
                break;
            };
            cols[i].1 = Form::External;
        }
    }
    Some((hoff, cols))
}

/// The fixed-width columns of a `pg_proc` row, `oid` to `prorettype`.
pub(crate) const PROC_FIXED: u32 = 112;
/// `pg_proc`'s columns.
pub(crate) const PROC_NATTS: u32 = 30;
/// The fixed-width columns of a `pg_rewrite` row, `oid` to `is_instead`.
pub(crate) const REWRITE_FIXED: u32 = 75;

/// What a `pg_proc` row holds beyond its fixed-width columns, as
/// `ProcedureCreate` writes it.
#[derive(Debug, Default)]
pub(crate) struct ProcRow<'a> {
    /// `pronargs`: `proargtypes`' length.
    pub(crate) nargs: usize,
    /// `proallargtypes` and `proargmodes`, when a parameter is not IN:
    /// how many parameters there are in all.
    pub(crate) all: Option<usize>,
    /// `proargnames`, when a parameter is named.
    pub(crate) names: Option<&'a [String]>,
    pub(crate) src: &'a str,
    pub(crate) bin: Option<&'a str>,
    /// `proconfig`: each `name=value`.
    pub(crate) config: Option<&'a [String]>,
}

/// The MAXALIGNed length of a `pg_proc` row with no `proargdefaults`,
/// `protrftypes`, `prosqlbody` or `proacl`: its 32-byte header (30
/// columns, so a null bitmap of 4) and then `proargtypes`,
/// `proallargtypes`, `proargmodes`, `proargnames`, `prosrc`, `probin` and
/// `proconfig`, in that order. Measured on PostgreSQL 15.20 with
/// pageinspect (`lp_len`).
pub(crate) fn proc_len(p: &ProcRow) -> Option<u32> {
    let lens = |v: &[String]| v.iter().map(String::len).collect::<Vec<_>>();
    let mut vars = vec![Varlena::oidvector(p.nargs)];
    if let Some(n) = p.all {
        vars.push(Varlena::array(4, n, &[]));
        vars.push(Varlena::array(1, n, &[]));
    }
    if let Some(names) = p.names {
        vars.push(Varlena::array(-1, names.len(), &lens(names)));
    }
    vars.push(Varlena::text(p.src));
    if let Some(bin) = p.bin {
        vars.push(Varlena::text(bin));
    }
    if let Some(config) = p.config {
        vars.push(Varlena::array(-1, config.len(), &lens(config)));
    }
    row_len(PROC_NATTS, true, PROC_FIXED, &vars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_page::Lp;

    #[test]
    fn a_rows_length_is_postgresqls() {
        // `lp_len` of each function's `pg_proc` row on PostgreSQL 15.20,
        // MAXALIGNed.
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let (n1, n2, n4, c3) = (
            s(&["a", "bb"]),
            s(&["a", "b", "ccc"]),
            s(&["", "x"]),
            s(&["search_path=public"]),
        );
        let cases: Vec<(&str, ProcRow, u32)> = vec![
            (
                "rpc_f(int) as 'select $1 + 1': 186",
                ProcRow {
                    nargs: 1,
                    src: "select $1 + 1",
                    ..ProcRow::default()
                },
                192,
            ),
            (
                "f1(a int, bb text): 222",
                ProcRow {
                    nargs: 2,
                    names: Some(&n1),
                    src: "select a",
                    ..ProcRow::default()
                },
                224,
            ),
            (
                "f2(a int, out b int, out ccc text): 288",
                ProcRow {
                    nargs: 1,
                    all: Some(3),
                    names: Some(&n2),
                    src: "select a, 'x'",
                    ..ProcRow::default()
                },
                288,
            ),
            (
                "f3(int) set search_path = public: 226",
                ProcRow {
                    nargs: 1,
                    src: "select 1",
                    config: Some(&c3),
                    ..ProcRow::default()
                },
                232,
            ),
            (
                "f4(int, x int), one name empty: 234",
                ProcRow {
                    nargs: 2,
                    names: Some(&n4),
                    src: "begin return next 1; end",
                    ..ProcRow::default()
                },
                240,
            ),
            (
                "f6(variadic int[]): 228",
                ProcRow {
                    nargs: 1,
                    all: Some(1),
                    src: "select 1",
                    ..ProcRow::default()
                },
                232,
            ),
        ];
        for (what, row, len) in &cases {
            assert_eq!(proc_len(row), Some(*len), "{what}");
        }
        // f5(), a body of 3494 bytes that compresses to 1897: still too
        // long for the row, so out of line, and the row is 186.
        let body = format!(
            "select {}",
            (0..600)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(" + ")
        );
        assert_eq!(body.len(), 3494);
        let long = ProcRow {
            src: &body,
            ..ProcRow::default()
        };
        assert_eq!(proc_len(&long), Some(192));
        // `rpc_v`'s `_RETURN` rule, its `ev_action` compressed: 1246.
        let action = include_str!("pglz_ev_action.txt");
        let r = [Varlena::text("<>"), Varlena::text(action)];
        assert_eq!(row_len(8, false, REWRITE_FIXED, &r), Some(1248));
        // Without the bytes the row cannot be measured.
        let blind = [
            Varlena::text("<>"),
            Varlena {
                data: None,
                ..Varlena::text(action)
            },
        ];
        assert_eq!(row_len(8, false, REWRITE_FIXED, &blind), None);
    }

    fn s(v: &str) -> Bson {
        Bson::String(v.into())
    }

    #[test]
    fn a_pg_index_rows_length_is_postgresqls() {
        assert_eq!(pg_index_len(1), 168);
        assert_eq!(pg_index_len(2), 176);
    }

    #[test]
    fn create_tables_pg_class_rows_go_where_postgresql_puts_them() {
        // `create table rpc_t (id int primary key, v text)` in a fresh
        // database, measured on PostgreSQL 15.20 (whose initdb pg_class is
        // 15.19's): the table at (0,2), its TOAST table and index at (0,3)
        // and (0,4), the table's row again at (0,5) as the heap-only end of
        // a HOT chain from (0,2) (`reltoastrelid`), the primary key at (0,6).
        let store = 0x5eed_0001;
        let class = |k: &[(i64, Vec<Bson>)]| Write {
            catalog: 1259,
            len: CLASS_LEN,
            keys: k.to_vec(),
            update_of: None,
        };
        let t = vec![
            (2662, vec![Bson::Int64(16385)]),
            (2663, vec![s("rpc_t"), Bson::Int64(2200)]),
        ];
        let mut writes = vec![class(&t), class(&[]), class(&[])];
        writes.push(Write {
            update_of: Some((0, true)),
            ..class(&t)
        });
        writes.push(class(&[(2662, vec![Bson::Int64(16390)])]));
        write(store, 5, 1, 16385, &writes);
        let mut by_oid = rows(store, 5, 1259, 2662, None);
        by_oid.sort_by_key(|r| r.1);
        assert_eq!(
            by_oid,
            vec![(vec![Bson::Int64(16385)], 2), (vec![Bson::Int64(16390)], 6)]
        );
        let (visible, blocks) = heap_state(store, 5, 1259).expect("written");
        assert_eq!(blocks, 14);
        // Block 0's bit is cleared; the others keep initdb's.
        assert!(!visible[0]);
        assert_eq!(
            visible[1..],
            crate::catalog_heap::initdb_heaps()[&1259].all_visible[1..]
        );
        // Another database's pg_class is initdb's still.
        assert!(heap_state(store, 6, 1259).is_none());
        // A rolled-back CREATE leaves its rows dead; a committed DROP too.
        end_xact(store, 1, false);
        assert!(rows(store, 5, 1259, 2662, None).is_empty());
        forget_store(store);
    }

    #[test]
    fn a_drop_kills_its_groups_rows_at_commit() {
        let store = 0x5eed_0002;
        let w = Write {
            catalog: 2610,
            len: pg_index_len(1),
            keys: vec![(2679, vec![Bson::Int64(16390)])],
            update_of: None,
        };
        write(store, 5, 1, 16385, std::slice::from_ref(&w));
        end_xact(store, 1, true);
        assert_eq!(rows(store, 5, 2610, 2679, None).len(), 1);
        drop_group(store, 5, 2, 16385, &[2610]);
        end_xact(store, 2, false);
        assert_eq!(rows(store, 5, 2610, 2679, None).len(), 1);
        drop_group(store, 5, 2, 16385, &[2610]);
        end_xact(store, 2, true);
        assert!(rows(store, 5, 2610, 2679, None).is_empty());
        forget_store(store);
    }

    /// The state of `block` of `catalog`: its free space, its line
    /// pointers and how many of them are dead.
    fn page(store: usize, db: i64, catalog: i64, block: usize) -> (u32, u16, usize) {
        let st = state();
        let p = &st.dbs[&(store, db)][&catalog].heap.pages[block];
        let dead = p.lps.values().filter(|l| matches!(l, Lp::Dead));
        (p.free, p.nlp, dead.count())
    }

    /// The two `pg_type` rows of relation `name`, whose oids start at `oid`.
    fn types(oid: i64, name: &str) -> Vec<Write> {
        let row = |oid: i64, name: String| Write {
            catalog: 1247,
            len: TYPE_LEN,
            keys: vec![
                (2703, vec![Bson::Int64(oid)]),
                (2704, vec![Bson::String(name), Bson::Int64(2200)]),
            ],
            update_of: None,
        };
        vec![row(oid, name.into()), row(oid + 1, format!("_{name}"))]
    }

    #[test]
    fn pg_types_page_is_postgresqls_after_each_cycle_of_ddl() {
        // Block 14 of `pg_type` after each cycle of
        // `test_rp_catalog_reads.py`'s SETUP, WARM and TEARDOWN in a fresh
        // database, read from the heap file of a private PostgreSQL 15.20
        // cluster (2026-11-30, two recordings identical): free space, line
        // pointers, dead ones. Each cycle's six rows take new line
        // pointers, pruning giving back the dead rows' space only.
        let store = 0x5eed_0004;
        let measured: [(u32, u16, usize); 20] = [
            (5348, 15, 0),
            (4220, 21, 0),
            (3092, 27, 0),
            (1964, 33, 0),
            (836, 39, 0),
            (5228, 45, 30),
            (4100, 51, 30),
            (2972, 57, 30),
            (1844, 63, 30),
            (5132, 69, 54),
            (4004, 75, 54),
            (2876, 81, 54),
            (1748, 87, 54),
            (5036, 93, 78),
            (3908, 99, 78),
            (2780, 105, 78),
            (1652, 111, 78),
            (4940, 117, 102),
            (3812, 123, 102),
            (2684, 129, 102),
        ];
        for (cycle, expected) in measured.iter().enumerate() {
            let pid = cycle as i32 + 1;
            let first = 20_000 + cycle as i64 * 10;
            let made = [(first, "rpc_t"), (first + 2, "rpc_p"), (first + 4, "rpc_v")];
            for (oid, name) in made {
                write(store, 5, pid, oid, &types(oid, name));
                end_xact(store, pid, true);
            }
            for (oid, _) in made.iter().rev() {
                drop_group(store, 5, pid, *oid, &[1247]);
                end_xact(store, pid, true);
            }
            assert_eq!(page(store, 5, 1247, 14), *expected, "cycle {}", cycle + 1);
        }
        let (_, blocks) = heap_state(store, 5, 1247).expect("written");
        assert_eq!(blocks, 15);
        forget_store(store);
    }

    /// `pg_type` with a dropped row on its last page, that page short of
    /// space, deleted as xid 100 by backend 1, whose transaction is open.
    fn one_dropped() -> Catalog {
        let mut cats = HashMap::new();
        let cat = catalog(&mut cats, 1247).expect("pg_type");
        let x = Xacts {
            running: HashSet::new(),
            horizon: 100,
        };
        for w in &types(20_000, "a") {
            insert(cat, 1, 20_000, w, &x);
        }
        cat.heap.pages[14].free = 500;
        let x = Xacts {
            running: HashSet::from([100]),
            horizon: 100,
        };
        cat.delete(0, 1, 100, &x);
        cats.remove(&1247).expect("pg_type")
    }

    #[test]
    fn a_dead_rows_space_waits_for_its_deleter_and_the_horizon() {
        let mut cat = one_dropped();
        let at = cat.rows[0].ctid;
        let xacts = |running: &[u64], horizon: u64| Xacts {
            running: running.iter().copied().collect(),
            horizon,
        };
        // Its deleter still runs; then it has committed, but a snapshot
        // that may see the row holds the horizon back.
        cat.fetch(at, &xacts(&[100], 100));
        assert_eq!(cat.heap.pages[14].free, 500);
        cat.settle(1, true);
        cat.rows[0].live = false;
        cat.fetch(at, &xacts(&[], 100));
        assert_eq!(cat.heap.pages[14].free, 500);
        // A lookup of its name meets it each time until it is dead to all.
        let key = cat.rows[0].keys[1].1.clone();
        let filed = (2704, lead(&key));
        cat.look_up(2704, &key, &xacts(&[], 100));
        assert_eq!(cat.by_lead[&filed], vec![0]);
        cat.look_up(2704, &key, &xacts(&[], 101));
        assert_eq!(cat.heap.pages[14].free, 500 + TYPE_LEN);
        assert!(cat.by_lead[&filed].is_empty());
    }

    #[test]
    fn a_rolled_back_drop_leaves_its_row_where_it_is() {
        let mut cat = one_dropped();
        let at = cat.rows[0].ctid;
        // Another backend's end settles nothing of backend 1's.
        cat.settle(2, true);
        cat.settle(1, false);
        let x = Xacts {
            running: HashSet::new(),
            horizon: 200,
        };
        cat.fetch(at, &x);
        assert_eq!(cat.heap.pages[14].free, 500);
        assert!(!cat.heap.pages[14]
            .lps
            .values()
            .any(|l| matches!(l, Lp::Dead)));
    }

    #[test]
    fn a_rolled_back_creates_space_waits_for_another_rows_prune() {
        // `heap_insert` sets no prune xid: a page whose only dead rows are
        // an aborted transaction's is not pruned, until a deleted row on
        // it calls for it, and then both go.
        let mut cats = HashMap::new();
        let cat = catalog(&mut cats, 1247).expect("pg_type");
        let xacts = |running: &[u64], horizon: u64| Xacts {
            running: running.iter().copied().collect(),
            horizon,
        };
        for (oid, name) in [(20_000, "a"), (20_010, "b")] {
            for w in &types(oid, name) {
                insert(cat, 1, oid, w, &xacts(&[], 100));
            }
        }
        for row in [2, 3] {
            let (at, len) = cat.rows[row].at();
            cat.heap.abort_insert(at, len);
            cat.rows[row].live = false;
        }
        let at = cat.rows[0].ctid;
        let dead = |cat: &Catalog| {
            let lps = cat.heap.pages[14].lps.values();
            lps.filter(|l| matches!(l, Lp::Dead)).count()
        };
        cat.heap.pages[14].free = 500;
        cat.fetch(at, &xacts(&[], 100));
        assert_eq!(dead(cat), 0);
        // A DROP's own reads of the page come while it still runs.
        for row in [0, 1] {
            cat.delete(row, 3, 100, &xacts(&[100], 100));
        }
        assert_eq!(dead(cat), 0);
        cat.settle(3, true);
        cat.fetch(at, &xacts(&[], 101));
        assert_eq!(
            (cat.heap.pages[14].free, dead(cat)),
            (500 + 4 * TYPE_LEN, 4)
        );
    }

    #[test]
    fn a_scan_prunes_only_the_pages_it_reads() {
        let store = 0x5eed_0005;
        write(store, 5, 1, 20_000, &types(20_000, "a"));
        end_xact(store, 1, true);
        drop_group(store, 5, 2, 20_000, &[1247]);
        end_xact(store, 2, true);
        {
            let mut st = state();
            let cat = st.dbs.get_mut(&(store, 5)).and_then(|c| c.get_mut(&1247));
            cat.expect("written").heap.pages[14].free = 500;
        }
        read(store, 5, 1247, Some(&[0]));
        assert_eq!(page(store, 5, 1247, 14).2, 0);
        read(store, 5, 1247, None);
        let (free, _, dead) = page(store, 5, 1247, 14);
        assert_eq!((free, dead), (500 + 2 * TYPE_LEN, 2));
        forget_store(store);
    }

    #[test]
    fn pruning_redirects_a_hot_chains_root_to_its_live_version() {
        let store = 0x5eed_0006;
        let class = |update_of| Write {
            catalog: PG_CLASS,
            len: CLASS_LEN,
            keys: vec![(2662, vec![Bson::Int64(16385)])],
            update_of,
        };
        write(store, 5, 1, 16385, &[class(None), class(Some((0, true)))]);
        end_xact(store, 1, true);
        let at = |index| live_places(store, 5, PG_CLASS, index);
        assert_eq!(at(2662), vec![(vec![Bson::Int64(16385)], 3)]);
        {
            let mut st = state();
            let cat = st.dbs.get_mut(&(store, 5)).and_then(|c| c.get_mut(&1259));
            cat.expect("written").heap.pages[0].free = 500;
        }
        read(store, 5, PG_CLASS, Some(&[0]));
        {
            let st = state();
            let heap = &st.dbs[&(store, 5)][&PG_CLASS].heap;
            assert_eq!(heap.pages[0].lps.get(&2), Some(&Lp::Redirect(3)));
            assert_eq!(heap.pages[0].free, 500 + CLASS_LEN);
        }
        // Its entry still points at the root, its version is where it was.
        assert_eq!(rows(store, 5, PG_CLASS, 2662, None)[0].1, 2);
        assert_eq!(at(2662)[0].1, 3);
        forget_store(store);
    }

    #[test]
    fn a_shared_catalogs_rows_are_every_databases() {
        // CREATE DATABASE from database 5: its pg_database row is in the
        // cluster's one pg_database heap, block 0 (measured on 15.20, whose
        // initdb pg_database is 15.19's).
        let store = 0x5eed_0003;
        let w = Write {
            catalog: 1262,
            len: DATABASE_LEN,
            keys: vec![(2671, vec![s("d2")]), (2672, vec![Bson::Int64(70000)])],
            update_of: None,
        };
        write(store, 5, 1, 70000, std::slice::from_ref(&w));
        end_xact(store, 1, true);
        let seen = |db: i64| rows(store, db, 1262, 2671, Some(&s("d2")));
        assert_eq!(seen(5), seen(70000));
        assert_eq!(seen(9).first().map(|r| r.1 / 65536), Some(0));
        drop_database(store, 2, 70000);
        end_xact(store, 2, true);
        assert!(seen(5).is_empty());
        forget_store(store);
    }
}
