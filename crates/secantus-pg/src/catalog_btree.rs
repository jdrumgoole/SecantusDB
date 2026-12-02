//! The pages a catalog index scan reads (RP-291), counted as
//! `pg_statio_sys_indexes` counts them: each B-tree index of the catalogs
//! is modelled page by page ([`crate::btree_model`]), and a scan reads the
//! metapage on its backend's first use of the index (`_bt_metaversion`,
//! which then caches it in `rd_amcache`), the way down from the root, and
//! each leaf it walks right across (`_bt_first`, `_bt_readpage`).
//!
//! Each index is PostgreSQL 15.19's own: the pages `initdb` left, read from
//! a fresh cluster's files by `tools/probes/pg15_system_catalog_dump.py`
//! into `pg15_catalog_indexes.txt` -- which block holds which tuples, each
//! tuple's key as decoded from its bytes and its heap TIDs, every internal
//! page's downlinks. Nothing is read from this server's catalogs to build
//! it: reading a catalog's rows on a statement's path cost a new session
//! hundreds of milliseconds, inside a transaction that changed the
//! catalogs it blinded the session to its own new objects, and off a
//! statement's path it lost other sessions' new tables.
//!
//! The heap blocks behind a scan are counted too, over `initdb`'s heaps
//! (`catalog_heap.rs`). Not yet modelled, and recorded in RP-291: a row
//! any database adds after `initdb` (placing later catalog rows, and their
//! index entries), and VACUUM's deletion of dead entries.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::OnceLock;

use bson::Bson;

use crate::btree_model::{BTree, LayoutPage, Shape};
use crate::catalog_facts::builtin;
use crate::catalog_heap::{initdb_heaps, InitdbHeap};
use crate::catcache::{Backend, PageScan, K};
use crate::PgHandler;

/// One built-in index as `initdb` left it.
struct Layout {
    root: u32,
    /// Its key columns' types.
    types: Vec<i64>,
    pages: Vec<LayoutPage>,
    /// Each leaf's tuples' keys and heap TIDs, by block, in page order.
    entries: HashMap<u32, Vec<(Vec<Bson>, i64)>>,
}

impl Layout {
    /// Every leaf tuple in index order: the leaves leftmost first, along
    /// their right links.
    fn in_order(&self) -> Vec<(Vec<Bson>, i64)> {
        let by_block: HashMap<u32, &LayoutPage> = self.pages.iter().map(|p| (p.block, p)).collect();
        let mut at = self.root;
        while let Some(p) = by_block.get(&at).filter(|p| p.level > 0) {
            match p.items.first() {
                Some(c) => at = *c,
                None => return Vec::new(),
            }
        }
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while at != 0 && seen.insert(at) {
            out.extend(self.entries.get(&at).into_iter().flatten().cloned());
            at = by_block.get(&at).map_or(0, |p| p.next);
        }
        out
    }
}

/// `\index oid root level type...`, then per page `block flags next level
/// items` (a leaf's items each tuple's TID count, run-length coded as
/// `1x40`; an internal page's its downlinks), and after a leaf page one
/// `= tid[,tid...]<TAB>key...` line per tuple, a TID as `block.offset`,
/// a key value as its type's text output (escaped as COPY escapes it,
/// `\N` for NULL).
fn parse(text: &str) -> HashMap<i64, Layout> {
    let mut out: HashMap<i64, Layout> = HashMap::new();
    let mut current = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("\\index ") {
            let f: Vec<i64> = rest.split(' ').filter_map(|v| v.parse().ok()).collect();
            if let [oid, root, _level, ref types @ ..] = f[..] {
                out.insert(
                    secantus_pgplan::initdb::key(oid),
                    Layout {
                        root: root as u32,
                        types: types.to_vec(),
                        pages: Vec::new(),
                        entries: HashMap::new(),
                    },
                );
                current = Some(oid);
            }
            continue;
        }
        let Some(layout) = current.and_then(|o| out.get_mut(&o)) else {
            continue;
        };
        if let Some(rest) = line.strip_prefix("= ") {
            let mut cells = rest.split('\t');
            let tids: Vec<i64> = cells
                .next()
                .unwrap_or("")
                .split(',')
                .filter_map(|t| {
                    let (b, o) = t.split_once('.')?;
                    Some(b.parse::<i64>().ok()? * 65536 + o.parse::<i64>().ok()?)
                })
                .collect();
            let key: Vec<Bson> = cells
                .zip(&layout.types)
                .map(|(c, typ)| value(c, *typ))
                .collect();
            let block = layout.pages.last().map_or(0, |p| p.block);
            let leaf = layout.entries.entry(block).or_default();
            for t in tids {
                leaf.push((key.clone(), t));
            }
            continue;
        }
        let mut f = line.splitn(5, ' ');
        let mut num = || f.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        let (block, flags, next, level) = (num(), num(), num(), num());
        let items_text = line.splitn(5, ' ').nth(4).unwrap_or("");
        // A deleted page (`BTP_DELETED`) holds nothing a scan reaches.
        if flags & 4 != 0 {
            continue;
        }
        let mut items = Vec::new();
        for part in items_text.split(',').filter(|p| !p.is_empty()) {
            match part.split_once('x') {
                Some((n, times)) => {
                    let (n, times): (u32, usize) =
                        (n.parse().unwrap_or(1), times.parse().unwrap_or(1));
                    items.extend(std::iter::repeat_n(n, times));
                }
                None => items.push(part.parse().unwrap_or(0)),
            }
        }
        layout.pages.push(LayoutPage {
            block,
            level,
            next,
            items,
        });
    }
    out
}

/// A key value from its text output, as the shape compares it. An oid
/// (and a TOAST relation's name, which carries one) was recorded at the
/// reference cluster's numbering: read at this host's (RP-1546), where an
/// object the host did not make keeps its place in the order.
fn value(text: &str, typ: i64) -> Bson {
    if text == "\\N" {
        return Bson::Null;
    }
    let moved;
    let text = match typ {
        26 | 24 | OIDVECTOR => {
            moved = secantus_pgplan::initdb::remap_ints(text);
            moved.as_str()
        }
        NAME => {
            moved = secantus_pgplan::initdb::remap_toast_names(text);
            moved.as_str()
        }
        _ => text,
    };
    let text = text
        .replace("\\t", "\t")
        .replace("\\n", "\n")
        .replace("\\\\", "\\");
    match typ {
        NAME | TEXT | CHAR => Bson::String(text),
        BOOL => Bson::Boolean(text == "t"),
        OIDVECTOR | INT2VECTOR => normal(&Bson::String(text), typ),
        _ => text.parse::<i64>().map_or(Bson::String(text), Bson::Int64),
    }
}

/// The trees, one per built-in index, built on first use.
fn trees() -> &'static HashMap<i64, OnceLock<Option<Tree>>> {
    static T: OnceLock<HashMap<i64, OnceLock<Option<Tree>>>> = OnceLock::new();
    T.get_or_init(|| layouts().keys().map(|k| (*k, OnceLock::new())).collect())
}

fn layouts() -> &'static HashMap<i64, Layout> {
    static L: OnceLock<HashMap<i64, Layout>> = OnceLock::new();
    L.get_or_init(|| parse(include_str!("pg15_catalog_indexes.txt")))
}

fn tree(index: i64) -> Option<&'static Tree> {
    trees()
        .get(&index)?
        .get_or_init(|| {
            let l = layouts().get(&index)?;
            let unique = builtin().indexes.get(&index).is_some_and(|i| i.unique);
            let shape = CatalogShape {
                types: l.types.clone(),
                unique,
            };
            let btree = if l.root == 0 {
                BTree::build(&shape, Vec::new())
            } else {
                BTree::from_layout(&shape, l.root, &l.pages, l.in_order())?
            };
            Some(Tree { shape, btree })
        })
        .as_ref()
}

/// A catalog index's size as the planner reads it for `IndexOptInfo`:
/// its blocks (`RelationGetNumberOfBlocks`, the metapage among them) and
/// its root's level (`_bt_getrootheight`), from `initdb`'s pages.
pub(crate) fn initdb_index_size(index: i64) -> Option<(u32, u32)> {
    let t = tree(index)?;
    Some((t.btree.pages(), t.btree.height()))
}

/// A catalog index's key columns, by type: how PostgreSQL's default
/// operator class orders each (a catalog's `name` and `text` columns
/// under the "C" collation) and lays it out in an index tuple.
pub(crate) struct CatalogShape {
    types: Vec<i64>,
    unique: bool,
}

const BOOL: i64 = 16;
const CHAR: i64 = 18;
const NAME: i64 = 19;
const INT8: i64 = 20;
const INT2: i64 = 21;
const INT2VECTOR: i64 = 22;
const INT4: i64 = 23;
const TEXT: i64 = 25;
const OIDVECTOR: i64 = 30;
const FLOAT4: i64 = 700;
const FLOAT8: i64 = 701;

/// A value as the shape compares it: integers as int64, `oidvector` and
/// `int2vector` as arrays of them, `name`, `text` and `"char"` as strings.
fn normal(v: &Bson, typ: i64) -> Bson {
    match (v, typ) {
        (Bson::Null, _) => Bson::Null,
        (Bson::String(s), OIDVECTOR | INT2VECTOR) => Bson::Array(
            s.split_whitespace()
                .filter_map(|x| x.parse::<i64>().ok())
                .map(Bson::Int64)
                .collect(),
        ),
        (Bson::Array(a), _) => Bson::Array(
            a.iter()
                .map(|x| crate::bson_i64(x).map_or(Bson::Null, Bson::Int64))
                .collect(),
        ),
        (Bson::String(_), _) | (Bson::Boolean(_), _) => v.clone(),
        _ => crate::bson_i64(v).map_or_else(|| v.clone(), Bson::Int64),
    }
}

fn from_k(k: &K, typ: i64) -> Bson {
    match k {
        K::O(v) => Bson::Int64(*v),
        K::N(s) => normal(&Bson::String(s.clone()), typ),
    }
}

/// `oid`, `regproc` and the other unsigned 32-bit types compare unsigned.
fn unsigned(typ: i64) -> bool {
    !matches!(typ, INT2 | INT4 | INT8)
}

impl Shape for CatalogShape {
    fn nkeyatts(&self) -> usize {
        self.types.len()
    }

    fn cmp_attr(&self, attr: usize, a: &Bson, b: &Bson) -> Ordering {
        let typ = self.types.get(attr).copied().unwrap_or(0);
        let int = |v: i64| if unsigned(typ) { v as u32 as i64 } else { v };
        match (a, b) {
            // NULLS LAST, the default.
            (Bson::Null, Bson::Null) => Ordering::Equal,
            (Bson::Null, _) => Ordering::Greater,
            (_, Bson::Null) => Ordering::Less,
            (Bson::String(x), Bson::String(y)) => x.as_bytes().cmp(y.as_bytes()),
            (Bson::Boolean(x), Bson::Boolean(y)) => x.cmp(y),
            // `btoidvectorcmp`, `btint2vectorcmp`: the shorter first, then
            // element by element.
            (Bson::Array(x), Bson::Array(y)) => x.len().cmp(&y.len()).then_with(|| {
                for (p, q) in x.iter().zip(y) {
                    let (p, q) = (crate::bson_i64(p), crate::bson_i64(q));
                    let o = p.map(|v| v as u32).cmp(&q.map(|v| v as u32));
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                Ordering::Equal
            }),
            _ => match (crate::bson_i64(a), crate::bson_i64(b)) {
                (Some(x), Some(y)) => int(x).cmp(&int(y)),
                _ => Ordering::Equal,
            },
        }
    }

    /// `index_form_tuple`: the 8-byte header (16 with a null bitmap), each
    /// value at its type's alignment, MAXALIGNed.
    fn tuple_size(&self, attrs: &[Bson]) -> i64 {
        let align = |n: i64, a: i64| (n + a - 1) / a * a;
        let nulls = attrs.iter().any(|v| matches!(v, Bson::Null));
        let mut size: i64 = if nulls { 16 } else { 8 };
        for (v, typ) in attrs.iter().zip(&self.types) {
            if matches!(v, Bson::Null) {
                continue;
            }
            size = match *typ {
                BOOL | CHAR => size + 1,
                // `name_ops` keeps a `cstring`: its bytes and a NUL.
                NAME => {
                    size + match v {
                        Bson::String(s) => s.len() as i64 + 1,
                        _ => 1,
                    }
                }
                INT2 => align(size, 2) + 2,
                INT8 | FLOAT8 => align(size, 8) + 8,
                // Plain storage keeps the 4-byte header: `vl_len_`, `ndim`,
                // `dataoffset`, `elemtype`, `dim1`, `lbound1`, the values.
                OIDVECTOR | INT2VECTOR => {
                    let n = match v {
                        Bson::Array(a) => a.len() as i64,
                        _ => 0,
                    };
                    let elem = if *typ == OIDVECTOR { 4 } else { 2 };
                    align(size, 4) + 24 + elem * n
                }
                // A short value takes a 1-byte header, unaligned.
                TEXT => {
                    let n = match v {
                        Bson::String(s) => s.len() as i64,
                        _ => 0,
                    };
                    if n < 127 {
                        size + 1 + n
                    } else {
                        align(size, 4) + 4 + n
                    }
                }
                FLOAT4 | INT4 => align(size, 4) + 4,
                _ => align(size, 4) + 4,
            };
        }
        (size + 7) & !7
    }

    fn dedup(&self) -> bool {
        true
    }

    fn unique(&self) -> bool {
        self.unique
    }
}

/// One built-in catalog index.
struct Tree {
    shape: CatalogShape,
    btree: BTree,
}

/// The visibility map's page 0, as a block of the table's buffers: a fork
/// of its own, so never one of the heap's blocks.
const VM_PAGE: i64 = -1;

/// A row returned beyond `initdb`'s tuples, as a block of the table's
/// buffers: where DDL put it is not modelled yet (RP-291), so each is a
/// block of its own, apart from the heap's.
fn unplaced_block(n: usize) -> i64 {
    -2 - n as i64
}

/// The heap of a catalog a scan reads in one database: the visibility
/// map's bits and the heap's length as `initdb` left them, or as the
/// database's DDL has left them since (`catalog_places.rs`).
struct HeapView<'a> {
    initdb: &'a InitdbHeap,
    placed: Option<(Vec<bool>, u32)>,
}

impl<'a> HeapView<'a> {
    fn new(store: usize, db: i64, table: i64) -> Option<Self> {
        Some(HeapView {
            initdb: initdb_heaps().get(&table)?,
            placed: crate::catalog_places::heap_state(store, db, table),
        })
    }

    #[cfg(test)]
    fn initdb(table: i64) -> Option<Self> {
        Some(HeapView {
            initdb: initdb_heaps().get(&table)?,
            placed: None,
        })
    }

    /// `VM_ALL_VISIBLE`.
    fn all_visible(&self, block: i64) -> bool {
        match &self.placed {
            Some((bits, _)) => usize::try_from(block)
                .ok()
                .and_then(|b| bits.get(b))
                .copied()
                .unwrap_or(false),
            None => self.initdb.block_all_visible(block),
        }
    }

    /// `RelationGetNumberOfBlocks`.
    fn blocks(&self) -> u32 {
        self.placed.as_ref().map_or(self.initdb.blocks, |p| p.1)
    }
}

/// What an index-only scan reads of catalog `heap` for the index tuples
/// `tids` (in index order) and `rows` rows returned (`IndexOnlyNext`):
/// for each tuple `visibilitymap_get_status` reads the visibility map's
/// page -- once, keeping it pinned, and never when the heap has no map
/// fork -- and a tuple whose block it does not mark all-visible is
/// fetched from the heap, its block read when the block fetched before
/// it was another (`heapam_index_fetch_tuple` keeps its buffer). A row
/// DDL wrote is on a page whose bit the write cleared (`heap_insert`'s
/// `visibilitymap_clear`), so it is fetched; a row returned beyond `tids`
/// was written by DDL whose rows are not placed yet, and is fetched as a
/// block of its own. The table's blocks read, in order, and the tuples
/// fetched.
fn index_only_reads(heap: &HeapView, tids: &[i64], rows: usize) -> (Vec<i64>, usize) {
    let later = rows.saturating_sub(tids.len());
    let mut pages = Vec::new();
    if heap.initdb.vm_fork && (!tids.is_empty() || later > 0) {
        pages.push(VM_PAGE);
    }
    let mut last = None;
    let mut fetched = 0;
    for tid in tids {
        let block = tid / 65536;
        if heap.all_visible(block) {
            continue;
        }
        fetched += 1;
        if last != Some(block) {
            pages.push(block);
            last = Some(block);
        }
    }
    pages.extend((0..later).map(unplaced_block));
    (pages, fetched + later)
}

/// The index tuples of catalog index `t` whose leading key columns are
/// `key`, in index order.
fn key_tids(t: &Tree, key: &[K]) -> (Vec<u32>, Vec<i64>) {
    if t.btree.root.is_none() {
        return (Vec::new(), Vec::new());
    }
    let prefix: Vec<Bson> = key
        .iter()
        .zip(&t.shape.types)
        .map(|(k, typ)| from_k(k, *typ))
        .collect();
    t.btree.prefix_scan(&t.shape, &prefix)
}

/// The heap TIDs a scan of catalog index `t` (`index`) for the rows whose
/// leading key columns are `key` returns in database `(store, db)`, in
/// index order: `initdb`'s tuples, and the rows its DDL wrote since
/// (`catalog_places.rs`) -- of these, with `above`, only those whose next
/// key column is above it (`RelationBuildTupleDesc`'s `attnum > 0`) --
/// with the index pages the scan reads over `initdb`'s tree.
fn scan_tids(
    store: usize,
    db: i64,
    index: i64,
    t: &Tree,
    key: &[K],
    above: Option<i64>,
) -> (Vec<u32>, Vec<i64>) {
    let (pages, tids) = key_tids(t, key);
    let Some(table) = builtin().indexes.get(&index).map(|i| i.table) else {
        return (pages, tids);
    };
    let prefix: Vec<Bson> = key
        .iter()
        .zip(&t.shape.types)
        .map(|(k, typ)| from_k(k, *typ))
        .collect();
    let shape = &t.shape;
    let matches = |k: &[Bson]| {
        prefix.iter().enumerate().all(|(a, p)| {
            k.get(a)
                .is_some_and(|v| shape.cmp_attr(a, p, v) == Ordering::Equal)
        })
    };
    let mut later: Vec<(Vec<Bson>, i64)> =
        crate::catalog_places::rows(store, db, table, index, prefix.first())
            .into_iter()
            .filter(|(k, _)| matches(k))
            .filter(|(k, _)| {
                above.is_none_or(|floor| {
                    k.get(prefix.len())
                        .and_then(crate::bson_i64)
                        .is_some_and(|v| v > floor)
                })
            })
            .collect();
    if later.is_empty() {
        return (pages, tids);
    }
    let order = |a: &(Vec<Bson>, i64), b: &(Vec<Bson>, i64)| {
        for attr in 0..shape.nkeyatts() {
            match (a.0.get(attr), b.0.get(attr)) {
                (Some(x), Some(y)) => match shape.cmp_attr(attr, x, y) {
                    Ordering::Equal => {}
                    o => return o,
                },
                _ => break,
            }
        }
        a.1.cmp(&b.1)
    };
    if !tids.is_empty() {
        // Both: in index order, by key and then TID.
        let tid_set: std::collections::HashSet<i64> = tids.iter().copied().collect();
        if let Some(l) = layouts().get(&index) {
            later.extend(
                l.in_order()
                    .into_iter()
                    .filter(|(k, tid)| tid_set.contains(tid) && matches(k)),
            );
        }
    }
    later.sort_by(order);
    (pages, later.into_iter().map(|(_, tid)| tid).collect())
}

/// Where each row of a built-in catalog is in its heap in one database,
/// found by its key in one of the catalog's unique indexes: a heap scan
/// (`heapgettup`, as ANALYZE's `acquire_sample_rows` reads a table) meets
/// the rows block by block, each block's in offset order.
pub(crate) struct HeapOrder {
    /// The index's key columns, as `pg_index.indkey` names them.
    pub(crate) attnums: Vec<i64>,
    types: Vec<i64>,
    /// Each key's live tuple, as `block * 65536 + offset`.
    at: HashMap<String, i64>,
}

impl HeapOrder {
    fn key(&self, key: &[Bson]) -> String {
        format!("{key:?}")
    }

    /// Where the row whose key columns hold `values` is; `None` for a
    /// row whose place is not modelled (DDL other than RP-291's, or one
    /// written before a restart).
    pub(crate) fn place(&self, values: &[Option<&Bson>]) -> Option<i64> {
        let key: Vec<Bson> = values
            .iter()
            .zip(&self.types)
            .map(|(v, typ)| v.map_or(Bson::Null, |v| normal(v, *typ)))
            .collect();
        self.at.get(&self.key(&key)).copied()
    }
}

/// [`HeapOrder`] of catalog `table` in database `(store, db)`: `initdb`'s
/// rows where it left them -- the live tuple a HOT chain's root redirects
/// to, not the root its index entries point at -- and the rows DDL wrote
/// since where they were placed (`catalog_places.rs`). Keyed by the
/// catalog's unique index of fewest columns (the lowest oid among them)
/// that `initdb`'s dump holds; `None` for a catalog with none.
pub(crate) fn heap_order(store: usize, db: i64, table: i64) -> Option<HeapOrder> {
    let facts = builtin();
    let heap = initdb_heaps().get(&table)?;
    let mut indexes: Vec<&crate::catalog_facts::CatalogIndex> = facts
        .indexes_of
        .get(&table)?
        .iter()
        .filter_map(|i| facts.indexes.get(i))
        .filter(|i| i.unique && !i.keys.is_empty() && i.keys.iter().all(|k| *k > 0))
        .filter(|i| layouts().contains_key(&i.oid))
        .collect();
    indexes.sort_by_key(|i| (i.keys.len(), i.oid));
    let index = indexes.first()?;
    let layout = layouts().get(&index.oid)?;
    let live: std::collections::HashSet<i64> = heap.tids.iter().copied().collect();
    let mut order = HeapOrder {
        attnums: index.keys.clone(),
        types: layout.types.clone(),
        at: HashMap::new(),
    };
    for (key, root) in layout.in_order() {
        let (block, off) = (root / 65536, (root % 65536) as u16);
        let tuple = match usize::try_from(block)
            .ok()
            .and_then(|b| heap.pages.get(b))
            .and_then(|p| p.lps.get(&off))
        {
            Some(crate::heap_page::Lp::Redirect(to)) => block * 65536 + i64::from(*to),
            _ => root,
        };
        if live.contains(&tuple) {
            let k = order.key(&key);
            // A recorded row the host's `initdb` did not make (a reference
            // collation) shares the key of the one before it here
            // (`initdb::key`, RP-1546): that one keeps its own place.
            order.at.entry(k).or_insert(tuple);
        }
    }
    for (key, at) in crate::catalog_places::live_places(store, db, table, index.oid) {
        let key: Vec<Bson> = key
            .iter()
            .zip(&order.types)
            .map(|(v, typ)| normal(v, *typ))
            .collect();
        let k = order.key(&key);
        order.at.insert(k, at);
    }
    Some(order)
}

/// `Heap Fetches` of an index-only scan of catalog index `index` for the
/// rows whose leading key columns are `key`, returning `rows` rows, in
/// database `(store, db)` (`IndexOnlyNext`): a tuple whose heap block the
/// visibility map does not mark all-visible is fetched from the heap, and
/// counted, before its visibility is checked ([`index_only_reads`]).
/// `None` for an index this server does not model.
pub(crate) fn index_only_heap_fetches(
    store: usize,
    db: i64,
    index: i64,
    key: &[K],
    rows: usize,
) -> Option<usize> {
    let t = tree(index)?;
    let table = builtin().indexes.get(&index)?.table;
    let heap = HeapView::new(store, db, table)?;
    Some(index_only_reads(&heap, &scan_tids(store, db, index, t, key, None).1, rows).1)
}

impl PgHandler {
    /// Count the pages each catalog scan in `scans` read, in order.
    ///
    /// An index scan reads the metapage, which `_bt_metaversion` and then
    /// `_bt_getroot` read and cache in `rd_amcache` on the backend's first
    /// scan -- but never cache while the index has no root, so that both
    /// read it on every scan of an empty index -- then the way down and
    /// the leaves; and then the heap block of each tuple it returns, in
    /// index order, a block again only when the one before was another
    /// (`heapam_index_fetch_tuple` keeps its buffer pinned, and
    /// `ReleaseAndReadBuffer` reads nothing for the block it holds).
    /// `_bt_getrootheight` (no key) reads the metapage alone, and caches
    /// it as they do. A sequential scan reads every block of the heap.
    ///
    /// An index-only scan reads the visibility map and fetches only what it
    /// does not mark all-visible ([`index_only_reads`]).
    ///
    /// The heap is `initdb`'s (`catalog_heap.rs`) with the rows the
    /// database's DDL has written into it since (`catalog_places.rs`); a
    /// row other DDL wrote is not placed yet (RP-291).
    pub(crate) fn catalog_index_pages(&self, be: &mut Backend, scans: Vec<PageScan>) {
        if scans.is_empty() || !self.tracking() {
            return;
        }
        let stats = self.stats();
        let (store, db) = (std::sync::Arc::as_ptr(&self.storage) as usize, stats.db);
        let capacity = self.buffer_pages();
        for scan in scans {
            let (index, key, only, above) = match scan {
                PageScan::Seq(table) => {
                    if let Some(h) = HeapView::new(store, db, table) {
                        stats.pages(table, 0..i64::from(h.blocks()), capacity);
                    }
                    crate::catalog_places::read(store, db, table, None);
                    continue;
                }
                PageScan::Index(index, key) => (index, key, None, None),
                PageScan::IndexAbove(index, key, floor) => (index, Some(key), None, Some(floor)),
                PageScan::IndexOnly(index, key, rows) => (index, Some(key), Some(rows), None),
            };
            let Some(t) = tree(index) else {
                continue;
            };
            let table = builtin().indexes.get(&index).map(|i| i.table);
            let mut blocks: Vec<i64> = Vec::new();
            let mut heap: Vec<i64> = Vec::new();
            let mut tids = Vec::new();
            if t.btree.root.is_none() {
                // No root: nothing is cached.
                blocks.push(0);
                if let Some(key) = &key {
                    blocks.push(0);
                    tids = scan_tids(store, db, index, t, key, above).1;
                }
            } else {
                if be.read_metapage(index) {
                    blocks.push(0);
                }
                if let Some(key) = &key {
                    let (pages, found) = scan_tids(store, db, index, t, key, above);
                    blocks.extend(pages.into_iter().map(i64::from));
                    tids = found;
                }
            }
            match only {
                Some(rows) => {
                    if let Some(h) = table.and_then(|t| HeapView::new(store, db, t)) {
                        heap = index_only_reads(&h, &tids, rows).0;
                    }
                }
                None => {
                    for tid in tids {
                        let block = tid / 65536;
                        if heap.last() != Some(&block) {
                            heap.push(block);
                        }
                    }
                }
            }
            stats.pages(index, blocks, capacity);
            if let (false, Some(table)) = (heap.is_empty(), table) {
                crate::catalog_places::read(store, db, table, Some(&heap));
                stats.pages(table, heap, capacity);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pg_depends_rows_are_the_ones_its_15_19_indexes_hold() {
        // The rows were dumped from 15.20, the heap and the indexes from
        // 15.19 (RP-1329): each row's (classid, objid, objsubid) and
        // (refclassid, refobjid, refobjsubid) are the keys 15.19's two
        // indexes hold for its TID, so only `deptype` is 15.20's word.
        let heap = &initdb_heaps()[&2608];
        let rows: Vec<Vec<&str>> = crate::system_catalogs::dumped("pg_depend")
            .lines()
            .map(|l| l.split('\t').collect())
            .collect();
        assert_eq!((rows.len(), heap.tids.len()), (1831, 1831));
        for (index, first) in [(2673, 0), (2674, 3)] {
            let keys: HashMap<i64, Vec<Bson>> = layouts()[&index]
                .in_order()
                .into_iter()
                .map(|(key, tid)| (tid, key))
                .collect();
            assert_eq!(keys.len(), rows.len(), "index {index}");
            for (tid, row) in heap.tids.iter().zip(&rows) {
                let got: Vec<Option<i64>> = keys[tid].iter().map(crate::bson_i64).collect();
                let want: Vec<Option<i64>> = row[first..first + 3]
                    .iter()
                    .map(|v| v.parse().ok())
                    .collect();
                assert_eq!(got, want, "index {index}, tid {tid}");
            }
        }
    }

    #[test]
    fn every_recorded_index_builds() {
        assert!(layouts().len() > 150);
        for (oid, l) in layouts() {
            let t = tree(*oid).unwrap_or_else(|| panic!("index {oid} does not fill its layout"));
            assert_eq!(t.btree.root.is_none(), l.root == 0, "index {oid}");
        }
        // PostgreSQL's order is the shape's: every index's tuples are
        // already sorted as this model compares them.
        for (oid, l) in layouts() {
            let shape = &tree(*oid).expect("built").shape;
            for w in l.in_order().windows(2) {
                let o = (0..shape.nkeyatts())
                    .map(|a| shape.cmp_attr(a, &w[0].0[a], &w[1].0[a]))
                    .find(|o| *o != Ordering::Equal)
                    .unwrap_or(Ordering::Equal);
                assert_ne!(
                    o,
                    Ordering::Greater,
                    "index {oid}: {:?} before {:?}",
                    w[0],
                    w[1]
                );
            }
        }
        // pg_class_relname_nsp_index: a root over three leaves.
        let c = &layouts()[&2663];
        assert_eq!((c.root, c.in_order().len()), (3, 410));
        assert_eq!(c.types, vec![NAME, 26]);
    }

    #[test]
    fn every_initdb_row_has_its_own_place_in_the_heap() {
        // Each catalog with a unique index keys every live tuple of its
        // `initdb` heap once: the HOT chains' roots redirect to them.
        let mut keyed = 0;
        for (table, heap) in initdb_heaps() {
            let Some(order) = heap_order(usize::MAX, 0, *table) else {
                continue;
            };
            let mut places: Vec<i64> = order.at.values().copied().collect();
            places.sort_unstable();
            if matches!(*table, 3456 | 2609) && !secantus_pgplan::initdb::is_reference() {
                // `pg_collation`'s and `pg_description`'s recorded heaps
                // hold the reference cluster's collations and their
                // comments (RP-1546's remainder). A reference row this
                // host did not make keys as the one before it, and has no
                // place of its own; a collation only this host made
                // (`kok-IN-x-icu` here) was never in the recorded heap, so
                // it has no modelled place either. Every other key has its
                // own place in the recorded heap.
                let keys = places.len();
                places.dedup();
                assert_eq!(places.len(), keys, "{}: two keys at one place", heap.name);
                assert!(places.iter().all(|p| heap.tids.contains(p)));
                if *table == 3456 {
                    assert_eq!(order.attnums, vec![1]);
                    for (oid, name, _) in secantus_pgplan::collation::icu_collations() {
                        if secantus_pgplan::initdb::is_recorded_icu(name) {
                            assert!(
                                order.place(&[Some(&Bson::Int64(oid))]).is_some(),
                                "{name} ({oid}) has no place"
                            );
                        }
                    }
                }
            } else {
                assert_eq!(places, heap.tids, "{}", heap.name);
            }
            keyed += 1;
        }
        assert!(keyed > 40, "{keyed}");
        // pg_class by oid (`select oid, ctid from pg_class` in a fresh
        // database): pg_type's row is the heap-only tuple (0,47) that the
        // root its index entry names, (0,1), redirects to; pg_class's own
        // an ordinary tuple, (7,58).
        let class = heap_order(usize::MAX, 0, 1259).expect("pg_class");
        assert_eq!(class.attnums, vec![1]);
        assert_eq!(class.place(&[Some(&Bson::Int32(1247))]), Some(47));
        assert_eq!(
            class.place(&[Some(&Bson::Int64(1259))]),
            Some(7 * 65536 + 58)
        );
        assert_eq!(class.place(&[Some(&Bson::Int64(16384))]), None);
    }

    #[test]
    fn an_index_only_scan_fetches_only_what_the_visibility_map_does_not_cover() {
        // pg_attribute_relid_attnam_index for pg_class's 39 columns:
        // initdb's VACUUM left every pg_attribute block all-visible.
        assert_eq!(
            index_only_heap_fetches(0, 0, 2658, &[K::O(1259)], 39),
            Some(0)
        );
        // Two rows a later ALTER TABLE added are on a page it cleared.
        assert_eq!(
            index_only_heap_fetches(0, 0, 2658, &[K::O(1259)], 41),
            Some(2)
        );
        // A heap with no visibility map fork has no block all-visible.
        let heaps = initdb_heaps();
        let no_vm = heaps
            .values()
            .find(|h| !h.tids.is_empty() && h.all_visible.iter().all(|v| !v));
        if let Some(h) = no_vm {
            assert!(!h.block_all_visible(0), "{}", h.name);
        }
        assert!(heaps[&1249].block_all_visible(0));
        assert!(!heaps[&1249].block_all_visible(i64::from(heaps[&1249].blocks)));
    }

    #[test]
    fn an_index_only_scan_reads_the_visibility_map_once_then_what_it_does_not_cover() {
        let heaps = initdb_heaps();
        let reads = |index: i64, key: &[K], rows: usize| {
            let t = tree(index).expect("a catalog index");
            let table = builtin().indexes[&index].table;
            index_only_reads(
                &HeapView::initdb(table).expect("a catalog"),
                &key_tids(t, key).1,
                rows,
            )
        };
        // pg_class_relname_nsp_index for `pg_type`: initdb left its block
        // all-visible, so only the map's page is read.
        let pg_type = [K::N("pg_type".into())];
        assert_eq!(reads(2663, &pg_type, 1), (vec![VM_PAGE], 0));
        // A name initdb never wrote: one row written later is fetched.
        let later = [K::N("rpc_t".into())];
        assert_eq!(
            reads(2663, &later, 1),
            (vec![VM_PAGE, unplaced_block(0)], 1)
        );
        // Nothing returned reads nothing, not even the map.
        assert_eq!(reads(2663, &later, 0), (vec![], 0));
        // pg_database has a map with no bit set: its block is fetched.
        let template1 = [K::N("template1".into())];
        assert_eq!(reads(2671, &template1, 1), (vec![VM_PAGE, 0], 1));
        // pg_attrdef has no block and no map fork: a later row is fetched
        // with no map page read (`vm_readbuf` finds no fork).
        assert_eq!(heaps[&2604].blocks, 0);
        assert_eq!(reads(2656, &[K::O(16384)], 1), (vec![unplaced_block(0)], 1));
    }

    #[test]
    fn every_index_entry_names_a_block_of_its_initdb_heap() {
        // Each index's entries against its table's recorded heap: one per
        // tuple, as many on each heap block (an entry names a HOT chain's
        // root, which is on its live tuple's page).
        let heaps = crate::catalog_heap::initdb_heaps();
        let per_block = |tids: &mut dyn Iterator<Item = i64>| {
            let mut m: HashMap<i64, usize> = HashMap::new();
            for t in tids {
                *m.entry(t / 65536).or_default() += 1;
            }
            m
        };
        for (index, table) in [
            (2662, 1259),
            (2663, 1259),
            (3455, 1259),
            (2658, 1249),
            (2659, 1249),
            (2690, 1255),
            (2691, 1255),
            (2684, 2615),
            (2685, 2615),
            (2678, 2610),
            (2679, 2610),
            (2703, 1247),
            (2704, 1247),
        ] {
            let entries = layouts()[&index].in_order();
            let heap = &heaps[&table];
            assert_eq!(
                per_block(&mut entries.iter().map(|e| e.1)),
                per_block(&mut heap.tids.iter().copied()),
                "index {index} over {}",
                heap.name
            );
        }
    }

    #[test]
    fn a_scan_returns_its_rows_heap_tids() {
        // pg_class_relname_nsp_index: `pg_class` in `pg_catalog` is one
        // row, on a block of pg_class's initdb heap.
        let t = tree(2663).expect("pg_class_relname_nsp_index");
        let (_, tids) = t.btree.prefix_scan(
            &t.shape,
            &[Bson::String("pg_class".into()), Bson::Int64(11)],
        );
        assert_eq!(tids.len(), 1);
        assert!(tids[0] / 65536 < 14);
        // pg_attribute_relid_attnum_index by pg_class's oid: its every
        // column, user and system.
        let t = tree(2659).expect("pg_attribute_relid_attnum_index");
        let (_, tids) = t.btree.prefix_scan(&t.shape, &[Bson::Int64(1259)]);
        assert_eq!(tids.len(), 33 + 6);
    }

    #[test]
    fn a_name_lookup_reads_the_way_down_to_its_leaf() {
        let t = tree(2663).expect("pg_class_relname_nsp_index");
        let pages = |name: &str| {
            t.btree
                .prefix_scan_pages(&t.shape, &[Bson::String(name.into()), Bson::Int64(11)])
        };
        // The root, then the one leaf the name is on.
        assert_eq!(pages("pg_class").len(), 2);
        assert_eq!(pages("pg_class")[0], 3);
    }

    #[test]
    fn a_scan_reads_the_way_down_and_the_leaves_it_crosses() {
        let shape = CatalogShape {
            types: vec![26, INT2],
            unique: true,
        };
        // Two leaves under a root, as PostgreSQL recorded them.
        let pages = vec![
            LayoutPage {
                block: 1,
                level: 0,
                next: 2,
                items: vec![1; 4],
            },
            LayoutPage {
                block: 2,
                level: 0,
                next: 0,
                items: vec![1; 4],
            },
            LayoutPage {
                block: 3,
                level: 1,
                next: 0,
                items: vec![1, 2],
            },
        ];
        // Relation 10's attributes 1-3, relation 11's 1-3, relation 12's 1-2.
        let mut entries = Vec::new();
        for (rel, n) in [(10, 3), (11, 3), (12, 2)] {
            for att in 1..=n {
                entries.push((
                    vec![Bson::Int64(rel), Bson::Int64(att)],
                    entries.len() as i64,
                ));
            }
        }
        let t = BTree::from_layout(&shape, 3, &pages, entries).expect("fills the layout");
        let scan = |k: &[i64]| {
            let k: Vec<Bson> = k.iter().map(|v| Bson::Int64(*v)).collect();
            t.prefix_scan_pages(&shape, &k)
        };
        assert_eq!(scan(&[10]), vec![3, 1]);
        // Relation 11's rows straddle the two leaves.
        assert_eq!(scan(&[11]), vec![3, 1, 2]);
        assert_eq!(scan(&[11, 2]), vec![3, 2]);
        assert_eq!(scan(&[12]), vec![3, 2]);
        // Too few rows for the layout: no tree.
        assert!(BTree::from_layout(&shape, 3, &pages, Vec::new()).is_none());
    }
}
