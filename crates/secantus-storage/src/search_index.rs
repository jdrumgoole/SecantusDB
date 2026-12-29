//! Search indexes: what `createSearchIndexes` makes, and the vector graphs
//! that serve them.
//!
//! mongod keeps nothing of a search index: the process it forwards the
//! commands to does. Here the rows are in the index registry under names no
//! index has ([`PREFIX`]), so they go with their collection, move with it
//! and commit with it, and no reader of an ordinary index sees them; nor does
//! `_mdb_catalog`, which mongod must be able to read. An index has one row
//! that defines it and one for each graph (`vector_index`), whose table its
//! collection's placement lists.
//!
//! A graph is made over a collection that takes writes. Its row is committed
//! first, marked as building: from then on a write notes the vectors it
//! gives the graph ([`Side`](crate::vector_index::Side)). The graph is built
//! from a snapshot, takes what was noted, and is marked as built. One that a
//! crash or another server left unbuilt starts again when the store opens.

use std::borrow::Cow;

use super::*;
use crate::vector_index::{self, Element, VectorBuild, VectorIndex, VECTOR_OPT};
use secantus_vector::distance::{kernels, Kernels};
use secantus_vector::hnsw::Metric;

/// What the name of a search index's registry row starts with.
const PREFIX: &str = "\u{1}search\u{1}";
/// The option that marks a graph as not built yet.
const BUILDING: &str = "building";

/// The most memory a graph takes while it is built, before the rest of its
/// rows go in one by one (mongod's default for an index build).
const BUILD_MEMORY: usize = index_build::DEFAULT_BUILD_MEMORY_BYTES;

/// The dead entries a graph may have before it is vacuumed, beside a fifth
/// of its nodes (PostgreSQL's autovacuum defaults).
const VACUUM_DEAD: u64 = 50;

/// The most candidates a search looks at in a graph.
const MOST_CANDIDATES: usize = 10_000;

pub(crate) fn is_search_row(name: &str) -> bool {
    name.starts_with(PREFIX)
}

fn definition_row(id: &str) -> String {
    format!("{PREFIX}{id}")
}

fn graph_row(id: &str, version: i64, n: usize) -> String {
    format!("{PREFIX}{id}\u{1}{version}\u{1}{n}")
}

/// The index and version a graph's row belongs to.
fn owner_of(row: &str) -> Option<(&str, i64)> {
    let (id, rest) = row.strip_prefix(PREFIX)?.split_once('\u{1}')?;
    Some((id, rest.split_once('\u{1}')?.0.parse().ok()?))
}

/// A search index to create.
#[derive(Debug, Clone)]
pub struct NewSearchIndex {
    pub id: String,
    pub name: String,
    /// Its `type`.
    pub kind: String,
    pub definition: Document,
    pub graphs: Vec<VectorIndex>,
}

/// A search index, as the registry has it.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchIndex {
    pub id: String,
    pub name: String,
    pub kind: String,
    /// Its definitions, oldest first: one, and while an update is built the
    /// one it replaces before it.
    pub versions: Vec<SearchVersion>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchVersion {
    pub number: i64,
    pub created: bson::DateTime,
    pub definition: Document,
    pub graphs: Vec<SearchGraph>,
}

/// A graph over one field of a search index's definition.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchGraph {
    /// Its name to [`Storage::vector_search`].
    pub name: String,
    pub index: VectorIndex,
    pub built: bool,
}

/// How a search index compares the vectors of a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Similarity {
    Cosine,
    DotProduct,
    Euclidean,
}

impl Similarity {
    /// The metric that orders vectors of `element` by it. Bits have only
    /// the one distance.
    fn metric(self, element: Element) -> Option<Metric> {
        Some(match (element, self) {
            (Element::Float32, Similarity::Cosine) => Metric::Cosine,
            (Element::Float32, Similarity::DotProduct) => Metric::InnerProduct,
            (Element::Float32, Similarity::Euclidean) => Metric::L2,
            (Element::Int8, Similarity::Cosine) => Metric::CosineInt8,
            (Element::Int8, Similarity::DotProduct) => Metric::InnerProductInt8,
            (Element::Int8, Similarity::Euclidean) => Metric::L2Int8,
            (Element::Bit, Similarity::Euclidean) => Metric::Hamming,
            (Element::Bit, _) => return None,
        })
    }
}

/// The score of two vectors `metric` finds `distance` apart: MongoDB's
/// documented `(1 + cosine) / 2`, `(1 + dotProduct) / 2` and
/// `1 / (1 + euclidean)`. The dot product of `int8` vectors is brought into
/// the documented range of 0 to 1 by its largest value, as Lucene does.
fn score(metric: Metric, distance: f32, dimensions: usize) -> f64 {
    let d = f64::from(distance);
    let score = match metric {
        Metric::Cosine | Metric::InnerProduct => (1.0 - d) / 2.0,
        Metric::CosineInt8 => 1.0 - d / 2.0,
        Metric::InnerProductInt8 => 0.5 - d / (dimensions as f64 * 32768.0),
        Metric::L2 | Metric::L2Int8 | Metric::Hamming => 1.0 / (1.0 + d.max(0.0).sqrt()),
    };
    f64::from(score.max(0.0) as f32)
}

/// A field of `vector`s a search index's definition names.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorField {
    pub path: String,
    pub similarity: Similarity,
    pub dimensions: usize,
    /// The graph's `m` and `ef_construction`; `None` for a field that is
    /// searched without one.
    pub graph: Option<(usize, usize)>,
}

impl VectorField {
    /// The graphs that serve it: one for each kind of vector its documents
    /// may hold.
    pub fn graphs(&self) -> Vec<VectorIndex> {
        let Some((m, ef_construction)) = self.graph else {
            return Vec::new();
        };
        [Element::Float32, Element::Int8, Element::Bit]
            .into_iter()
            .filter(|e| *e != Element::Bit || self.dimensions.is_multiple_of(8))
            .filter_map(|e| {
                Some(VectorIndex {
                    field: self.path.clone(),
                    search: true,
                    metric: self.similarity.metric(e)?,
                    dimensions: self.dimensions,
                    m,
                    ef_construction,
                })
            })
            .collect()
    }
}

/// A search for the documents nearest to a vector.
pub struct VectorQuery<'a> {
    /// The search index's id.
    pub index: &'a str,
    pub field: &'a VectorField,
    pub element: Element,
    pub vector: &'a [u8],
    /// The candidates a search of the graph considers; `None` reads every
    /// document.
    pub candidates: Option<usize>,
    pub limit: usize,
    pub filter: &'a Document,
}

/// The nearest documents a search has met.
struct Nearest<'a> {
    query: &'a VectorQuery<'a>,
    metric: Metric,
    vector: Cow<'a, [u8]>,
    kernels: Kernels,
    /// Nearest first; of two as near, the one met first.
    found: Vec<(f32, Vec<u8>)>,
}

impl Nearest<'_> {
    fn meet(&mut self, blob: &[u8]) -> Result<()> {
        let raw =
            bson::RawDocument::from_bytes(blob).map_err(|_| StorageError::QueryUnsupported)?;
        let Some((element, v)) = vector_index::vector_at(raw, &self.query.field.path) else {
            return Ok(());
        };
        if element != self.query.element || v.len() != self.query.vector.len() {
            return Ok(());
        }
        let Some(v) = self.metric.stored(&v) else {
            return Ok(());
        };
        let d = self.metric.distance(&self.kernels, &self.vector, &v);
        let at = self
            .found
            .partition_point(|(have, _)| have.total_cmp(&d).is_le());
        if at < self.query.limit {
            self.found.truncate(self.query.limit - 1);
            self.found.insert(at, (d, blob.to_vec()));
        }
        Ok(())
    }
}

impl SearchVersion {
    pub fn built(&self) -> bool {
        self.graphs.iter().all(|g| g.built)
    }
}

impl SearchIndex {
    /// The definition searches use: the newest that is built.
    pub fn serving(&self) -> Option<&SearchVersion> {
        self.versions.iter().rev().find(|v| v.built())
    }

    pub fn latest(&self) -> Option<&SearchVersion> {
        self.versions.last()
    }

    fn row(&self) -> Document {
        let versions: Vec<Bson> = self
            .versions
            .iter()
            .map(|v| {
                bson::doc! {
                    "version": v.number,
                    "createdAt": v.created,
                    "definition": v.definition.clone(),
                }
                .into()
            })
            .collect();
        bson::doc! {
            "key": {}, "options": {},
            "search": {
                "id": &self.id, "name": &self.name, "type": &self.kind, "versions": versions,
            },
        }
    }

    fn read(row: &Document) -> Option<SearchIndex> {
        let s = row.get_document("search").ok()?;
        let text = |k: &str| s.get_str(k).ok().map(str::to_string);
        let versions = s.get_array("versions").ok()?.iter().map(|v| {
            let v = v.as_document()?;
            Some(SearchVersion {
                number: v.get_i64("version").ok()?,
                created: *v.get_datetime("createdAt").ok()?,
                definition: v.get_document("definition").ok()?.clone(),
                graphs: Vec::new(),
            })
        });
        Some(SearchIndex {
            id: text("id")?,
            name: text("name")?,
            kind: text("type")?,
            versions: versions.collect::<Option<_>>()?,
        })
    }
}

/// `(db, coll)`'s search rows, or every collection's: `(db, coll, name,
/// payload)`.
fn rows(session: &Session, of: Option<(&str, &str)>) -> Result<Vec<(String, String, Row)>> {
    let cur = session.open_cursor(IDX_TABLE, None)?;
    let mut more = match of {
        None => cur.next()?,
        Some((db, coll)) => {
            cur.set_key_sss(db, coll, PREFIX);
            match cur.search_near() {
                Ok(cmp) if cmp < 0 => cur.next()?,
                Ok(_) => true,
                Err(e) if e.is_not_found() => false,
                Err(e) => return Err(e.into()),
            }
        }
    };
    let mut out = Vec::new();
    while more {
        let (d, c, name) = cur.get_key_sss()?;
        if is_search_row(&name) {
            if of.is_some_and(|of| of != (d.as_str(), c.as_str())) {
                break;
            }
            out.push((d, c, (name, decode_doc(&cur.get_value_u()?)?)));
        } else if of.is_some() {
            break;
        }
        more = cur.next()?;
    }
    Ok(out)
}

type Row = (String, Document);

fn indexes_of(rows: Vec<Row>) -> Vec<SearchIndex> {
    let mut out: Vec<SearchIndex> = Vec::new();
    // An index's own row comes before its graphs'.
    for (name, row) in &rows {
        if let Some(ix) = SearchIndex::read(row) {
            out.push(ix);
            continue;
        }
        let graph = (|| {
            let (id, version) = owner_of(name)?;
            let (key, opts) = (
                row.get_document("key").ok()?,
                row.get_document("options").ok()?,
            );
            let graph = SearchGraph {
                name: name.clone(),
                index: VectorIndex::parse(key, opts)?,
                built: !opts.contains_key(BUILDING),
            };
            Some((id, version, graph))
        })();
        if let Some((id, version, graph)) = graph {
            let versions = out.iter_mut().filter(|i| i.id == id);
            for v in versions.flat_map(|i| &mut i.versions) {
                if v.number == version {
                    v.graphs.push(graph.clone());
                }
            }
        }
    }
    out
}

/// The graphs of `(db, coll)`, as the indexes a write maintains: name, key
/// and options.
pub(crate) fn graph_specs(
    session: &Session,
    db: &str,
    coll: &str,
) -> Result<Vec<(String, Document, Document)>> {
    let rows = rows(session, Some((db, coll)))?.into_iter();
    Ok(rows
        .filter_map(|(_, _, (name, mut row))| {
            let mut take = |k: &str| match row.remove(k) {
                Some(Bson::Document(d)) => Some(d),
                _ => None,
            };
            let (key, options) = (take("key")?, take("options")?);
            options
                .contains_key(VECTOR_OPT)
                .then_some((name, key, options))
        })
        .collect())
}

fn graph_payload(index: &VectorIndex) -> Document {
    bson::doc! {
        "key": {&index.field: "vector"},
        "options": {VECTOR_OPT: index.option(), BUILDING: true},
    }
}

fn put_row(session: &Session, (db, coll): (&str, &str), name: &str, row: &Document) -> Result<()> {
    let cur = session.open_cursor(IDX_TABLE, None)?;
    cur.set_key_sss(db, coll, name);
    cur.set_value_u(&encode_doc(row)?);
    Ok(cur.insert()?)
}

/// As a store opens, before anything reads it: give every graph a new table
/// that is not built, or that has none (mongod drops the tables its catalog
/// does not list), or, with `all`, that is there: another server has written
/// the collections. The new tables' idents.
pub(crate) fn reset_at_open(session: &Session, all: bool, nonlogged: bool) -> Result<Vec<String>> {
    let mut idents = Vec::new();
    for (db, coll, (name, mut row)) in rows(session, None)? {
        let Ok(opts) = row.get_document_mut("options") else {
            continue;
        };
        if !opts.contains_key(VECTOR_OPT) {
            continue;
        }
        let Some(mut placement) = mdb_catalog::read_placement(session, &db, &coll)? else {
            continue;
        };
        let there = match placement.indexes.get(&name) {
            None => false,
            Some(ident) => match session.open_cursor(&mdb_catalog::table_uri(ident), None) {
                Ok(_) => true,
                Err(e) if e.is_missing_table() => false,
                Err(e) => return Err(e.into()),
            },
        };
        if there && !all && !opts.contains_key(BUILDING) {
            continue;
        }
        opts.insert(BUILDING, true);
        let ident = mdb_catalog::new_index_ident();
        session.create(
            &mdb_catalog::table_uri(&ident),
            &data_table_cfg(&mdb_catalog::vector_index_table_cfg(!nonlogged), nonlogged),
        )?;
        placement.indexes.insert(name.clone(), ident.clone());
        put_row(session, (&db, &coll), &name, &row)?;
        mdb_catalog::write_placement(session, &db, &coll, &placement)?;
        idents.push(ident);
    }
    Ok(idents)
}

impl Storage {
    /// Note `id`, that of the record this server made of its start in
    /// `local.startup_log`: a later one is a mongod's, whose writes no graph
    /// has.
    pub fn note_startup(&self, id: &str) -> Result<()> {
        adopt::note_startup(&*self.op_session()?, id)
    }

    /// The search indexes of `(db, coll)`, in the order they were made.
    pub fn search_indexes(&self, db: &str, coll: &str) -> Result<Vec<SearchIndex>> {
        let session = self.op_session()?;
        self.search_indexes_in(&session, db, coll)
    }

    fn search_indexes_in(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
    ) -> Result<Vec<SearchIndex>> {
        let rows = rows(session, Some((db, coll)))?;
        Ok(indexes_of(rows.into_iter().map(|(_, _, r)| r).collect()))
    }

    /// Change `(db, coll)`'s search rows in one transaction, under the locks
    /// every DDL takes. mongod logs nothing for these commands, so a
    /// checkpoint is what makes the change last.
    fn change_search_rows<T>(
        &self,
        what: &str,
        (db, coll): (&str, &str),
        f: impl Fn(&Session) -> Result<T>,
    ) -> Result<T> {
        let _op = self.ddl_scope();
        let _planner = PlannerScope::new();
        note_planner_write_of(db, coll);
        let out = {
            let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let ns_lock = self.coll_lock(db, coll);
            let _c = ns_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _gen = self.ddl_generation_scope();
            self.retry_write_conflicts(what, || {
                let session = self.op_session()?;
                self.with_statement_txn(&session, || f(&session))
            })?
        };
        if self.durable {
            self.checkpoint_now()?;
        }
        Ok(out)
    }

    /// List a graph and make its table, for [`Self::build_search_graphs`] to
    /// fill.
    fn add_search_graph(
        &self,
        session: &Session,
        (db, coll): (&str, &str),
        name: &str,
        index: &VectorIndex,
    ) -> Result<()> {
        let row = graph_payload(index);
        let options = row.get_document("options").cloned().unwrap_or_default();
        let ident = make_index_table(self, session, db, coll, false, &options)?;
        self.begin_vector_side(&ident, None);
        record_index_ident(self, session, db, coll, name, &ident, true)?;
        put_row(session, (db, coll), name, &row)?;
        self.search_unbuilt.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn drop_search_row(&self, session: &Session, ns: (&str, &str), name: &str) -> Result<()> {
        let cur = session.open_cursor(IDX_TABLE, None)?;
        cur.set_key_sss(ns.0, ns.1, name);
        match cur.remove() {
            Ok(()) => {}
            Err(e) if e.is_not_found() => {}
            Err(e) => return Err(e.into()),
        }
        self.unplace_index(session, ns.0, ns.1, name)
    }

    /// Create `new` on `(db, coll)`, all or none; the first name that is
    /// taken, if one is, and then nothing is made.
    pub fn create_search_indexes(
        &self,
        db: &str,
        coll: &str,
        new: &[NewSearchIndex],
    ) -> Result<Option<String>> {
        self.change_search_rows("create_search_indexes", (db, coll), |session| {
            let have = self.search_indexes_in(session, db, coll)?;
            for (i, n) in new.iter().enumerate() {
                let taken = have.iter().map(|h| &h.name);
                if taken
                    .chain(new[..i].iter().map(|n| &n.name))
                    .any(|h| *h == n.name)
                {
                    return Ok(Some(n.name.clone()));
                }
            }
            for n in new {
                let ix = SearchIndex {
                    id: n.id.clone(),
                    name: n.name.clone(),
                    kind: n.kind.clone(),
                    versions: vec![SearchVersion {
                        number: 0,
                        created: bson::DateTime::now(),
                        definition: n.definition.clone(),
                        graphs: Vec::new(),
                    }],
                };
                put_row(session, (db, coll), &definition_row(&n.id), &ix.row())?;
                for (i, g) in n.graphs.iter().enumerate() {
                    self.add_search_graph(session, (db, coll), &graph_row(&n.id, 0, i), g)?;
                }
            }
            Ok(None)
        })
    }

    /// Give the search index `id` a new definition. The old one serves until
    /// the new one is built. `false` when there is no such index.
    pub fn update_search_index(
        &self,
        db: &str,
        coll: &str,
        id: &str,
        definition: &Document,
        graphs: &[VectorIndex],
    ) -> Result<bool> {
        self.change_search_rows("update_search_index", (db, coll), |session| {
            let mut have = self.search_indexes_in(session, db, coll)?;
            let Some(ix) = have.iter_mut().find(|i| i.id == id) else {
                return Ok(false);
            };
            let number = ix.latest().map_or(0, |v| v.number + 1);
            // One definition waits at a time: the newest.
            let serving = ix.serving().map(|v| v.number);
            for v in ix.versions.iter().filter(|v| Some(v.number) != serving) {
                for g in &v.graphs {
                    self.drop_search_row(session, (db, coll), &g.name)?;
                }
            }
            ix.versions.retain(|v| Some(v.number) == serving);
            ix.versions.push(SearchVersion {
                number,
                created: bson::DateTime::now(),
                definition: definition.clone(),
                graphs: Vec::new(),
            });
            put_row(session, (db, coll), &definition_row(id), &ix.row())?;
            for (i, g) in graphs.iter().enumerate() {
                self.add_search_graph(session, (db, coll), &graph_row(id, number, i), g)?;
            }
            self.settle_search_versions(session, (db, coll), id)?;
            Ok(true)
        })
    }

    /// Drop the search index `id`; `false` when there is none.
    pub fn drop_search_index(&self, db: &str, coll: &str, id: &str) -> Result<bool> {
        self.change_search_rows("drop_search_index", (db, coll), |session| {
            let own = definition_row(id);
            let mut found = false;
            for (_, _, (name, _)) in rows(session, Some((db, coll)))? {
                if name == own || owner_of(&name).is_some_and(|(of, _)| of == id) {
                    self.drop_search_row(session, (db, coll), &name)?;
                    found = true;
                }
            }
            Ok(found)
        })
    }

    /// Drop the definitions of `id` that a newer built one has replaced.
    fn settle_search_versions(
        &self,
        session: &Session,
        (db, coll): (&str, &str),
        id: &str,
    ) -> Result<()> {
        let mut have = self.search_indexes_in(session, db, coll)?;
        let Some(ix) = have.iter_mut().find(|i| i.id == id) else {
            return Ok(());
        };
        let Some(serving) = ix.serving().map(|v| v.number) else {
            return Ok(());
        };
        if ix.versions.iter().all(|v| v.number >= serving) {
            return Ok(());
        }
        for v in ix.versions.iter().filter(|v| v.number < serving) {
            for g in &v.graphs {
                self.drop_search_row(session, (db, coll), &g.name)?;
            }
        }
        ix.versions.retain(|v| v.number >= serving);
        put_row(session, (db, coll), &definition_row(id), &ix.row())
    }

    /// Give every graph of `(db, coll)` a new, empty table to be built
    /// again.
    pub(crate) fn reset_search_graphs(&self, db: &str, coll: &str) -> Result<()> {
        for ix in self.search_indexes(db, coll)? {
            for g in ix.versions.iter().flat_map(|v| &v.graphs) {
                self.reset_search_graph((db, coll), g)?;
            }
        }
        Ok(())
    }

    fn reset_search_graph(&self, (db, coll): (&str, &str), g: &SearchGraph) -> Result<()> {
        self.change_search_rows("reset_search_graph", (db, coll), |session| {
            let Some(old) = index_ident(session, db, coll, &g.name)? else {
                // Dropped since it was looked for.
                return Ok(());
            };
            self.drop_search_row(session, (db, coll), &g.name)?;
            self.add_search_graph(session, (db, coll), &g.name, &g.index)?;
            if let Some(new) = index_ident(session, db, coll, &g.name)? {
                self.begin_vector_side(&new, Some(&old));
            }
            Ok(())
        })
    }

    /// Build the graphs that are not, one after another; with `only`, those
    /// of that search index, unless one of another is being built. `stop` ends
    /// it early, and what is left waits for the next call.
    pub fn build_search_graphs(&self, only: Option<&str>, stop: &Arc<AtomicBool>) -> Result<()> {
        let _one = loop {
            match self.search_build.try_lock() {
                Ok(one) => break one,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            let Some(id) = only else {
                break self.search_build.lock().unwrap_or_else(|e| e.into_inner());
            };
            // A command waits for the background's build of its own index,
            // not for that of another.
            let building = self.search_building.lock();
            let building = building.unwrap_or_else(|e| e.into_inner()).clone();
            if building.is_some_and(|other| other != id) {
                self.search_unbuilt.store(true, Ordering::SeqCst);
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        if only.is_none() && !self.search_unbuilt.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        let built = self.build_search_graphs_in(only, stop);
        self.note_search_build(None);
        if built.is_err() || stop.load(Ordering::SeqCst) {
            self.search_unbuilt.store(true, Ordering::SeqCst);
        }
        built
    }

    /// The search index whose graph is being built from here on.
    fn note_search_build(&self, id: Option<&str>) {
        let building = self.search_building.lock();
        *building.unwrap_or_else(|e| e.into_inner()) = id.map(str::to_string);
    }

    fn build_search_graphs_in(&self, only: Option<&str>, stop: &Arc<AtomicBool>) -> Result<()> {
        loop {
            // Listed anew each time: a build is long, and collections are
            // dropped and renamed meanwhile.
            let next = {
                let session = self.pooled_session()?;
                rows(&session, None)?
                    .into_iter()
                    .find_map(|(db, coll, (name, row))| {
                        let of = owner_of(&name)?.0;
                        let opts = row.get_document("options").ok()?;
                        if only.is_some_and(|id| id != of) || !opts.contains_key(BUILDING) {
                            return None;
                        }
                        let index = VectorIndex::parse(row.get_document("key").ok()?, opts)?;
                        Some((db, coll, name, index))
                    })
            };
            let Some((db, coll, name, index)) = next else {
                return Ok(());
            };
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            self.note_search_build(owner_of(&name).map(|(id, _)| id));
            if let Err(e) = self.build_search_graph((&db, &coll), &name, &index, stop) {
                if stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
                // Its table may be half written.
                let graph = SearchGraph {
                    name: name.clone(),
                    index,
                    built: false,
                };
                let listed = {
                    let session = self.pooled_session()?;
                    index_ident(&session, &db, &coll, &name)?.is_some()
                };
                if listed {
                    self.reset_search_graph((&db, &coll), &graph)?;
                    return Err(e);
                }
            }
        }
    }

    fn build_search_graph(
        &self,
        (db, coll): (&str, &str),
        name: &str,
        index: &VectorIndex,
        stop: &Arc<AtomicBool>,
    ) -> Result<()> {
        let session = self.pooled_session()?;
        let Some(ident) = index_ident(&session, db, coll, name)? else {
            return Ok(());
        };
        let gone = self.vector_build_gone(&ident);
        gone.store(false, Ordering::SeqCst);
        if self.vector_unfinished(&ident) {
            let go_on = {
                let (stop, gone) = (Arc::clone(stop), Arc::clone(&gone));
                move || !stop.load(Ordering::SeqCst) && !gone.load(Ordering::SeqCst)
            };
            if !self.wait_for_vector_writers(&ident, &go_on) {
                return Ok(());
            }
            let half = std::thread::available_parallelism().map_or(1, |n| n.get() / 2);
            let how = VectorBuild {
                memory: BUILD_MEMORY,
                threads: half.max(1),
                outgrown: Box::new(|_| {}),
                go_on: Box::new({
                    let go_on = go_on.clone();
                    move |_| go_on()
                }),
            };
            session.begin_transaction(None)?;
            let built = vector_index::with_vector_build(how, || {
                self.build_vector_index(&session, (db, coll), index, None, &ident)
            });
            let ended = session.rollback_transaction(None);
            built?;
            ended?;
            self.drain_vector_side(&ident, (db, coll), index, &go_on)?;
        }
        if self.durable {
            self.checkpoint_now()?;
        }
        let place = {
            // Where it is by now.
            let session = self.pooled_session()?;
            let mut all = rows(&session, None)?.into_iter();
            all.find(|(_, _, (n, _))| n == name).map(|(d, c, _)| (d, c))
        };
        let Some((db, coll)) = place else {
            return Ok(());
        };
        self.change_search_rows("build_search_graph", (&db, &coll), |session| {
            if index_ident(session, &db, &coll, name)?.as_deref() != Some(ident.as_str()) {
                return Ok(());
            }
            let mut row = graph_payload(index);
            if let Ok(opts) = row.get_document_mut("options") {
                opts.remove(BUILDING);
            }
            put_row(session, (&db, &coll), name, &row)?;
            match owner_of(name) {
                Some((id, _)) => self.settle_search_versions(session, (&db, &coll), id),
                None => Ok(()),
            }
        })
    }

    /// The documents of `(db, coll)` nearest to a vector, nearest first,
    /// each with its score.
    pub fn search_vectors(
        &self,
        db: &str,
        coll: &str,
        query: &VectorQuery,
    ) -> Result<Vec<(Vec<u8>, f64)>> {
        let Some(metric) = query.field.similarity.metric(query.element) else {
            return Ok(Vec::new());
        };
        let nearest = || Nearest {
            query,
            metric,
            vector: metric.query(query.vector),
            kernels: kernels(),
            found: Vec::new(),
        };
        let done = |n: Nearest| {
            let scored = |(d, blob)| (blob, score(metric, d, query.field.dimensions));
            Ok(n.found.into_iter().map(scored).collect())
        };
        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let graph = match query.candidates {
            None => None,
            Some(candidates) => self
                .search_indexes(db, coll)?
                .iter()
                .find(|i| i.id == query.index)
                .and_then(SearchIndex::serving)
                .and_then(|v| {
                    let mut graphs = v.graphs.iter();
                    graphs.find(|g| g.index.field == query.field.path && g.index.metric == metric)
                })
                .map(|g| (g.name.clone(), candidates)),
        };
        if let Some((name, candidates)) = graph {
            let vars = Vars::new();
            // A filter leaves fewer than asked for of the nearest: look
            // further, and then at every document that passes it.
            let mut ef = candidates.max(query.limit);
            for _ in 0..3 {
                let mut near = nearest();
                let mut failed = None;
                self.vector_search(db, coll, &name, query.vector, ef, &mut |blob| {
                    let met = (|| {
                        let raw = bson::RawDocument::from_bytes(&blob)
                            .map_err(|_| StorageError::QueryUnsupported)?;
                        let pass = query.filter.is_empty()
                            || secantus_core::query::matches_raw(raw, query.filter, &vars, None)
                                .map_err(query_fault)?;
                        if pass {
                            near.meet(&blob)?;
                        }
                        Ok(())
                    })();
                    failed = met.err();
                    // They come nearest first.
                    failed.is_none() && near.found.len() < query.limit
                })?;
                if let Some(e) = failed {
                    return Err(e);
                }
                if near.found.len() >= query.limit
                    || ef as u64 >= self.vector_index_nodes(db, coll, &name)?
                {
                    return done(near);
                }
                if ef >= MOST_CANDIDATES {
                    break;
                }
                ef = (ef * 8).min(MOST_CANDIDATES);
            }
        }
        let mut near = nearest();
        let mut failed = None;
        self.scan_routed_batches(db, coll, query.filter, 64, |blobs| {
            failed = blobs.iter().try_for_each(|b| near.meet(b)).err();
            failed.is_none()
        })?;
        match failed {
            Some(e) => Err(e),
            None => done(near),
        }
    }

    /// Whether a graph waits to be built.
    pub fn search_graphs_wait(&self) -> bool {
        self.search_unbuilt.load(Ordering::SeqCst)
    }

    /// A row of the graph `name` has died.
    pub(crate) fn note_dead_vector(&self, name: &str) {
        let mut dead = self.search_dead.lock().unwrap_or_else(|e| e.into_inner());
        match dead.get_mut(name) {
            Some(n) => *n += 1,
            None => {
                dead.insert(name.to_string(), 1);
            }
        }
    }

    /// Vacuum the graphs that have gathered enough dead entries. With
    /// `counted`, those too that have more nodes than their collection has
    /// documents: what was dead when the store was last closed.
    pub fn vacuum_search_graphs(&self, counted: bool, stop: &Arc<AtomicBool>) -> Result<()> {
        let dead: HashMap<String, u64> = {
            let dead = self.search_dead.lock().unwrap_or_else(|e| e.into_inner());
            let due = dead.iter().filter(|(_, n)| **n >= VACUUM_DEAD);
            due.map(|(k, n)| (k.clone(), *n)).collect()
        };
        if dead.is_empty() && !counted {
            return Ok(());
        }
        let all = {
            let session = self.pooled_session()?;
            rows(&session, None)?
        };
        let mut known = HashSet::new();
        for (db, coll, (name, row)) in all {
            let built = row
                .get_document("options")
                .is_ok_and(|o| o.contains_key(VECTOR_OPT) && !o.contains_key(BUILDING));
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            known.insert(name.clone());
            if !built || (!counted && !dead.contains_key(&name)) {
                continue;
            }
            let nodes = match self.vector_index_nodes(&db, &coll, &name) {
                Ok(n) => n,
                // Dropped since.
                Err(_) if self.search_graph_gone(&db, &coll, &name)? => continue,
                Err(e) => return Err(e),
            };
            let mut gone = dead.get(&name).copied().unwrap_or(0);
            if counted {
                let live = self.sizes.get(&db, &coll).records.max(0) as u64;
                gone = gone.max(nodes.saturating_sub(live));
            }
            if gone < VACUUM_DEAD + nodes / 5 {
                continue;
            }
            let go_on = || !stop.load(Ordering::SeqCst);
            match self.vacuum_vector_index(&db, &coll, &name, &go_on) {
                Ok(_) => {}
                Err(_) if stop.load(Ordering::SeqCst) => return Ok(()),
                Err(_) if self.search_graph_gone(&db, &coll, &name)? => continue,
                Err(e) => return Err(e),
            }
            let mut dead = self.search_dead.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(n) = dead.get_mut(&name) {
                *n = n.saturating_sub(gone);
            }
        }
        let mut dead = self.search_dead.lock().unwrap_or_else(|e| e.into_inner());
        dead.retain(|name, _| known.contains(name));
        Ok(())
    }

    fn search_graph_gone(&self, db: &str, coll: &str, name: &str) -> Result<bool> {
        let session = self.pooled_session()?;
        Ok(index_ident(&session, db, coll, name)?.is_none())
    }
}
