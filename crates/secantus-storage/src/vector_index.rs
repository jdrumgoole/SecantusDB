//! Vector indexes: an approximate nearest neighbour graph over one field's
//! vectors, kept in the index's own WiredTiger table. The algorithms are
//! `secantus-vector`'s, which is pgvector 0.6.0's; this is where their nodes
//! live and how they stay in step with the rows.
//!
//! # The table
//!
//! `key_format=u,value_format=u`, a node's id in five bytes, big-endian. A
//! node with upper layers has a lower id than every node without, so the few
//! nodes each search starts through lie together:
//!
//! | key | value |
//! | --- | --- |
//! | `0` | the index's shape and entry point ([`Meta`]) |
//! | `1 id` | a node: its level, the rows it stands for, its vector |
//! | `2 id layer` | its neighbours' ids at that layer |
//!
//! Nothing is read when a store opens. A search reads the first row, then
//! the nodes it walks, and keeps those it read for the next
//! ([`crate::graph_cache`]).
//!
//! # Transactions
//!
//! As in PostgreSQL, an index entry says that some version of a row may have
//! this vector, and the row says whether the reader's snapshot sees it. A
//! write puts its entry in at once, in a transaction of the index's own that
//! commits before the row's does: so whatever a crash or a rollback leaves,
//! no committed row lacks its entry. An entry whose row is gone or has
//! another vector is dead; a search passes over it and VACUUM removes it
//! ([`Storage::vacuum_vector_index`]) once no snapshot can still want it.
//! Two writers of one index never conflict: each neighbour list is written
//! under [`State::link`], from what it holds then.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use bson::spec::BinarySubtype;
use bson::{Bson, Document, RawBsonRef};
use secantus_core::vars::Vars;
use secantus_vector::build::Builder;
use secantus_vector::distance::kernels;
use secantus_vector::hnsw::{
    layer_m, level_of, link, needs_repair, place, search, Element as Neighbour, Entry, Graph,
    NodeId, Params, Scratch, ELEMENT_ROWS,
};
pub use secantus_vector::hnsw::{Metric, DEFAULT_EF_SEARCH};
use secantus_wt::{Cursor, Session};

use super::*;
use crate::graph_cache::{Budget, Change, Kept, Nodes};

/// The catalog option that makes an index a vector index.
pub const VECTOR_OPT: &str = "vectorIndex";

/// What a stored vector starts with: BSON's `float32` vector type and its
/// padding.
const FLOAT32: [u8; 2] = [0x27, 0x00];

/// How many nodes a build lays together (`Builder::near_order`): about a
/// page of short vectors. Measured from 1 to 64, it matters little.
const NEAR_GROUP: usize = 16;

const META: u8 = 0;
const NODE: u8 = 1;
const LIST: u8 = 2;
/// Set in the id of a node with no upper layer.
const BASE: NodeId = 1 << 39;
const ID: usize = 5;

/// What the type bits of an [`EntryKey`] of a vector index start with. Its
/// key is the row's id and its vector, not a key of the table, and the rest
/// of its type bits the index's definition.
const ENTRY_MARK: &[u8] = b"\xffvector\xff";

/// A vector index's definition, as its catalog options hold it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorIndex {
    /// The column, or a search index's dotted path.
    pub field: String,
    /// A search index's graph: it takes every form a document's vector may
    /// have ([`element_bytes`]) and passes over a document whose vector is
    /// of another kind or size.
    pub search: bool,
    pub metric: Metric,
    pub dimensions: usize,
    pub m: usize,
    pub ef_construction: usize,
}

impl VectorIndex {
    /// The value [`VECTOR_OPT`] has for this index.
    pub fn option(&self) -> Document {
        let mut option = bson::doc! {
            "method": "hnsw",
            "metric": self.metric.name(),
            "dimensions": self.dimensions as i32,
            "m": self.m as i32,
            "efConstruction": self.ef_construction as i32,
        };
        if self.search {
            option.insert("search", true);
        }
        option
    }

    /// The definition an index's key and options hold, if it is one of
    /// these.
    pub fn parse(key_spec: &Document, opts: &Document) -> Option<VectorIndex> {
        let opt = opts.get_document(VECTOR_OPT).ok()?;
        let int = |k: &str| usize::try_from(opt.get_i32(k).ok()?).ok();
        Some(VectorIndex {
            field: key_spec.keys().next()?.clone(),
            search: opt.get_bool("search").unwrap_or(false),
            metric: Metric::from_name(opt.get_str("metric").ok()?)?,
            dimensions: int("dimensions")?,
            m: int("m")?,
            ef_construction: int("efConstruction")?,
        })
    }

    fn params(&self) -> Params {
        Params {
            m: self.m,
            ef_construction: self.ef_construction,
            metric: self.metric,
            kernels: kernels(),
        }
    }

    /// A row's vector, if it has one this index holds.
    fn of<'a>(&self, row: &'a Document) -> Option<Cow<'a, [u8]>> {
        if !self.search {
            return match row.get(&self.field)? {
                Bson::Binary(b) if b.subtype == BinarySubtype::Vector => {
                    b.bytes.strip_prefix(&FLOAT32).map(Cow::from)
                }
                _ => None,
            };
        }
        let mut parts = self.field.split('.');
        let mut value = row.get(parts.next()?)?;
        for part in parts {
            value = value.as_document()?.get(part)?;
        }
        self.wanted(match value {
            Bson::Binary(b) if b.subtype == BinarySubtype::Vector => element_bytes(&b.bytes),
            Bson::Array(a) => floats(a.len(), a.iter().map(number)),
            _ => None,
        })
    }

    fn of_raw<'a>(&self, row: &'a bson::RawDocument) -> Option<Cow<'a, [u8]>> {
        if !self.search {
            return match row.get(&self.field).ok()?? {
                RawBsonRef::Binary(b) if b.subtype == BinarySubtype::Vector => {
                    b.bytes.strip_prefix(&FLOAT32).map(Cow::from)
                }
                _ => None,
            };
        }
        self.wanted(vector_at(row, &self.field))
    }

    /// A search graph's vector: one of its kind and size.
    fn wanted<'a>(&self, found: Option<(Element, Cow<'a, [u8]>)>) -> Option<Cow<'a, [u8]>> {
        let (kind, v) = found?;
        (kind == Element::of(self.metric) && v.len() == self.width()).then_some(v)
    }

    /// What [`entries_of`] has for the document `doc` of `row`.
    pub(crate) fn graph_entry(&self, doc: &Document, row: i64) -> Option<(i64, u64)> {
        let vector = self.of(doc)?;
        Some((row, hash_of(&self.metric.stored(&vector)?)))
    }

    /// The bytes of its vectors.
    fn width(&self) -> usize {
        self.metric.width(self.dimensions)
    }

    fn check(&self, vector: &[u8]) -> Result<()> {
        if vector.len() == self.width() {
            Ok(())
        } else {
            Err(StorageError::Internal(format!(
                "different vector dimensions {} and {}",
                self.metric.dimensions(vector.len()),
                self.dimensions
            )))
        }
    }

    /// The entry `doc` gives the index, `None` for one with no vector.
    pub(crate) fn entry(&self, doc: &Document, recordid: &RecordId) -> Result<Option<EntryKey>> {
        let Some(vector) = self.of(doc) else {
            return Ok(None);
        };
        self.check(&vector)?;
        let RecordId::Long(row) = recordid else {
            return Err(StorageError::CreateIndexUnsupported(
                "a vector index on a clustered collection is not supported".into(),
            ));
        };
        let mut key = row.to_be_bytes().to_vec();
        key.extend_from_slice(&vector);
        let mut note = ENTRY_MARK.to_vec();
        note.push(self.metric as u8);
        note.extend((self.m as u16).to_le_bytes());
        note.extend((self.ef_construction as u16).to_le_bytes());
        Ok(Some(EntryKey { key, note }))
    }

    /// The row, vector and definition [`Self::entry`] put in `entry`.
    fn read_entry(entry: &EntryKey) -> Option<(i64, &[u8], VectorIndex)> {
        let (row, vector) = entry.key.split_first_chunk::<8>()?;
        let [metric, m0, m1, ef0, ef1] = *entry.note.strip_prefix(ENTRY_MARK)? else {
            return None;
        };
        let metric = Metric::ALL.into_iter().find(|x| *x as u8 == metric)?;
        let index = VectorIndex {
            field: String::new(),
            search: false,
            metric,
            dimensions: metric.dimensions(vector.len()),
            m: usize::from(u16::from_le_bytes([m0, m1])),
            ef_construction: usize::from(u16::from_le_bytes([ef0, ef1])),
        };
        Some((i64::from_be_bytes(*row), vector, index))
    }
}

/// What a stored vector's elements are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Element {
    Float32,
    Int8,
    /// Bits, eight to a byte.
    Bit,
}

impl Element {
    /// What `metric` compares.
    pub fn of(metric: Metric) -> Element {
        match metric {
            Metric::L2 | Metric::InnerProduct | Metric::Cosine => Element::Float32,
            Metric::L2Int8 | Metric::InnerProductInt8 | Metric::CosineInt8 => Element::Int8,
            Metric::Hamming => Element::Bit,
        }
    }

    /// The elements in `width` bytes.
    pub fn count(self, width: usize) -> usize {
        match self {
            Element::Float32 => width / 4,
            Element::Int8 => width,
            Element::Bit => width * 8,
        }
    }
}

/// The elements of a BSON binary vector (subtype 9): its kind and padding
/// bytes, then them. A bit vector's last byte must be whole.
pub fn element_bytes(binary: &[u8]) -> Option<(Element, Cow<'_, [u8]>)> {
    let ([kind, padding], v) = binary.split_first_chunk()?;
    let kind = match kind {
        0x27 if v.len() % 4 == 0 => Element::Float32,
        0x03 => Element::Int8,
        0x10 => Element::Bit,
        _ => return None,
    };
    (*padding == 0).then_some((kind, v.into()))
}

/// The vector an array of numbers is, as `float32`.
fn floats<'a>(
    len: usize,
    mut of: impl Iterator<Item = Option<f64>>,
) -> Option<(Element, Cow<'a, [u8]>)> {
    let mut out = Vec::with_capacity(len * 4);
    of.try_for_each(|x| {
        out.extend_from_slice(&(x? as f32).to_le_bytes());
        Some(())
    })?;
    Some((Element::Float32, out.into()))
}

fn number(v: &Bson) -> Option<f64> {
    match v {
        Bson::Double(x) => Some(*x),
        Bson::Int32(x) => Some(f64::from(*x)),
        Bson::Int64(x) => Some(*x as f64),
        _ => None,
    }
}

/// The vector `row` has at the dotted `path`, through subdocuments: a
/// binary vector, or an array of numbers.
pub fn vector_at<'a>(row: &'a bson::RawDocument, path: &str) -> Option<(Element, Cow<'a, [u8]>)> {
    let mut parts = path.split('.');
    let mut value = row.get(parts.next()?).ok()??;
    for part in parts {
        value = value.as_document()?.get(part).ok()??;
    }
    match value {
        RawBsonRef::Binary(b) if b.subtype == BinarySubtype::Vector => element_bytes(b.bytes),
        RawBsonRef::Array(a) => floats(
            a.as_bytes().len() / 11,
            a.into_iter().map(|v| match v.ok()? {
                RawBsonRef::Double(x) => Some(x),
                RawBsonRef::Int32(x) => Some(f64::from(x)),
                RawBsonRef::Int64(x) => Some(x as f64),
                _ => None,
            }),
        ),
        _ => None,
    }
}

pub(crate) fn is_vector_entry(entry: &EntryKey) -> bool {
    entry.note.starts_with(ENTRY_MARK)
}

/// How `CREATE INDEX` builds a vector index on this thread
/// ([`with_vector_build`]).
pub struct VectorBuild {
    /// The memory the graph may take before it goes on in a file
    /// (`maintenance_work_mem`).
    pub memory: usize,
    /// Threads that build it.
    pub threads: usize,
    /// Called when the graph has outgrown `memory`, with the rows it holds.
    pub outgrown: Box<dyn Fn(u64)>,
    /// Called now and then with the rows read; `false` stops the build.
    pub go_on: Box<dyn Fn(u64) -> bool>,
}

thread_local! {
    static BUILD: RefCell<Option<VectorBuild>> = const { RefCell::new(None) };
}

/// Run `f`, in which a vector index is built as `how` says.
pub fn with_vector_build<T>(how: VectorBuild, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<VectorBuild>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BUILD.with(|b| *b.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(BUILD.with(|b| b.replace(Some(how))));
    f()
}

/// How long a vacuum waits in all for the snapshots that may see what it
/// removes.
const SNAPSHOT_WAIT: Duration = Duration::from_millis(500);

/// The memory of a build nobody configured (`maintenance_work_mem`'s
/// default).
const BUILD_MEMORY: usize = 64 << 20;

/// A node a vacuum has read: its id, level and how many rows it has.
type Seen = (NodeId, usize, usize);

/// Entries with a dead row.
type Dead = HashSet<(NodeId, i64)>;

/// An index's shape and entry point: its first row.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Meta {
    entry: Option<Entry>,
    /// Some node may stand for no row: a vacuum has begun, and not ended.
    dying: bool,
    /// The nodes the last vacuum left, and the next ids at that time. No later
    /// node has an id below them.
    nodes: u64,
    next: [NodeId; 2],
}

impl Default for Meta {
    fn default() -> Meta {
        Meta {
            entry: None,
            dying: false,
            nodes: 0,
            next: [0, BASE],
        }
    }
}

impl Meta {
    /// The first byte, by [`Meta::dying`].
    const VERSIONS: [u8; 2] = [3, 2];

    fn bytes(&self) -> Vec<u8> {
        let mut out = vec![Self::VERSIONS[usize::from(self.dying)]];
        out.extend(self.nodes.to_le_bytes());
        self.next.iter().for_each(|id| push_id(&mut out, *id));
        if let Some(e) = self.entry {
            out.push(e.level as u8);
            push_id(&mut out, e.node);
        }
        out
    }

    fn read(bytes: &[u8]) -> Result<Meta> {
        let wrong = || damaged("its first row is not one");
        let (version, rest) = bytes.split_first().ok_or_else(wrong)?;
        let dying = match Self::VERSIONS.iter().position(|v| v == version) {
            Some(at) => at == 1,
            None => return Err(wrong()),
        };
        let (nodes, rest) = rest.split_first_chunk().ok_or_else(wrong)?;
        let (next, entry) = rest.split_at_checked(2 * ID).ok_or_else(wrong)?;
        let entry = match entry {
            [] => None,
            [level, id @ ..] if id.len() == ID => Some(Entry {
                node: read_id(id),
                level: usize::from(*level),
            }),
            _ => return Err(wrong()),
        };
        Ok(Meta {
            entry,
            dying,
            nodes: u64::from_le_bytes(*nodes),
            next: [read_id(&next[..ID]), read_id(&next[ID..])],
        })
    }
}

fn damaged(what: &str) -> StorageError {
    StorageError::Internal(format!("a vector index is damaged: {what}"))
}

fn push_id(out: &mut Vec<u8>, id: NodeId) {
    out.extend_from_slice(&id.to_be_bytes()[8 - ID..]);
}

fn read_id(b: &[u8]) -> NodeId {
    b.iter().fold(0, |n, b| n << 8 | NodeId::from(*b))
}

fn node_key(id: NodeId) -> [u8; 1 + ID] {
    let b = id.to_be_bytes();
    [NODE, b[3], b[4], b[5], b[6], b[7]]
}

fn list_key(id: NodeId, layer: usize) -> [u8; 2 + ID] {
    let b = id.to_be_bytes();
    [LIST, b[3], b[4], b[5], b[6], b[7], layer as u8]
}

fn node_value(level: usize, rows: &[i64], vector: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + rows.len() * 8 + vector.len());
    out.push(level as u8);
    out.push(rows.len() as u8);
    for r in rows {
        out.extend_from_slice(&r.to_le_bytes());
    }
    out.extend_from_slice(vector);
    out
}

fn list_value(list: &[NodeId]) -> Vec<u8> {
    let mut out = Vec::with_capacity(list.len() * ID);
    for id in list {
        push_id(&mut out, *id);
    }
    out
}

/// A node as its row holds it.
struct NodeRow<'a> {
    level: usize,
    rows: &'a [u8],
    vector: &'a [u8],
}

impl<'a> NodeRow<'a> {
    fn read(value: &'a [u8]) -> Option<NodeRow<'a>> {
        let (head, rest) = value.split_first_chunk::<2>()?;
        let (rows, vector) = rest.split_at_checked(usize::from(head[1]) * 8)?;
        Some(NodeRow {
            level: usize::from(head[0]),
            rows,
            vector,
        })
    }

    fn row_ids(&self) -> Vec<i64> {
        let (ids, _) = self.rows.as_chunks::<8>();
        ids.iter().map(|b| i64::from_le_bytes(*b)).collect()
    }
}

/// Position `cur` on `key`; whether the table has it.
fn find(cur: &Cursor, key: &[u8]) -> Result<bool> {
    cur.set_key_u(key);
    match cur.search() {
        Ok(()) => Ok(true),
        Err(e) if e.is_not_found() => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn put(cur: &Cursor, key: &[u8], value: &[u8]) -> Result<()> {
    cur.set_key_u(key);
    cur.set_value_u(value);
    Ok(cur.insert()?)
}

/// An index's table, open on a session: the graph as its transaction sees
/// it. Nodes and lists have a cursor each, which stays near what it read
/// last.
struct Table {
    nodes: Cursor,
    lists: Cursor,
    width: usize,
}

impl Table {
    fn open(session: &Session, ident: &str, width: usize) -> Result<Table> {
        let uri = mdb_catalog::table_uri(ident);
        let open = || match session.open_cursor(&uri, None) {
            Ok(c) => Ok(c),
            Err(e) if e.is_missing_table() => Err(index_gone()),
            Err(e) => Err(StorageError::from(e)),
        };
        Ok(Table {
            nodes: open()?,
            lists: open()?,
            width,
        })
    }

    /// The index's first row. A table just made has none, and nothing else.
    fn meta(&self) -> Result<Meta> {
        if find(&self.nodes, &[META])? {
            return self.nodes.with_value_u(Meta::read)?;
        }
        self.nodes.reset()?;
        if self.nodes.next()? {
            return Err(damaged("it has no first row"));
        }
        Ok(Meta::default())
    }

    /// `most` is what [`layer_m`] says of the layer.
    fn put_list(
        &self,
        change: &Change,
        (id, layer): (NodeId, usize),
        list: &[NodeId],
        most: usize,
    ) -> Result<()> {
        change.list(id, layer, Some(list), most);
        put(&self.lists, &list_key(id, layer), &list_value(list))
    }

    fn remove_list(&self, change: &Change, id: NodeId, layer: usize) -> Result<()> {
        change.list(id, layer, None, 0);
        if find(&self.lists, &list_key(id, layer))? {
            self.lists.remove()?;
        }
        Ok(())
    }

    fn enter(&self, entry: Option<Entry>) -> Result<()> {
        let meta = Meta {
            entry,
            ..self.meta()?
        };
        self.put_meta(&meta)
    }

    fn put_meta(&self, meta: &Meta) -> Result<()> {
        put(&self.nodes, &[META], &meta.bytes())
    }

    /// The next id of each kind.
    fn next_ids(&self) -> Result<[NodeId; 2]> {
        let [upper, base] = self.meta()?.next;
        Ok([
            self.last_id(0)?.map_or(upper, |id| upper.max(id + 1)),
            self.last_id(BASE)?.map_or(base, |id| base.max(id + 1)),
        ])
    }

    fn list(&self, id: NodeId, layer: usize) -> Result<Vec<NodeId>> {
        let mut out = Vec::new();
        self.read_list(id, layer, &mut out)?;
        Ok(out)
    }

    fn read_list(&self, id: NodeId, layer: usize, out: &mut Vec<NodeId>) -> Result<()> {
        if find(&self.lists, &list_key(id, layer))? {
            self.lists
                .with_value_u(|v| out.extend(v.as_chunks::<ID>().0.iter().map(|b| read_id(b))))?;
        }
        Ok(())
    }

    /// A node, `None` for one there is not.
    fn node(&self, id: NodeId) -> Result<Option<NodeCopy>> {
        if !find(&self.nodes, &node_key(id))? {
            return Ok(None);
        }
        self.nodes
            .with_value_u(|v| NodeCopy::read(id, v))?
            .map(Some)
    }

    /// Call `visit` with each of `nodes` at the positions `at` that there is.
    fn read_nodes(
        &self,
        nodes: &[NodeId],
        at: &mut [usize],
        mut visit: impl FnMut(usize, NodeRow<'_>),
    ) -> Result<()> {
        // In key order: a node on the page of the one before it is found
        // there.
        at.sort_unstable_by_key(|i| nodes[*i]);
        for i in at {
            if !find(&self.nodes, &node_key(nodes[*i]))? {
                continue;
            }
            let seen = self.nodes.with_value_u(|v| {
                let n = NodeRow::read(v).filter(|n| n.vector.len() == self.width)?;
                visit(*i, n);
                Some(())
            })?;
            seen.ok_or_else(|| damaged("a node has another width"))?;
        }
        Ok(())
    }

    /// The rows a node stands for, none for one there is not.
    fn rows(&self, id: NodeId) -> Result<Vec<i64>> {
        if !find(&self.nodes, &node_key(id))? {
            return Ok(Vec::new());
        }
        self.nodes
            .with_value_u(|v| NodeRow::read(v).map(|n| n.row_ids()))?
            .ok_or_else(|| damaged("a node is too short"))
    }

    /// The last id a table holds of the nodes with ids below `end`, and of
    /// `kind` (0 or [`BASE`]).
    fn last_id(&self, kind: NodeId) -> Result<Option<NodeId>> {
        let end = if kind == BASE {
            vec![LIST]
        } else {
            node_key(BASE).to_vec()
        };
        self.nodes.set_key_u(&end);
        let more = match self.nodes.search_near() {
            Ok(cmp) if cmp < 0 => true,
            Ok(_) => self.nodes.prev()?,
            Err(e) if e.is_not_found() => false,
            Err(e) => return Err(e.into()),
        };
        if !more {
            return Ok(None);
        }
        let id = self.nodes.with_key_u(|k| match k {
            [NODE, id @ ..] => Some(read_id(id)),
            _ => None,
        })?;
        Ok(id.filter(|id| id & BASE == kind))
    }
}

impl Graph for Table {
    type Error = StorageError;

    fn neighbors(&mut self, node: NodeId, layer: usize, out: &mut Vec<NodeId>) -> Result<()> {
        self.read_list(node, layer, out)
    }

    fn elements(
        &mut self,
        nodes: &[NodeId],
        mut visit: impl FnMut(usize, Neighbour<'_>),
    ) -> Result<()> {
        let mut all: Vec<usize> = (0..nodes.len()).collect();
        self.read_nodes(nodes, &mut all, |i, n| {
            visit(
                i,
                Neighbour {
                    level: n.level,
                    live: !n.rows.is_empty(),
                    vector: n.vector,
                },
            );
        })
    }
}

/// A graph as a search reads it: what is kept of it, and its table for the
/// rest, which it then keeps.
struct Walk<'a> {
    table: &'a Table,
    m: usize,
    kept: &'a Kept,
    nodes: &'a Nodes,
    /// [`Kept::since`], from before the table's snapshot.
    since: Option<u64>,
    /// Whether a node stands for any row is asked: for a write, which links
    /// to none that does not, while there may be one ([`Meta::dying`]).
    live: bool,
    found: Vec<(usize, &'a [u8])>,
    missing: Vec<usize>,
}

impl<'a> Walk<'a> {
    fn new(table: &'a Table, m: usize, (kept, nodes): (&'a Kept, &'a Nodes)) -> Walk<'a> {
        Walk {
            table,
            m,
            kept,
            nodes,
            since: None,
            live: false,
            found: Vec::new(),
            missing: Vec::new(),
        }
    }

    /// The rows a node stands for, none for one there is not.
    fn rows(&self, id: NodeId, out: &mut Vec<i64>) -> Result<()> {
        out.clear();
        if !self.nodes.rows(id, out) {
            out.extend(self.table.rows(id)?);
            if let Some(since) = self.since {
                self.kept.keep_rows(self.nodes, since, id, out);
            }
        }
        Ok(())
    }
}

impl Graph for Walk<'_> {
    type Error = StorageError;

    fn neighbors(&mut self, node: NodeId, layer: usize, out: &mut Vec<NodeId>) -> Result<()> {
        if self.nodes.list(node, layer, out) {
            return Ok(());
        }
        let from = out.len();
        self.table.read_list(node, layer, out)?;
        if let Some(since) = self.since {
            let (at, room) = ((node, layer), layer_m(self.m, layer));
            self.kept
                .keep_list(self.nodes, since, at, &out[from..], room);
        }
        Ok(())
    }

    fn elements(
        &mut self,
        nodes: &[NodeId],
        mut visit: impl FnMut(usize, Neighbour<'_>),
    ) -> Result<()> {
        self.found.clear();
        self.missing.clear();
        let (found, missing) = (&mut self.found, &mut self.missing);
        self.nodes.each_node(nodes, |i, node| match node {
            Some(node) => found.push((i, node)),
            None => missing.push(i),
        });
        let found = std::mem::take(found);
        let mut rows = Vec::new();
        for (i, node) in &found {
            let [level, vector @ ..] = node else { continue };
            // A search asks whether it stands for a row still of those it
            // ends with.
            if self.live {
                self.rows(nodes[*i], &mut rows)?;
            }
            let node = Neighbour {
                level: usize::from(*level),
                live: !self.live || !rows.is_empty(),
                vector,
            };
            visit(*i, node);
        }
        self.found = found;
        if self.missing.is_empty() {
            return Ok(());
        }
        self.table.read_nodes(nodes, &mut self.missing, |i, n| {
            self.nodes.keep_node(nodes[i], n.level, n.vector);
            visit(
                i,
                Neighbour {
                    level: n.level,
                    live: !self.live || !n.rows.is_empty(),
                    vector: n.vector,
                },
            );
        })
    }
}

/// Run `f` in a transaction of `session`'s, which only reads.
fn reading<T>(session: &Session, f: impl FnOnce() -> Result<T>) -> Result<T> {
    session.begin_transaction(None)?;
    let out = f();
    let ended = session.rollback_transaction(None);
    let out = out?;
    ended?;
    Ok(out)
}

/// Run `f` in a transaction of `session`'s and commit it, unsynced: the
/// statement's own commit syncs the log up to itself, this included. Run
/// again when WiredTiger rolls it back.
fn writing<T>(session: &Session, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut tries = 0;
    loop {
        session.begin_transaction(None)?;
        let out = match f() {
            Ok(out) => session
                .commit_transaction(Some("sync=off"))
                .map(|()| out)
                .map_err(StorageError::from),
            Err(e) => {
                session.rollback_transaction(None)?;
                Err(e)
            }
        };
        match out {
            Err(StorageError::WriteConflict) if tries < 1000 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_micros(50 * tries.min(100)));
            }
            out => return out,
        }
    }
}

/// The definitions kept by [`Storage::named_vector_index`], at most.
const VECTOR_NAMES_MAX: usize = 1024;

/// By database, collection and name, the catalog generation a definition was
/// read in, and it.
pub(crate) type VectorNames = Mutex<HashMap<String, (u64, Arc<NamedIndex>)>>;

/// What a search asks of the catalog.
#[derive(Debug, PartialEq)]
pub(crate) struct NamedIndex {
    index: VectorIndex,
    /// Of the index's table.
    ident: String,
    /// Where the collection's rows are ([`placement_ident`]).
    rows: (String, bool),
}

/// The definition and table of the vector index `name`, from its own rows of
/// the catalog as `session` sees them: a search reads no other index's.
/// `None` when that takes more, or there is none.
fn named_index(
    session: &Session,
    db: &str,
    coll: &str,
    name: &str,
) -> Result<Option<(VectorIndex, String)>> {
    let cur = session.open_cursor(IDX_TABLE, None)?;
    cur.set_key_sss(db, coll, name);
    match cur.search() {
        Ok(()) => {}
        Err(e) if e.is_not_found() => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let value = cur.get_value_u()?;
    let Ok(row) = bson::RawDocument::from_bytes(&value) else {
        return Ok(None);
    };
    let part = |of: &bson::RawDocument, name| of.get_document(name).ok().map(ToOwned::to_owned);
    let (Some(key), Some(options)) = (part(row, "key"), part(row, "options")) else {
        return Ok(None);
    };
    let (Ok(key), Some(option)) = (Document::try_from(&*key), part(&options, VECTOR_OPT)) else {
        return Ok(None);
    };
    let ready = options.get(INDEX_READY_OPT).ok().flatten() != Some(RawBsonRef::Boolean(false));
    let Ok(option) = Document::try_from(&*option) else {
        return Ok(None);
    };
    let index = VectorIndex::parse(&key, &bson::doc! {VECTOR_OPT: option});
    let (true, Some(index)) = (ready, index) else {
        return Ok(None);
    };
    Ok(index_ident(session, db, coll, name)?.map(|ident| (index, ident)))
}

/// Forget what every store of this process keeps of its vector indexes, for
/// a process that has run out of memory.
pub fn give_back() {
    crate::graph_cache::give_back();
}

fn hold<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

/// What is kept in memory about an index while the server runs. None of it
/// is needed to open one.
pub(crate) struct State {
    kept: Arc<Kept>,
    /// `HNSW_UPDATE_LOCK`: shared by inserts, taken alone by one that may
    /// raise the entry point, and by VACUUM to wait for those under way.
    update: RwLock<()>,
    /// Held while the table is written, by its next ids: upper, base.
    link: Mutex<Option<[NodeId; 2]>>,
    entries: Mutex<Entries>,
    vacuum: Mutex<()>,
    /// What writes give the graph while it is built.
    side: Mutex<Option<Side>>,
    /// The graph does not hold every row yet.
    unfinished: AtomicBool,
    /// The state of the table this one replaces, whose entries running
    /// transactions may have made.
    before: Mutex<Option<Arc<State>>>,
    /// The graph being built is no longer wanted.
    gone: Arc<AtomicBool>,
}

impl State {
    fn new(budget: &Arc<Budget>) -> State {
        State {
            kept: Kept::new(budget, BASE),
            update: RwLock::default(),
            link: Mutex::default(),
            entries: Mutex::default(),
            vacuum: Mutex::default(),
            side: Mutex::default(),
            unfinished: AtomicBool::default(),
            before: Mutex::default(),
            gone: Arc::default(),
        }
    }
}

/// Entries for a graph that is still being built over an older snapshot.
#[derive(Default)]
struct Side {
    /// The vectors that transactions still running have written, by row and
    /// hash, and by how many writes.
    open: HashMap<(i64, u64), (u32, Vec<u8>)>,
    /// Rows whose write has committed: the document has the vector.
    done: HashSet<i64>,
}

impl Side {
    fn enter(&mut self, row: i64, hash: u64, vector: &[u8]) {
        let entry = self.open.entry((row, hash));
        entry.or_insert_with(|| (0, vector.to_vec())).0 += 1;
    }

    fn settle(&mut self, row: i64, hash: u64, committed: bool) {
        // One noted before this began has nothing here.
        if let Some(e) = self.open.get_mut(&(row, hash)) {
            e.0 -= 1;
            if e.0 == 0 {
                self.open.remove(&(row, hash));
            }
            if committed {
                self.done.insert(row);
            }
        }
    }
}

/// Entries whose rows' fate a reader of the table cannot tell.
#[derive(Default)]
struct Entries {
    /// By row, the vectors that transactions still running have entered for
    /// it.
    pending: HashMap<i64, Vec<Held>>,
    /// Entries a transaction that rolled back made, for it to find when it
    /// is run again (a retried statement, a transaction moved onto a newer
    /// snapshot). They are dead like any other, and forgotten rather than
    /// kept past [`Entries::KEPT`].
    left: HashMap<i64, u64>,
    /// While a vacuum removes dead entries, the rows entered since it began.
    watched: Option<HashSet<i64>>,
}

/// One vector that running transactions have entered for a row.
struct Held {
    hash: u64,
    /// By how many writes.
    by: u32,
    /// Whether the entry is in the table for certain.
    written: bool,
}

impl Entries {
    const KEPT: usize = 100_000;

    /// Hold an entry for a transaction; whether the table has it already.
    fn enter(&mut self, row: i64, hash: u64) -> bool {
        let left = self.left.remove(&row) == Some(hash);
        if let Some(w) = &mut self.watched {
            w.insert(row);
        }
        let held = self.pending.entry(row).or_default();
        match held.iter_mut().find(|h| h.hash == hash) {
            Some(h) => {
                h.by += 1;
                h.written |= left;
                h.written
            }
            None => {
                held.push(Held {
                    hash,
                    by: 1,
                    written: left,
                });
                left
            }
        }
    }

    /// The entry is in the table.
    fn wrote(&mut self, row: i64, hash: u64) {
        for h in self.pending.entry(row).or_default() {
            h.written |= h.hash == hash;
        }
    }

    /// A transaction that held an entry has ended.
    fn settle(&mut self, row: i64, hash: u64, committed: bool) {
        let mut written = false;
        if let Some(held) = self.pending.get_mut(&row) {
            if let Some(h) = held.iter_mut().find(|h| h.hash == hash) {
                h.by -= 1;
                written = h.written;
            }
            held.retain(|h| h.by > 0);
            if held.is_empty() {
                self.pending.remove(&row);
            }
        }
        if !committed && written && self.left.len() < Self::KEPT {
            self.left.insert(row, hash);
        }
    }

    /// Whether a transaction has entered `row` since the vacuum looked, or
    /// may still commit it.
    fn wanted(&self, row: i64) -> bool {
        self.pending.contains_key(&row) || self.watched.as_ref().is_some_and(|w| w.contains(&row))
    }
}

/// Every entry of the vector index `name`, as `session` sees it: a row and
/// what [`hash_of`] says of its vector as stored. None for one without a
/// table of its own.
pub(crate) fn entries_of(
    session: &Session,
    (db, coll, name): (&str, &str, &str),
    index: &VectorIndex,
) -> Result<HashSet<(i64, u64)>> {
    let mut out = HashSet::new();
    let Some(ident) = index_ident(session, db, coll, name)? else {
        return Ok(out);
    };
    let table = Table::open(session, &ident, index.width())?;
    let mut at = None;
    loop {
        let nodes = read_nodes(&table, at, VACUUM_BATCH)?;
        let Some(last) = nodes.last() else {
            return Ok(out);
        };
        at = Some(last.id);
        for n in nodes {
            let hash = hash_of(&n.vector);
            out.extend(n.rows.iter().map(|row| (*row, hash)));
        }
    }
}

fn hash_of(vector: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut h = std::hash::DefaultHasher::new();
    h.write(vector);
    h.finish()
}

/// The snapshots open in a store, by when each was taken.
#[derive(Default)]
pub(crate) struct Snapshots {
    next: AtomicU64,
    open: Mutex<BTreeMap<u64, ()>>,
}

/// One open snapshot, until it is dropped.
pub(crate) struct SnapshotHold {
    of: Arc<Snapshots>,
    at: u64,
}

impl Drop for SnapshotHold {
    fn drop(&mut self) {
        hold(&self.of.open).remove(&self.at);
    }
}

impl Snapshots {
    /// Note a snapshot, before it is taken.
    pub(crate) fn note(self: &Arc<Self>) -> SnapshotHold {
        let mut open = hold(&self.open);
        let at = self.next.fetch_add(1, Ordering::Relaxed);
        open.insert(at, ());
        drop(open);
        SnapshotHold {
            of: Arc::clone(self),
            at,
        }
    }

    /// Now: a snapshot noted later sees what has been committed.
    fn now(&self) -> u64 {
        let _open = hold(&self.open);
        self.next.load(Ordering::Relaxed)
    }

    /// Whether a snapshot other than `own` was taken before `then` and is
    /// still open.
    fn older_open(&self, then: u64, own: Option<u64>) -> bool {
        hold(&self.open)
            .range(..then)
            .any(|(at, _)| Some(*at) != own)
    }
}

impl SnapshotHold {
    pub(crate) fn at(&self) -> u64 {
        self.at
    }
}

/// A random number in (0, 1].
fn unit() -> f64 {
    thread_local! {
        static STATE: std::cell::Cell<u64> = std::cell::Cell::new(
            std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), 0u8) | 1,
        );
    }
    STATE.with(|s| {
        let mut x = s.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.set(x);
        ((x >> 11) + 1) as f64 / (1u64 << 53) as f64
    })
}

/// An index being written to: its definition, table and [`State`].
struct Target<'a> {
    index: &'a VectorIndex,
    params: Params,
    ident: &'a str,
    state: &'a State,
}

impl Target<'_> {
    fn open(&self, session: &Session) -> Result<Table> {
        Table::open(session, self.ident, self.index.width())
    }

    /// Give a new node its id, which no other node has had in this process.
    fn new_id(&self, table: &Table, ids: &mut Option<[NodeId; 2]>, level: usize) -> Result<NodeId> {
        let next = match ids {
            Some(next) => next,
            None => ids.insert(table.next_ids()?),
        };
        let kind = usize::from(level == 0);
        let id = next[kind];
        if id >= BASE << kind {
            return Err(StorageError::Internal(
                "a vector index has no more node ids: rebuild it".into(),
            ));
        }
        next[kind] += 1;
        Ok(id)
    }

    /// `HnswInsertTupleOnDisk`: enter `row` under `vector` (as the index
    /// stores it).
    fn insert(
        &self,
        session: &Session,
        table: &mut Table,
        row: i64,
        vector: &[u8],
        scratch: &mut Scratch,
    ) -> Result<()> {
        let level = level_of(unit(), self.params.m);
        let shared = self.state.update.read().unwrap_or_else(|e| e.into_inner());
        let meta = reading(session, || table.meta())?;
        if meta.entry.is_some_and(|e| level <= e.level) {
            return self.insert_from(session, table, meta, (row, vector, level), scratch);
        }
        drop(shared);
        let _alone = self.state.update.write().unwrap_or_else(|e| e.into_inner());
        let meta = reading(session, || table.meta())?;
        self.insert_from(session, table, meta, (row, vector, level), scratch)
    }

    fn insert_from(
        &self,
        session: &Session,
        table: &mut Table,
        Meta { entry, dying, .. }: Meta,
        (row, vector, level): (i64, &[u8], usize),
        scratch: &mut Scratch,
    ) -> Result<()> {
        // No node has this id, which only stands for the new one.
        const NEW: NodeId = NodeId::MAX;
        let to = (NEW, vector, level);
        let since = self.state.kept.since();
        let placed = reading(session, || {
            let nodes = self.state.kept.nodes();
            let mut walked = Walk::new(table, self.params.m, (&self.state.kept, &nodes));
            (walked.since, walked.live) = (Some(since), dying);
            place(&mut walked, &self.params, entry, to, false, scratch)
        })?;
        let mut ids = hold(&self.state.link);
        let change = self.state.kept.change();
        let before = *ids;
        // As it is now: what a search goes on with is not kept up to date.
        let nodes = self.state.kept.nodes();
        writing(session, || {
            *ids = before;
            change.start();
            for id in &placed.duplicates {
                let Some(NodeCopy {
                    level,
                    mut rows,
                    vector: held,
                    ..
                }) = table.node(*id)?
                else {
                    continue;
                };
                if held != vector {
                    continue;
                }
                if rows.contains(&row) {
                    return Ok(());
                }
                // None is a node on its way out, and ten is a full one.
                if (1..ELEMENT_ROWS).contains(&rows.len()) {
                    rows.push(row);
                    change.rows(*id, &rows);
                    return put(
                        &table.nodes,
                        &node_key(*id),
                        &node_value(level, &rows, vector),
                    );
                }
            }
            // Read before the node is there: a table no build wrote (one of
            // [`Storage::start_new_table`]) has no first row until now.
            let raised = match entry.is_none_or(|e| level > e.level) {
                true => Some(table.meta()?),
                false => None,
            };
            let id = self.new_id(table, &mut ids, level)?;
            put(
                &table.nodes,
                &node_key(id),
                &node_value(level, &[row], vector),
            )?;
            change.node(id, level, vector);
            change.rows(id, &[row]);
            for (layer, list) in placed.neighbors.iter().enumerate() {
                table.put_list(&change, (id, layer), list, layer_m(self.params.m, layer))?;
            }
            let mut walked = Walk::new(table, self.params.m, (&self.state.kept, &nodes));
            walked.live = dying;
            self.write_links(&mut walked, &change, &placed.links, (id, vector))?;
            if let Some(meta) = raised {
                let entry = Some(Entry { node: id, level });
                table.put_meta(&Meta { entry, ..meta })?;
            }
            Ok(())
        })?;
        // An id is not given out again though the write that took it failed:
        // it may have been read.
        change.committed();
        Ok(())
    }

    /// Write what `new`'s neighbours take of it. One whose list is no longer
    /// what was read is asked again. What is kept is what the table has: only
    /// the holder of the link lock writes either.
    fn write_links(
        &self,
        walked: &mut Walk,
        change: &Change,
        links: &[secantus_vector::hnsw::Link],
        new: (NodeId, &[u8]),
    ) -> Result<()> {
        let mut now = Vec::new();
        for l in links {
            now.clear();
            walked.neighbors(l.node, l.layer, &mut now)?;
            let list = if now == l.was {
                l.list
                    .iter()
                    .map(|n| if *n == NodeId::MAX { new.0 } else { *n })
                    .collect()
            } else {
                match link(walked, &self.params, l.node, l.layer, new)? {
                    Some(again) => again.list,
                    None => continue,
                }
            };
            let most = layer_m(self.params.m, l.layer);
            let at = (l.node, l.layer);
            walked.table.put_list(change, at, &list, most)?;
        }
        Ok(())
    }
}

/// What a [`Storage::vacuum_vector_index`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VectorVacuum {
    /// Entries of dead rows it removed.
    pub removed: u64,
    /// Entries of dead rows an open snapshot may still want.
    pub dead_kept: u64,
    /// Entries left, those included.
    pub entries: u64,
    /// Nodes left.
    pub nodes: u64,
    /// Nodes it removed.
    pub nodes_removed: u64,
}

/// What was found by reading a vector index's table ([`Storage::check_vector_index`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VectorCheck {
    pub nodes: u64,
    pub entries: u64,
    /// Rows with a vector the index should hold and does not.
    pub missing: Vec<i64>,
    /// What is wrong with the graph itself, or with what is kept of it.
    pub faults: Vec<String>,
    /// Neighbour lists kept in memory.
    pub kept: u64,
}

/// Rows a vacuum looks at in one go.
const VACUUM_BATCH: usize = 256;

/// A node a vacuum repairs: its newest row, its id, its level.
type ToRepair = (i64, (u8, u32), u8);

impl Storage {
    fn vector_state(&self, ident: &str) -> Arc<State> {
        let mut states = hold(&self.vector_states);
        if let Some(s) = states.get(ident) {
            return Arc::clone(s);
        }
        let new = || Arc::new(State::new(&self.graph_budget));
        Arc::clone(states.entry(ident.to_string()).or_insert_with(new))
    }

    /// Forget a dropped table's state.
    pub(crate) fn forget_vector_state(&self, ident: &str) {
        hold(&self.vector_states).remove(ident);
    }

    /// The vector index `name` and its table's ident, as `session` sees the
    /// catalog.
    fn vector_index_of(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
        name: &str,
    ) -> Result<(IndexDesc, VectorIndex, String)> {
        let found = self
            .index_descs(session, db, coll)?
            .into_iter()
            .find(|d| d.name == name)
            .and_then(|d| d.vector.clone().map(|v| (d, v)));
        let (Some((desc, index)), Some(ident)) = (found, index_ident(session, db, coll, name)?)
        else {
            return Err(index_gone());
        };
        Ok((desc, index, ident))
    }

    /// The definition and table of the vector index `name`, as `session` sees
    /// them. Kept while no catalog change is made or under way anywhere, and
    /// only where the session sees what every other does: `gen` is what
    /// [`Storage::planner_shared_gen`] said before its snapshot was taken.
    fn named_vector_index(
        &self,
        session: &Session,
        gen: Option<u64>,
        (db, coll, name): (&str, &str, &str),
    ) -> Result<Arc<NamedIndex>> {
        let read = || -> Result<NamedIndex> {
            let (index, ident) = match named_index(session, db, coll, name)? {
                Some(found) => found,
                None => {
                    let (_, index, ident) = self.vector_index_of(session, db, coll, name)?;
                    (index, ident)
                }
            };
            Ok(NamedIndex {
                index,
                ident,
                rows: placement_ident(session, db, coll)?.ok_or_else(no_collection_table)?,
            })
        };
        let Some(gen) = gen else {
            return read().map(Arc::new);
        };
        let key = format!("{db}\0{coll}\0{name}");
        if let Some((of, found)) = hold(&self.vector_names).get(&key) {
            if *of == gen {
                #[cfg(debug_assertions)]
                if let (Ok(now), true) = (read(), planner_settled() == Some(gen)) {
                    assert_eq!(now, **found, "{key:?} is not as it was kept");
                }
                return Ok(Arc::clone(found));
            }
        }
        let found = Arc::new(read()?);
        if planner_settled() == Some(gen) {
            let mut names = hold(&self.vector_names);
            // Dropped ones are otherwise kept.
            if names.len() >= VECTOR_NAMES_MAX {
                names.clear();
            }
            names.insert(key, (gen, Arc::clone(&found)));
        }
        Ok(found)
    }

    /// Have writes note what they give the graph `ident`, which is about to
    /// be built, in place of the table `from` if it had one.
    pub(crate) fn begin_vector_side(&self, ident: &str, from: Option<&str>) {
        let state = self.vector_state(ident);
        state.unfinished.store(true, Ordering::SeqCst);
        *hold(&state.side) = Some(Side::default());
        *hold(&state.before) = from.map(|f| self.vector_state(f));
    }

    /// Wait for the transactions that wrote to the table `ident` replaces:
    /// a snapshot taken after them has their rows. `false` when `go_on` says
    /// to stop.
    pub(crate) fn wait_for_vector_writers(&self, ident: &str, go_on: &dyn Fn() -> bool) -> bool {
        let before = hold(&self.vector_state(ident).before).clone();
        while before
            .as_ref()
            .is_some_and(|b| !hold(&b.entries).pending.is_empty())
        {
            if !go_on() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// Whether the graph `ident` is not whole yet.
    pub(crate) fn vector_unfinished(&self, ident: &str) -> bool {
        self.vector_state(ident).unfinished.load(Ordering::SeqCst)
    }

    /// What stops the build of the graph `ident`.
    pub(crate) fn vector_build_gone(&self, ident: &str) -> Arc<AtomicBool> {
        Arc::clone(&self.vector_state(ident).gone)
    }

    /// The graph `ident` is built from its snapshot: have writes enter it
    /// from now on, and give it what they noted meanwhile.
    pub(crate) fn drain_vector_side(
        &self,
        ident: &str,
        (db, coll): (&str, &str),
        index: &VectorIndex,
        go_on: &dyn Fn() -> bool,
    ) -> Result<()> {
        let state = self.vector_state(ident);
        let target = Target {
            index,
            params: index.params(),
            ident,
            state: &state,
        };
        let session = self.pooled_session()?;
        let mut table = target.open(&session)?;
        let mut scratch = Scratch::default();
        let side = hold(&state.side).take().unwrap_or_default();
        for ((row, _), (_, vector)) in &side.open {
            target.insert(&session, &mut table, *row, vector, &mut scratch)?;
        }
        let read = self.pooled_session()?;
        let cur = match open_doc_cursor(&read, db, coll, None) {
            Ok(c) => c,
            Err(e) if e.is_missing_table() => return Err(index_gone()),
            Err(e) => return Err(e.into()),
        };
        for row in side.done {
            if !go_on() {
                return Err(StorageError::MaxTimeExpired);
            }
            cur.reset()?;
            cur.set_key_ssq(db, coll, &RecordId::Long(row));
            let blob = match cur.search() {
                Ok(()) => cur.get_value_u()?,
                Err(e) if e.is_not_found() => continue,
                Err(e) => return Err(e.into()),
            };
            let raw = bson::RawDocument::from_bytes(blob.as_slice())
                .map_err(|_| damaged("a row's BSON"))?;
            let found = index.of_raw(raw);
            if let Some(v) = found.as_deref().and_then(|v| index.metric.stored(v)) {
                target.insert(&session, &mut table, row, &v, &mut scratch)?;
            }
        }
        state.unfinished.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Put one row's entry into the vector index `name` ([`VectorIndex::entry`]),
    /// for the transaction `session` is in.
    pub(crate) fn put_vector_entry(
        &self,
        session: &Session,
        (db, coll, name): (&str, &str, &str),
        entry: &EntryKey,
    ) -> Result<()> {
        let Some((row, vector, index)) = VectorIndex::read_entry(entry) else {
            return Err(damaged("an entry is not one"));
        };
        let Some(vector) = index.metric.stored(vector) else {
            return Ok(());
        };
        let Some(ident) = index_ident(session, db, coll, name)? else {
            return Err(index_gone());
        };
        let state = self.vector_state(&ident);
        // The entry is held for the row's transaction before it is written:
        // a vacuum finds it held or does not find it.
        let hash = hash_of(&vector);
        let known = hold(&state.entries).enter(row, hash);
        let held = Arc::clone(&state);
        session.on_transaction_end(Box::new(move |committed| {
            hold(&held.entries).settle(row, hash, committed);
            if let Some(side) = &mut *hold(&held.side) {
                side.settle(row, hash, committed);
            }
        }));
        if let Some(side) = &mut *hold(&state.side) {
            side.enter(row, hash, &vector);
            return Ok(());
        }
        if known {
            return Ok(());
        }
        let target = Target {
            index: &index,
            params: index.params(),
            ident: &ident,
            state: &state,
        };
        thread_local! {
            static SCRATCH: RefCell<Scratch> = RefCell::default();
        }
        let own = self.pooled_session()?;
        let mut table = target.open(&own)?;
        SCRATCH.with(|s| target.insert(&own, &mut table, row, &vector, &mut s.borrow_mut()))?;
        hold(&state.entries).wrote(row, hash);
        Ok(())
    }

    /// Give `each` the rows nearest to `query` (`float32` elements) by the
    /// vector index `name`, nearest first, as this read's snapshot has them,
    /// until it answers `false`: `ef_search` nodes' worth, so fewer than
    /// asked for when many are dead.
    pub fn vector_search(
        &self,
        db: &str,
        coll: &str,
        name: &str,
        query: &[u8],
        ef_search: usize,
        each: &mut dyn FnMut(Cow<'_, [u8]>) -> bool,
    ) -> Result<()> {
        // The snapshot the rows are read in comes before the index's, which
        // then holds an entry for every row it sees.
        let _noted = self.snapshots.note();
        let session = self.op_session()?;
        let own = matches!(session, OpSession::Pooled(..));
        // Loaded before the snapshot of the catalog that is kept under it.
        let gen = self.planner_shared_gen(&session);
        if own {
            session.begin_transaction(None)?;
        }
        let named = self.named_vector_index(&session, gen, (db, coll, name));
        let out = named.and_then(|named| {
            self.vector_search_in(&session, (db, coll, name), &named, query, ef_search, each)
        });
        if own {
            let ended = session.rollback_transaction(None);
            out?;
            ended?;
            return Ok(());
        }
        out
    }

    fn vector_search_in(
        &self,
        session: &Session,
        (db, coll, name): (&str, &str, &str),
        NamedIndex { index, ident, rows }: &NamedIndex,
        query: &[u8],
        ef_search: usize,
        each: &mut dyn FnMut(Cow<'_, [u8]>) -> bool,
    ) -> Result<()> {
        index.check(query)?;
        let state = self.vector_state(ident);
        if state.unfinished.load(Ordering::SeqCst) {
            return Err(StorageError::Internal(format!(
                "the vector index {name:?} is still being built"
            )));
        }
        let params = index.params();
        let query = index.metric.query(query);
        let cur = open_placed_cursor(session, db, coll, rows, None)?;
        let overlay = overlay_for(db, coll);
        let own: HashMap<i64, &Vec<u8>> = overlay
            .iter()
            .flat_map(|o| o.rows.values().flatten())
            .filter_map(|(r, blob)| Some((r.as_long()?, blob)))
            .collect();
        let mut seen = HashSet::new();
        // Give `each` the row, if its entry is this version of it's: when
        // its distance is.
        let mut give = |distance: f32, row: i64| -> Result<bool> {
            let current = |blob: &[u8]| -> Result<bool> {
                let raw =
                    bson::RawDocument::from_bytes(blob).map_err(|_| damaged("a row's BSON"))?;
                Ok(index
                    .of_raw(raw)
                    .filter(|v| v.len() == query.len())
                    .is_some_and(|v| {
                        let Some(v) = index.metric.stored(&v) else {
                            return false;
                        };
                        index.metric.distance(&params.kernels, &query, &v).to_bits()
                            == distance.to_bits()
                    }))
            };
            if let Some(blob) = own.get(&row) {
                return Ok(!(current(blob)? && seen.insert(row)) || each(Cow::Borrowed(blob)));
            }
            cur.reset()?;
            cur.set_key_ssq(db, coll, &RecordId::Long(row));
            match cur.search() {
                Ok(()) => {}
                Err(e) if e.is_not_found() => return Ok(true),
                Err(e) => return Err(e.into()),
            }
            let blob = cur.get_value_u()?;
            if let Some(o) = &overlay {
                if o.rows.contains_key(&id_key_of_blob(&blob)?) {
                    return Ok(true);
                }
            }
            Ok(!(current(&blob)? && seen.insert(row)) || each(Cow::Owned(blob)))
        };
        thread_local! {
            static SCRATCH: RefCell<Scratch> = RefCell::default();
        }
        // The nodes in order. What is kept of the graph is no older than the
        // rows' snapshot, and its table's own snapshot is newer than both.
        let walk = self.pooled_session()?;
        let table = Table::open(&walk, ident, index.width())?;
        let since = state.kept.since();
        reading(&walk, || {
            let Some(entry) = table.meta()?.entry else {
                return Ok(());
            };
            let nodes = state.kept.nodes();
            let mut walked = Walk::new(&table, index.m, (&state.kept, &nodes));
            walked.since = Some(since);
            let nearest = SCRATCH.with(|s| {
                let s = &mut s.borrow_mut();
                search(&mut walked, &params, entry, &query, ef_search, s)
            })?;
            let mut rows = Vec::new();
            for c in nearest {
                walked.rows(c.node, &mut rows)?;
                // A node's rows come last first, as pgvector returns them.
                for row in rows.drain(..).rev() {
                    if !give(c.distance, row)? {
                        return Ok(());
                    }
                }
            }
            Ok(())
        })
    }

    /// Build the vector index `index` of `(db, coll)` into the empty table
    /// `ident`, over the rows its table holds ([`crate::latest_rows`]).
    /// Nothing else has the index's table.
    pub(crate) fn build_vector_index(
        &self,
        session: &Session,
        (db, coll): (&str, &str),
        index: &VectorIndex,
        partial: Option<&Document>,
        ident: &str,
    ) -> Result<()> {
        let how = BUILD.with(|b| b.borrow_mut().take());
        let built = self.build_vector_index_as(session, (db, coll), index, partial, ident, &how);
        BUILD.with(|b| *b.borrow_mut() = how);
        built
    }

    fn build_vector_index_as(
        &self,
        session: &Session,
        (db, coll): (&str, &str),
        index: &VectorIndex,
        partial: Option<&Document>,
        ident: &str,
        how: &Option<VectorBuild>,
    ) -> Result<()> {
        let memory = how.as_ref().map_or(BUILD_MEMORY, |h| h.memory);
        let threads = how.as_ref().map_or(1, |h| h.threads.max(1));
        let params = index.params();
        let mut scan = BuildScan {
            cur: None,
            latest: None,
            started: false,
            read: 0,
            db,
            coll,
            index,
            partial,
            how: how.as_ref(),
            first: Vec::new(),
        };
        match self.latest_rows_on(session, db, coll)? {
            Some((rows, _)) => scan.latest = Some(rows.into_iter()),
            None => match open_doc_cursor(session, db, coll, None) {
                Ok(c) => scan.cur = Some(c),
                Err(e) if e.is_missing_table() => {}
                Err(e) => return Err(e.into()),
            },
        }
        let mut builder = Builder::new(params, memory);
        loop {
            let rest = build_in_threads(threads, &mut scan, |batch, scratch| {
                batch.take_while(|row, v| {
                    builder
                        .insert(row, v, level_of(unit(), params.m), scratch)
                        .map_err(build_file)
                })
            })?;
            if rest.is_empty() {
                break;
            }
            if let Some(h) = how {
                (h.outgrown)(builder.rows() as u64);
            }
            builder.go_on_in(self.build_file().map_err(build_file)?);
            scan.first = rest;
        }
        self.write_built(&builder, ident, &|| scan.stopped())
    }

    /// Where a graph larger than its memory goes on, beside the store: gone
    /// with its last handle.
    fn build_file(&self) -> std::io::Result<std::fs::File> {
        let dir = self.build_tmp_dir();
        std::fs::create_dir_all(&dir)?;
        tempfile::tempfile_in(dir)
    }

    /// Write a graph built into its empty table, in key order.
    fn write_built(
        &self,
        builder: &Builder,
        ident: &str,
        stopped: &dyn Fn() -> bool,
    ) -> Result<()> {
        let check = |i: usize| match i.is_multiple_of(1024) && stopped() {
            true => Err(StorageError::MaxTimeExpired),
            false => Ok(()),
        };
        let mut next = [0, BASE];
        let mut ids = vec![0; builder.len()];
        let mut order: [Vec<NodeId>; 2] = Default::default();
        for n in builder.near_order(NEAR_GROUP) {
            let kind = usize::from(builder.level(n) > 0) ^ 1;
            ids[n as usize] = next[kind];
            next[kind] += 1;
            order[kind].push(n);
        }
        let node = |n: NodeId| {
            builder
                .built(n)
                .ok_or_else(|| damaged("a node was not built"))
        };
        let session = self.conn.open_session()?;
        let cur = session.open_cursor(
            &mdb_catalog::table_uri(ident),
            Some("bulk=true,skip_sort_check=true"),
        )?;
        let add = |key: &[u8], value: &[u8]| -> Result<()> {
            cur.set_key_u(key);
            cur.set_value_u(value);
            Ok(cur.insert()?)
        };
        let entry = builder.entry().map(|e| Entry {
            node: ids[e.node as usize],
            level: e.level,
        });
        add(
            &[META],
            &Meta {
                entry,
                ..Meta::default()
            }
            .bytes(),
        )?;
        for (i, n) in order.iter().flatten().enumerate() {
            check(i)?;
            let b = node(*n)?;
            let value = node_value(b.level, &b.rows, b.vector);
            add(&node_key(ids[*n as usize]), &value)?;
        }
        for (i, n) in order.iter().flatten().enumerate() {
            check(i)?;
            for (layer, list) in node(*n)?.neighbors.iter().enumerate() {
                let list: Vec<NodeId> = list.iter().map(|o| ids[*o as usize]).collect();
                add(&list_key(ids[*n as usize], layer), &list_value(&list))?;
            }
        }
        // Closing the cursor is what writes the table out.
        cur.close()?;
        Ok(())
    }

    /// Remove the vector index `name`'s dead entries (`hnswbulkdelete`):
    /// take the dead rows off their nodes, give every node that is next to
    /// one with none left new neighbours, then remove those. `go_on` is
    /// asked now and then; `false` stops the vacuum, which leaves the index
    /// whole.
    pub fn vacuum_vector_index(
        &self,
        db: &str,
        coll: &str,
        name: &str,
        go_on: &dyn Fn() -> bool,
    ) -> Result<VectorVacuum> {
        let own = Self::active_handle().and_then(|hp| {
            // SAFETY: see `active_handle`; a shared read.
            unsafe { &*hp }.snapshot.as_ref().map(SnapshotHold::at)
        });
        let (desc, index, ident) = {
            let session = self.op_session()?;
            self.vector_index_of(&session, db, coll, name)?
        };
        let state = self.vector_state(&ident);
        let _one = hold(&state.vacuum);
        let target = Target {
            index: &index,
            params: index.params(),
            ident: &ident,
            state: &state,
        };
        let session = self.pooled_session()?;
        let mut table = target.open(&session)?;
        let mut v = Vacuum {
            store: self,
            ns: (db, coll),
            desc: &desc,
            target,
            session: &session,
            own,
            go_on,
            done: VectorVacuum::default(),
            deleted: HashSet::new(),
            highest: None,
        };
        // Inserts ask from now on whether a node stands for any row. One
        // that did not is waited for before the graph is repaired.
        v.note_dying(&table, true)?;
        hold(&state.entries).watched = Some(HashSet::new());
        let removed = v.remove_rows(&mut table);
        hold(&state.entries).watched = None;
        removed?;
        if v.done.removed == 0 && v.deleted.is_empty() {
            v.note_dying(&table, false)?;
            return Ok(v.done);
        }
        v.repair(&mut table)?;
        v.remove_nodes(&mut table)?;
        Ok(v.done)
    }

    /// About how many nodes the vector index `name` has, from their highest
    /// ids and what the last vacuum counted.
    pub fn vector_index_nodes(&self, db: &str, coll: &str, name: &str) -> Result<u64> {
        let session = self.op_session()?;
        let (_, index, ident) = self.vector_index_of(&session, db, coll, name)?;
        let walk = self.pooled_session()?;
        let table = Table::open(&walk, &ident, index.width())?;
        reading(&walk, || {
            let (meta, next) = (table.meta()?, table.next_ids()?);
            let later = (0..2).map(|kind| next[kind] - meta.next[kind]);
            Ok(meta.nodes + later.sum::<u64>())
        })
    }

    /// Read the whole of a vector index and the rows it is over, and say
    /// where they disagree. For tests: it is as slow as it sounds.
    pub fn check_vector_index(&self, db: &str, coll: &str, name: &str) -> Result<VectorCheck> {
        let session = self.pooled_session()?;
        let (desc, index, ident) = self.vector_index_of(&session, db, coll, name)?;
        let table = Table::open(&session, &ident, index.width())?;
        let kept = &self.vector_state(&ident).kept;
        let (since, nodes) = (kept.since(), kept.nodes());
        reading(&session, || {
            let mut check = VectorCheck::default();
            // What is kept in memory of it and is not what the table has.
            let mut stale = Vec::new();
            let mut entries: HashMap<i64, Vec<u64>> = HashMap::new();
            let mut levels: HashMap<NodeId, usize> = HashMap::new();
            let mut at = None;
            loop {
                let batch = read_nodes(&table, at, VACUUM_BATCH)?;
                let Some(last) = batch.last() else { break };
                at = Some(last.id);
                for n in batch {
                    check.nodes += 1;
                    check.entries += n.rows.len() as u64;
                    levels.insert(n.id, n.level);
                    nodes.each_node(&[n.id], |_, node| {
                        let kept = node.and_then(|k| k.split_first());
                        if kept.is_some_and(|(l, v)| usize::from(*l) != n.level || v != n.vector) {
                            stale.push(format!("another node {} is kept", n.id));
                        }
                    });
                    let mut rows = Vec::new();
                    if nodes.rows(n.id, &mut rows) && rows != n.rows {
                        stale.push(format!("node {} is kept with rows {rows:?}", n.id));
                    }
                    for r in n.rows {
                        entries.entry(r).or_default().push(hash_of(&n.vector));
                    }
                }
            }
            for (id, level) in &levels {
                for layer in 0..=*level {
                    let list = table.list(*id, layer)?;
                    let mut was = Vec::new();
                    if nodes.list(*id, layer, &mut was) {
                        check.kept += 1;
                        if was != list {
                            stale.push(format!("node {id} is kept with {was:?} at {layer}"));
                        }
                    }
                    if list.len() > layer_m(index.m, layer) {
                        check
                            .faults
                            .push(format!("node {id} has {} neighbours", list.len()));
                    }
                    for n in &list {
                        if levels.get(n).is_none_or(|l| *l < layer) || n == id {
                            check
                                .faults
                                .push(format!("node {id} is next to {n} at {layer}"));
                        }
                    }
                }
            }
            match table.meta()?.entry {
                Some(e) if levels.get(&e.node) != Some(&e.level) => {
                    check.faults.push(format!("the entry point is {e:?}"));
                }
                None if !levels.is_empty() => check.faults.push("no entry point".into()),
                _ => {}
            }
            // It is newer than this snapshot once there is a change.
            if since.is_multiple_of(2) && kept.since() == since {
                check.faults.append(&mut stale);
            }
            let cur = open_doc_cursor(&session, db, coll, None)?;
            let mut more = cur.first()?;
            while more {
                let (_, _, row) = cur.get_key_ssq()?;
                let doc = decode_doc(cur.get_value_u()?.as_slice())?;
                let wants = index
                    .of(&doc)
                    .filter(|_| matches!(doc_in_partial_of(&doc, &desc), Ok(true)));
                let wants = wants.as_deref().and_then(|v| index.metric.stored(v));
                if let (Some(v), Some(row)) = (wants, row.as_long()) {
                    let hash = hash_of(&v);
                    if !entries.get(&row).is_some_and(|h| h.contains(&hash)) {
                        check.missing.push(row);
                    }
                }
                more = cur.next()?;
            }
            Ok(check)
        })
    }
}

/// Rows on their way into an index being built: their ids and vectors.
#[derive(Default)]
struct Batch {
    rows: Vec<i64>,
    vectors: Vec<u8>,
    width: usize,
    taken: usize,
}

impl Batch {
    /// Hand each row not taken yet to `f`, until it answers `false` for one,
    /// which stays.
    fn take_while(&mut self, mut f: impl FnMut(i64, &[u8]) -> Result<bool>) -> Result<()> {
        while self.taken < self.rows.len() {
            let at = self.taken * self.width;
            if !f(self.rows[self.taken], &self.vectors[at..at + self.width])? {
                return Ok(());
            }
            self.taken += 1;
        }
        Ok(())
    }

    fn is_done(&self) -> bool {
        self.taken == self.rows.len()
    }
}

const BUILD_BATCH: usize = 64;

fn build_file(e: std::io::Error) -> StorageError {
    StorageError::Internal(format!(
        "could not write an index build's temporary file: {e}"
    ))
}

/// The rows an index is built over, read in batches through the building
/// transaction.
struct BuildScan<'a> {
    cur: Option<DocCursor>,
    /// The rows themselves, where the transaction's snapshot sees others.
    latest: Option<std::vec::IntoIter<ScannedDoc>>,
    started: bool,
    read: u64,
    db: &'a str,
    coll: &'a str,
    index: &'a VectorIndex,
    partial: Option<&'a Document>,
    how: Option<&'a VectorBuild>,
    /// Batches read already, to hand out before the rest.
    first: Vec<Batch>,
}

impl BuildScan<'_> {
    fn stopped(&self) -> bool {
        self.how.is_some_and(|h| !(h.go_on)(self.read)) || deadline::check().is_err()
    }

    /// The next row, `None` after the last.
    fn row(&mut self) -> Result<Option<ScannedDoc>> {
        if let Some(rows) = &mut self.latest {
            return Ok(rows.next());
        }
        let Some(cur) = &self.cur else {
            return Ok(None);
        };
        let more = if self.started {
            cur.next()?
        } else {
            self.started = true;
            cur.first()?
        };
        if !more {
            return Ok(None);
        }
        let (d, c, row) = cur.get_key_ssq()?;
        if d != self.db || c != self.coll {
            return Ok(None);
        }
        Ok(Some((row, cur.get_value_u()?)))
    }

    fn next(&mut self) -> Result<Option<Batch>> {
        if self.stopped() {
            return Err(StorageError::MaxTimeExpired);
        }
        if let Some(b) = self.first.pop() {
            return Ok(Some(b));
        }
        if self.cur.is_none() && self.latest.is_none() {
            return Ok(None);
        }
        let mut batch = Batch {
            width: self.index.width(),
            ..Batch::default()
        };
        while batch.rows.len() < BUILD_BATCH {
            let Some((row, blob)) = self.row()? else {
                (self.cur, self.latest) = (None, None);
                break;
            };
            self.read += 1;
            let Some(row) = row.as_long() else {
                return Err(StorageError::CreateIndexUnsupported(
                    "a vector index on a clustered collection is not supported".into(),
                ));
            };
            let raw = bson::RawDocument::from_bytes(&blob).map_err(|_| damaged("a row's BSON"))?;
            let Some(vector) = self.index.of_raw(raw) else {
                continue;
            };
            if let Some(p) = self.partial {
                if !secantus_core::query::matches_raw(raw, p, &Vars::new(), None)
                    .map_err(query_fault)?
                {
                    continue;
                }
            }
            self.index.check(&vector)?;
            if let Some(v) = self.index.metric.stored(&vector) {
                batch.rows.push(row);
                batch.vectors.extend_from_slice(&v);
            }
        }
        Ok(Some(batch))
    }
}

/// Hand the rows of `scan` to `threads` threads running `work`, until it
/// leaves a batch unfinished: those come back, and the rest stays in `scan`.
fn build_in_threads(
    threads: usize,
    scan: &mut BuildScan<'_>,
    work: impl Fn(&mut Batch, &mut Scratch) -> Result<()> + Sync,
) -> Result<Vec<Batch>> {
    if threads == 1 {
        let mut scratch = Scratch::default();
        while let Some(mut batch) = scan.next()? {
            work(&mut batch, &mut scratch)?;
            if !batch.is_done() {
                return Ok(vec![batch]);
            }
        }
        return Ok(Vec::new());
    }
    let (send, receive) = std::sync::mpsc::sync_channel::<Batch>(threads);
    let receive = Mutex::new(receive);
    let left: Mutex<Vec<Batch>> = Mutex::default();
    let failed: Mutex<Option<StorageError>> = Mutex::default();
    let stop = AtomicBool::new(false);
    let read = std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut scratch = Scratch::default();
                loop {
                    let next = hold(&receive).recv();
                    let Ok(mut batch) = next else { return };
                    if let Err(e) = work(&mut batch, &mut scratch) {
                        hold(&failed).get_or_insert(e);
                    }
                    if !batch.is_done() {
                        stop.store(true, Ordering::Relaxed);
                        hold(&left).push(batch);
                    }
                }
            });
        }
        // The sender goes with this closure, which is what ends the threads.
        let send = send;
        while !stop.load(Ordering::Relaxed) {
            let Some(batch) = scan.next()? else { break };
            if send.send(batch).is_err() {
                break;
            }
        }
        Ok(())
    });
    if let Some(e) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(e);
    }
    read.map(|()| left.into_inner().unwrap_or_else(|e| e.into_inner()))
}

/// One node, read out of the table.
struct NodeCopy {
    id: NodeId,
    level: usize,
    rows: Vec<i64>,
    vector: Vec<u8>,
}

impl NodeCopy {
    fn read(id: NodeId, value: &[u8]) -> Result<NodeCopy> {
        let n = NodeRow::read(value).ok_or_else(|| damaged("a node is too short"))?;
        Ok(NodeCopy {
            id,
            level: n.level,
            rows: n.row_ids(),
            vector: n.vector.to_vec(),
        })
    }
}

/// Up to `max` nodes after `after`, in id order.
fn read_nodes(table: &Table, after: Option<NodeId>, max: usize) -> Result<Vec<NodeCopy>> {
    let from = after.map_or(0, |id| id + 1);
    let cur = &table.nodes;
    let mut out = Vec::new();
    let mut more = seek_ge(cur, &node_key(from))?;
    while more && out.len() < max {
        let id = cur.with_key_u(|k| match k {
            [NODE, id @ ..] => Some(read_id(id)),
            _ => None,
        })?;
        let Some(id) = id else { break };
        out.push(cur.with_value_u(|v| NodeCopy::read(id, v))??);
        more = cur.next()?;
    }
    Ok(out)
}

/// A vacuum of one index (`hnswvacuum.c`).
struct Vacuum<'a> {
    store: &'a Storage,
    ns: (&'a str, &'a str),
    desc: &'a IndexDesc,
    target: Target<'a>,
    session: &'a Session,
    /// The snapshot of the transaction running the vacuum.
    own: Option<u64>,
    go_on: &'a dyn Fn() -> bool,
    done: VectorVacuum,
    /// Nodes that stand for no row any more.
    deleted: HashSet<NodeId>,
    /// The highest node that stays and is not the entry point.
    highest: Option<Entry>,
}

impl Vacuum<'_> {
    fn check(&self) -> Result<()> {
        if (self.go_on)() && deadline::check().is_ok() {
            Ok(())
        } else {
            Err(StorageError::MaxTimeExpired)
        }
    }

    /// The entries of `nodes` whose rows are dead: gone, or with another
    /// vector. The rows are read after the entries were.
    fn dead(&self, nodes: &[NodeCopy]) -> Result<Dead> {
        let (db, coll) = self.ns;
        let index = self.target.index;
        let pending: HashSet<i64> = {
            let entries = hold(&self.target.state.entries);
            nodes
                .iter()
                .flat_map(|n| &n.rows)
                .copied()
                .filter(|r| entries.pending.contains_key(r))
                .collect()
        };
        reading(self.session, || {
            let mut dead = HashSet::new();
            let cur = match open_doc_cursor(self.session, db, coll, None) {
                Ok(c) => c,
                Err(e) if e.is_missing_table() => return Err(index_gone()),
                Err(e) => return Err(e.into()),
            };
            for n in nodes {
                for row in n.rows.iter().filter(|r| !pending.contains(r)) {
                    cur.reset()?;
                    cur.set_key_ssq(db, coll, &RecordId::Long(*row));
                    let alive = match cur.search() {
                        Ok(()) => {
                            let doc = decode_doc(cur.get_value_u()?.as_slice())?;
                            doc_in_partial_of(&doc, self.desc)?
                                && index.of(&doc).is_some_and(|v| {
                                    index.metric.stored(&v).is_some_and(|v| *v == *n.vector)
                                })
                        }
                        Err(e) if e.is_not_found() => false,
                        Err(e) => return Err(e.into()),
                    };
                    if !alive {
                        dead.insert((n.id, *row));
                    }
                }
            }
            Ok(dead)
        })
    }

    /// Write down whether some node may stand for no row ([`Meta::dying`]).
    /// Called by the one vacuum there is of the index.
    fn note_dying(&self, table: &Table, dying: bool) -> Result<()> {
        if reading(self.session, || table.meta())?.dying == dying {
            return Ok(());
        }
        let _link = hold(&self.target.state.link);
        writing(self.session, || {
            let meta = Meta {
                dying,
                ..table.meta()?
            };
            table.put_meta(&meta)
        })
    }

    /// `RemoveHeapTids`.
    fn remove_rows(&mut self, table: &mut Table) -> Result<()> {
        let entry = reading(self.session, || table.meta())?.entry;
        let mut at = None;
        // Nodes with dead rows that an open snapshot may still see, and when
        // the rows were seen dead.
        let mut held: Vec<(Vec<Seen>, Dead, u64)> = Vec::new();
        loop {
            self.check()?;
            let nodes = reading(self.session, || read_nodes(table, at, VACUUM_BATCH))?;
            let Some(last) = nodes.last() else { break };
            at = Some(last.id);
            let dead = self.dead(&nodes)?;
            let seen = self.store.snapshots.now();
            let mut dying = Vec::new();
            for n in &nodes {
                let node = (n.id, n.level, n.rows.len());
                if n.rows.iter().any(|r| dead.contains(&(n.id, *r))) {
                    dying.push(node);
                } else {
                    self.count(entry, node);
                }
            }
            if dying.is_empty() {
                continue;
            }
            if self.store.snapshots.older_open(seen, self.own) {
                held.push((dying, dead, seen));
            } else {
                self.take_rows(table, entry, &dying, &dead)?;
            }
        }
        // Most snapshots are a statement's, and gone in no time.
        let until = Instant::now() + SNAPSHOT_WAIT;
        for (nodes, dead, seen) in held {
            self.check()?;
            while self.store.snapshots.older_open(seen, self.own) {
                if Instant::now() >= until {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            if self.store.snapshots.older_open(seen, self.own) {
                self.done.dead_kept += dead.len() as u64;
                for n in nodes {
                    self.count(entry, n);
                }
            } else {
                self.take_rows(table, entry, &nodes, &dead)?;
            }
        }
        Ok(())
    }

    /// Take the rows of `dead` off `nodes`, unless they are wanted again.
    fn take_rows(
        &mut self,
        table: &mut Table,
        entry: Option<Entry>,
        nodes: &[Seen],
        dead: &Dead,
    ) -> Result<()> {
        let state = self.target.state;
        let _link = hold(&state.link);
        let change = state.kept.change();
        let mut removed = 0;
        let left = writing(self.session, || {
            change.start();
            removed = 0;
            let mut left = Vec::with_capacity(nodes.len());
            for (id, ..) in nodes {
                // As it is now: an insert may have joined it meanwhile, or
                // have entered a dead row again.
                let Some(NodeCopy {
                    level,
                    mut rows,
                    vector,
                    ..
                }) = table.node(*id)?
                else {
                    continue;
                };
                let before = rows.len();
                {
                    let mut entries = hold(&state.entries);
                    rows.retain(|r| {
                        if !dead.contains(&(*id, *r)) || entries.wanted(*r) {
                            return true;
                        }
                        entries.left.remove(r);
                        false
                    });
                }
                removed += (before - rows.len()) as u64;
                if rows.len() < before {
                    change.rows(*id, &rows);
                    put(
                        &table.nodes,
                        &node_key(*id),
                        &node_value(level, &rows, &vector),
                    )?;
                }
                left.push((*id, level, rows.len()));
            }
            Ok(left)
        })?;
        change.committed();
        self.done.removed += removed;
        for n in left {
            self.count(entry, n);
        }
        Ok(())
    }

    /// A node's rows are what they will be.
    fn count(&mut self, entry: Option<Entry>, (id, level, rows): Seen) {
        if rows == 0 {
            self.deleted.insert(id);
            return;
        }
        self.done.nodes += 1;
        self.done.entries += rows as u64;
        if entry.is_none_or(|e| e.node != id) && self.highest.is_none_or(|h| level > h.level) {
            self.highest = Some(Entry { node: id, level });
        }
    }

    fn lists(&self, table: &Table, node: Entry) -> Result<Vec<Vec<NodeId>>> {
        (0..=node.level).map(|l| table.list(node.node, l)).collect()
    }

    /// `NeedsUpdated`.
    fn needs_repair(&self, table: &Table, node: Entry) -> Result<bool> {
        let lists = reading(self.session, || self.lists(table, node))?;
        let m = self.target.params.m;
        Ok(needs_repair(&lists, m, |n| self.deleted.contains(&n)))
    }

    /// `RepairGraphElement`: give `node` new neighbours, found from `entry`,
    /// and make it the entry point when `enter`.
    fn repair_node(
        &self,
        table: &mut Table,
        node: Entry,
        entry: Option<Entry>,
        enter: bool,
        scratch: &mut Scratch,
    ) -> Result<()> {
        if entry.is_some_and(|e| e.node == node.node) {
            return Ok(());
        }
        let Some(NodeCopy { vector, .. }) = reading(self.session, || table.node(node.node))? else {
            return Ok(());
        };
        let to = (node.node, &vector[..], node.level);
        let (kept, params) = (&self.target.state.kept, &self.target.params);
        let since = kept.since();
        let placed = reading(self.session, || {
            let nodes = kept.nodes();
            let mut walked = Walk::new(table, params.m, (kept, &nodes));
            (walked.since, walked.live) = (Some(since), true);
            place(&mut walked, params, entry, to, true, scratch)
        })?;
        let _link = hold(&self.target.state.link);
        let change = kept.change();
        let nodes = kept.nodes();
        writing(self.session, || {
            change.start();
            for (layer, list) in placed.neighbors.iter().enumerate() {
                table.put_list(&change, (node.node, layer), list, layer_m(params.m, layer))?;
            }
            let mut walked = Walk::new(table, params.m, (kept, &nodes));
            walked.live = true;
            let new = (node.node, &vector[..]);
            self.target
                .write_links(&mut walked, &change, &placed.links, new)?;
            if enter {
                let entry = Some(node);
                table.enter(entry)?;
            }
            Ok(())
        })?;
        change.committed();
        Ok(())
    }

    fn entry(&self, table: &Table) -> Result<Option<Entry>> {
        Ok(reading(self.session, || table.meta())?.entry)
    }

    /// `RepairGraphEntryPoint`.
    fn repair_entry(&self, table: &mut Table, scratch: &mut Scratch) -> Result<()> {
        let update = &self.target.state.update;
        if let Some(h) = self.highest {
            let _shared = update.read().unwrap_or_else(|e| e.into_inner());
            if self.needs_repair(table, h)? {
                let entry = self.entry(table)?;
                self.repair_node(table, h, entry, false, scratch)?;
            }
        }
        let _alone = update.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = self.entry(table)? else {
            return Ok(());
        };
        if self.deleted.contains(&entry.node) {
            // The highest node there was when the rows went, or none, until
            // a node is repaired.
            let _link = hold(&self.target.state.link);
            return writing(self.session, || {
                let entry = self.highest;
                table.enter(entry)
            });
        }
        if self.needs_repair(table, entry)? {
            self.repair_node(table, entry, self.highest, false, scratch)?;
        }
        Ok(())
    }

    /// The nodes that stay, the newest row's first. pgvector walks its pages,
    /// where a build has put its last node first, and it matters: repaired
    /// from the oldest on, a graph keeps fewer ways between its clusters.
    fn repair_order(&self, table: &Table) -> Result<Vec<ToRepair>> {
        let mut order = Vec::new();
        let mut at = None;
        loop {
            self.check()?;
            let nodes = reading(self.session, || read_nodes(table, at, VACUUM_BATCH))?;
            let Some(last) = nodes.last() else { break };
            at = Some(last.id);
            order.extend(nodes.iter().filter_map(|n| {
                let id = ((n.id >> 32) as u8, n.id as u32);
                Some((*n.rows.first()?, id, n.level as u8))
            }));
        }
        order.sort_unstable_by_key(|(row, ..)| std::cmp::Reverse(*row));
        Ok(order)
    }

    /// `RepairGraph`.
    fn repair(&self, table: &mut Table) -> Result<()> {
        let update = &self.target.state.update;
        // Wait for the inserts under way, which may have picked a neighbour
        // that is about to go. Later ones do not.
        drop(update.write().unwrap_or_else(|e| e.into_inner()));
        let mut scratch = Scratch::default();
        self.repair_entry(table, &mut scratch)?;
        for (_, id, level) in self.repair_order(table)? {
            let n = Entry {
                node: u64::from(id.0) << 32 | u64::from(id.1),
                level: usize::from(level),
            };
            if !self.needs_repair(table, n)? {
                continue;
            }
            self.check()?;
            let shared = update.read().unwrap_or_else(|e| e.into_inner());
            let entry = self.entry(table)?;
            if entry.is_some_and(|e| n.level <= e.level) {
                self.repair_node(table, n, entry, false, &mut scratch)?;
                continue;
            }
            drop(shared);
            let _alone = update.write().unwrap_or_else(|e| e.into_inner());
            let entry = self.entry(table)?;
            let enter = entry.is_none_or(|e| n.level > e.level);
            self.repair_node(table, n, entry, enter, &mut scratch)?;
        }
        Ok(())
    }

    /// `MarkDeleted`, but the nodes go: a search under way reads its own
    /// snapshot of the table.
    fn remove_nodes(&mut self, table: &mut Table) -> Result<()> {
        let gone: Vec<NodeId> = self.deleted.iter().copied().collect();
        for ids in gone.chunks(VACUUM_BATCH) {
            self.check()?;
            let mut link = hold(&self.target.state.link);
            let change = self.target.state.kept.change();
            writing(self.session, || {
                change.start();
                // The highest may go, and their ids must not come back.
                if link.is_none() {
                    *link = Some(table.next_ids()?);
                }
                for id in ids {
                    let Some(NodeCopy { level, .. }) = table.node(*id)? else {
                        continue;
                    };
                    for layer in 0..=level {
                        table.remove_list(&change, *id, layer)?;
                    }
                    if find(&table.nodes, &node_key(*id))? {
                        table.nodes.remove()?;
                    }
                }
                Ok(())
            })?;
            self.done.nodes_removed += ids.len() as u64;
        }
        self.target.state.kept.removed(gone.len());
        let link = hold(&self.target.state.link);
        writing(self.session, || {
            let meta = Meta {
                nodes: self.done.nodes,
                next: link.map_or_else(|| table.next_ids(), Ok)?,
                dying: false,
                ..table.meta()?
            };
            table.put_meta(&meta)
        })
    }
}
