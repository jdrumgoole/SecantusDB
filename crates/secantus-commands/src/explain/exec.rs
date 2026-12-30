//! Running a plan to count what it examines.
//!
//! `executionStats` reports, per stage, how many index keys and documents the
//! plan looked at. The counts here come from walking the reported plan over
//! the collection's documents with mongod's stage rules: a `LIMIT` stops its
//! input early, a multikey scan drops repeated documents, and a scan over
//! several intervals examines the key that tells it an interval has ended.
//! The documents are read from a collection scan, so this is a count of what
//! the reported plan would touch and never a measurement of this server.

use super::bounds::{sort_key, Interval};
use super::geo::{trailing_intervals, trailing_keys, Trailing};
use super::node::{num, Filter, IndexInfo, IxScan, Node, Stats, WorkCounts};
use crate::storage::RecordId;
use bson::{Bson, Document};
use secantus_core::collation::Collation;
use secantus_core::fallback::Fallback;
use secantus_core::geoorder::near::{Candidate, IntervalCounts, NearSearch, Source};
use secantus_core::geoorder::FieldBounds;
use secantus_core::heap::Heap;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, VecDeque};

/// What the stages read: the documents, in storage order.
pub(crate) struct Env<'a> {
    pub docs: &'a [Document],
    pub collation: Option<&'a Collation>,
    /// `count`'s `skip` and `limit`; `limit` 0 is none.
    pub skip: i64,
    pub limit: i64,
    /// The write being explained, for `UPDATE` and `DELETE`.
    pub multi: bool,
    pub upsert: bool,
    /// `findAndModify`: the write hands its document back.
    pub returns: bool,
    /// `findAndModify` with `new`: an upsert hands back what it inserts.
    pub upsert_returns: bool,
    /// Per document, whether it matches the QUERY, when the caller already
    /// knows: a stage's filter is then answered from this and not run, so
    /// the documents need only hold the fields the indexes are keyed on.
    /// Every FETCH or COLLSCAN filter a plan runs passes exactly the
    /// documents the query matches, among those its scan returns; an index
    /// scan's key filter is only part of the query and is always run.
    pub known: Option<&'a [bool]>,
    /// The command's filter, which a positional projection below a sort
    /// reads; `None` where no sort over one reports what it sorted.
    pub query: Option<&'a Document>,
    /// The collection is clustered: a row's RecordId is the KeyString of its
    /// `_id`, whose length a sort that spills its members reports.
    pub clustered: bool,
    /// The command's variables, which an `$expr` in a filter reads; `None`
    /// where the filters are known or the caller has none to give.
    pub vars: Option<&'a secantus_core::vars::Vars>,
    /// Where the first error a filter met on a document is kept, in a trial
    /// that fails with it (`plan::Trial::fails`). `None`: a filter that
    /// fails is taken for one that does not match.
    pub failed: Option<&'a RefCell<Option<Fallback>>>,
    /// Each document's RecordId, which the order a TEXT_OR hands its
    /// documents over in is made of. `None`: they are numbered from 1, as in
    /// a collection nothing was deleted from.
    pub rids: Option<&'a [i64]>,
    /// The documents with every field, where `docs` may hold only those a
    /// plan reads.
    pub whole: Option<&'a dyn Unheld>,
    /// The command's `min` and `max`, which bound the hinted index's scan
    /// by its keys: `min` within them, `max` past them.
    pub ends: (Option<&'a Document>, Option<&'a Document>),
}

/// Documents of which only some fields are held.
pub(crate) trait Unheld {
    /// The documents at `rows` with every field; `None`: they are held so.
    fn read(&self, rows: &[usize]) -> Option<Vec<Document>>;
}

impl Env<'_> {
    /// `rows`, in the order a TEXT_OR met them, as it hands them over: mongod
    /// walks the hash map it adds the scores up in. A clustered collection's
    /// RecordIds are no numbers, and stay as they were met.
    pub(crate) fn text_or_order(&self, rows: Vec<usize>) -> Vec<usize> {
        if self.clustered {
            return rows;
        }
        let ids: Vec<i64> = rows
            .iter()
            .map(|&row| self.rids.map_or(row as i64 + 1, |ids| ids[row]))
            .collect();
        secantus_core::absl_hash::record_id_map_order(&ids)
            .into_iter()
            .map(|at| rows[at])
            .collect()
    }

    /// Whether a document a `$text`'s terms were found in is a match.
    pub(crate) fn text_matches(&self, row: usize, argument: &Document) -> bool {
        secantus_core::fts::Clause::read(argument).is_some_and(|clause| {
            clause
                .query
                .matches(&self.docs[row], &clause.spec)
                .unwrap_or(false)
        })
    }

    pub(crate) fn matches(&self, row: usize, filter: &Filter) -> bool {
        if let (Some(known), Some(_)) = (self.known, filter) {
            return known[row];
        }
        self.evaluate(row, filter.as_deref())
    }

    /// An index scan's filter over the keys: only part of the query (the
    /// rest is its FETCH's), so `known` does not answer it. Its fields are
    /// the index's, which the documents hold (RM-440).
    pub(crate) fn key_matches(&self, row: usize, filter: &Option<Document>) -> bool {
        self.evaluate(row, filter.as_ref())
    }

    fn evaluate(&self, row: usize, filter: Option<&Document>) -> bool {
        match filter {
            None => true,
            Some(f) => {
                let none = secantus_core::vars::Vars::new();
                let vars = self.vars.unwrap_or(&none);
                secantus_core::query::matches(&self.docs[row], f, vars, self.collation)
                    .unwrap_or_else(|e| {
                        if let Some(failed) = self.failed.filter(|_| on_document(&e)) {
                            failed.borrow_mut().get_or_insert(e);
                        }
                        false
                    })
            }
        }
    }

    /// Whether a filter has failed on a document in a trial that fails
    /// with it.
    pub(crate) fn has_failed(&self) -> bool {
        self.failed.is_some_and(|f| f.borrow().is_some())
    }
}

/// Whether `e` was raised by a document a filter was run on: not by the
/// filter itself, nor by an interruption, which the command reports.
fn on_document(e: &Fallback) -> bool {
    !e.is_interruption() && e.folded_verdict() == Some(false) && !e.is_bare()
}

/// The key a hashed index holds for `doc` at `field`: the hash of the
/// value, null's for a missing field.
pub(crate) fn hashed_key(index: &IndexInfo, field: &str, doc: &Document) -> Bson {
    secantus_core::hashed::index_key(
        secantus_core::get_path(doc, field),
        index.collation.as_ref(),
    )
}

/// The values a path holds in a document, one per array element on the way,
/// and the path components that were arrays. No value: the field is missing.
pub(crate) fn values_at(doc: &Document, path: &str) -> (Vec<Bson>, Vec<String>) {
    fn walk(v: &Bson, parts: &[&str], at: usize, out: &mut Vec<Bson>, arrays: &mut Vec<String>) {
        let prefix = || parts[..at].join(".");
        if let Bson::Array(items) = v {
            if at > 0 && !arrays.contains(&prefix()) {
                arrays.push(prefix());
            }
            if at == parts.len() {
                if items.is_empty() {
                    out.push(Bson::Undefined);
                }
                out.extend(items.iter().cloned());
                return;
            }
            for item in items {
                // An element that does not have the rest of the path is
                // indexed as null: a document without the field, and an
                // element that is not a document.
                let before = out.len();
                if matches!(item, Bson::Document(_)) {
                    walk_doc(item, parts, at, out, arrays);
                }
                if out.len() == before {
                    out.push(Bson::Null);
                }
            }
            return;
        }
        walk_doc(v, parts, at, out, arrays);
    }
    fn walk_doc(
        v: &Bson,
        parts: &[&str],
        at: usize,
        out: &mut Vec<Bson>,
        arrays: &mut Vec<String>,
    ) {
        if at == parts.len() {
            out.push(v.clone());
            return;
        }
        if let Bson::Document(d) = v {
            if let Some(next) = d.get(parts[at]) {
                walk(next, parts, at + 1, out, arrays);
            }
        }
    }
    let parts: Vec<&str> = path.split('.').collect();
    let (mut out, mut arrays) = (Vec::new(), Vec::new());
    // The first component is read from the document as it stands: no copy.
    if let Some(next) = doc.get(parts[0]) {
        walk(next, &parts, 1, &mut out, &mut arrays);
    }
    (out, arrays)
}

/// Which components of each key field hold an array in some document.
pub(crate) fn multikey_paths(docs: &[Document], key: &Document) -> Vec<Vec<String>> {
    let fields: Vec<&str> = key.keys().map(|k| &**k).collect();
    let mut found: Vec<Vec<String>> = vec![Vec::new(); fields.len()];
    for doc in docs {
        // mongod's: a position read in an array expands nothing
        // (`secantus_core::btree_keys`). A document it refuses (two arrays,
        // which only a geo or hashed index holds): each path on its own.
        let per_field: Vec<Vec<String>> = match secantus_core::btree_keys(doc, &fields, false) {
            Ok(keys) => fields
                .iter()
                .zip(keys.multikey)
                .map(|(field, at)| {
                    let parts: Vec<&str> = field.split('.').collect();
                    at.into_iter()
                        .filter(|i| *i < parts.len())
                        .map(|i| parts[..=i].join("."))
                        .collect()
                })
                .collect(),
            Err(_) => fields.iter().map(|field| values_at(doc, field).1).collect(),
        };
        for (have, new) in found.iter_mut().zip(per_field) {
            for part in new {
                if !have.contains(&part) {
                    have.push(part);
                }
            }
        }
    }
    for parts in &mut found {
        parts.sort();
    }
    found
}

/// One index entry: the key per field in SCAN order, and the document.
pub(crate) type Entry = (Vec<Vec<u8>>, usize);

/// One value's key in an index field, in SCAN order: under the index's
/// collation, and for a field read against its direction a key that sorts
/// the other way.
///
/// Inverting the bytes alone does not reverse two keys when one is the start
/// of the other (`"a"` and `"ab"`, `""` and anything), so a reversed key is
/// first made one no other key starts with: its zero bytes escaped and a
/// terminator added, as the entries table joins the parts of a compound key.
pub(crate) fn directed(v: &Bson, reversed: bool, collation: Option<&Collation>) -> Vec<u8> {
    // Under a collation every string takes it, one inside a document or an
    // array too, as the index's entries hold them.
    let bytes = match (v, collation) {
        (Bson::String(_) | Bson::Document(_) | Bson::Array(_), Some(_)) => {
            secantus_core::sortkey::encode_sort_value(v, collation).unwrap_or_default()
        }
        _ => sort_key(v),
    };
    if !reversed {
        return bytes;
    }
    reversed_key(&bytes)
}

/// A key whose byte order is the reverse of `bytes`': inverted, with each
/// zero escaped and a terminator, so no reversed key starts another.
pub(crate) fn reversed_key(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 2);
    for &b in bytes {
        out.push(!b);
        if b == 0 {
            out.push(0x00);
        }
    }
    out.extend([0xFF, 0xFF]);
    out
}

/// The scan of a compound wildcard index's entry that names no path, with
/// the slot its keys hold the value under `$_path` in: bounded in full, as
/// mongod bounds it, and not printed.
fn with_value_slot(ix: &IxScan) -> Option<IxScan> {
    let (at, value_dir) = ix.index.wildcard.as_ref()?.value_at?;
    let mut index = (*ix.index).clone();
    let mut key = Document::new();
    for (i, (field, dir)) in ix.index.key.iter().enumerate() {
        if i == at {
            key.insert("$value", value_dir);
        }
        // `$_path` is stored ascending (and bounded in full).
        let dir = if *field == "$_path" {
            Bson::Int32(1)
        } else {
            dir.clone()
        };
        key.insert(field.clone(), dir);
    }
    if at == ix.index.key.len() {
        key.insert("$value", value_dir);
    }
    index.key = key;
    index.multikey_paths.insert(at, Vec::new());
    let mut scan = ix.clone();
    if !scan.bounds.is_empty() {
        scan.bounds.insert(at, vec![Interval::all()]);
    }
    scan.index = std::sync::Arc::new(index);
    Some(scan)
}

/// The index's entries, unordered.
pub(crate) fn entries(index: &IndexInfo, backward: bool, env: &Env) -> Vec<Entry> {
    let fields = index.fields();
    let collation = index.collation.as_ref();
    let partial = index.partial.clone();
    let mut out: Vec<Entry> = Vec::with_capacity(env.docs.len());
    let reversed = |dir: i64| (dir < 0) != backward;
    for (row, doc) in env.docs.iter().enumerate() {
        if partial.is_some() && !env.key_matches(row, &partial) {
            continue;
        }
        // One term's keys in a text index: the document's score for it (one
        // key at most, its fields past the text's holding no arrays).
        if let Some(text) = &index.text {
            if let Some(score) = text.score_of(doc) {
                out.push((vec![directed(&Bson::Double(score), backward, None)], row));
            }
            continue;
        }
        if let Some(spec) = &index.whole_text {
            for key in spec.keys(doc).unwrap_or_default() {
                let key = key
                    .iter()
                    .zip(&fields)
                    .map(|(value, (_, dir))| directed(value, reversed(*dir), None))
                    .collect();
                out.push((key, row));
            }
            continue;
        }
        // A wildcard index's entries (an entry of it for one path reads them all): `$_path`, then the value
        // under it, one key for each leaf the document holds, crossed with
        // the keys of the fields of a compound index beside it.
        if let Some(wild) = index.wildcard.as_ref().filter(|w| w.expanded) {
            let at_path = fields.iter().position(|(f, _)| *f == "$_path").unwrap_or(0);
            let mut keys: Vec<Vec<Vec<u8>>> = Vec::new();
            let mut leaves: Vec<(Bson, Bson)> =
                secantus_core::wildcard::leaves(doc, &wild.projection)
                    .keys
                    .into_iter()
                    .map(|(p, v)| (Bson::String(p), v))
                    .collect();
            // A compound index keys a document that holds nothing under its
            // wildcard field too, ahead of the rest (measured 8.2.11,
            // 2026-12-10: a scan of `{y: 1}` meets such a document first).
            // It keys none that holds none of the other fields either
            // (`{}`, `{v: 1}`; measured 8.2.11, 2026-12-10, RM-1115).
            if leaves.is_empty()
                && fields.iter().enumerate().any(|(at, (field, _))| {
                    at != at_path
                        && !(wild.path.is_some() && at == at_path + 1)
                        && !secantus_core::get_path_values(doc, field).0.is_empty()
                })
            {
                leaves.push((Bson::MinKey, Bson::MinKey));
            }
            for (p, v) in leaves {
                let mut rows: Vec<Vec<Vec<u8>>> = vec![Vec::new()];
                for (at, (field, dir)) in fields.iter().enumerate() {
                    let values: Vec<Bson> = if at == at_path {
                        vec![p.clone()]
                    } else if wild.path.is_some() && at == at_path + 1 {
                        vec![v.clone()]
                    } else {
                        let mut vs = values_at(doc, field).0;
                        if vs.is_empty() {
                            vs.push(Bson::Null);
                        }
                        vs
                    };
                    // `$_path` is a plain string, whatever the index's collation.
                    let is_path = at == at_path;
                    let mut encoded: Vec<Vec<u8>> = values
                        .iter()
                        // `$_path` is stored ascending, whatever an entry that
                        // names no path prints for it.
                        .map(|v| {
                            let dir = if is_path { 1 } else { *dir };
                            directed(v, reversed(dir), collation.filter(|_| !is_path))
                        })
                        .collect();
                    encoded.sort();
                    encoded.dedup();
                    // The slot under `$_path` an entry that names no path
                    // does not print.
                    let hidden = wild.value_at.filter(|_| is_path);
                    rows = rows
                        .into_iter()
                        .flat_map(|row| {
                            encoded.iter().map(move |e| {
                                let mut next = row.clone();
                                next.push(e.clone());
                                next
                            })
                        })
                        .collect();
                    if let Some((_, value_dir)) = hidden {
                        let value = directed(&v, reversed(value_dir), collation);
                        for row in &mut rows {
                            row.push(value.clone());
                        }
                    }
                }
                keys.extend(rows);
            }
            keys.sort();
            keys.dedup();
            out.extend(keys.into_iter().map(|k| (k, row)));
            continue;
        }
        // A geo index's entries: the cells (or geohashes) of its geo
        // field, and the other fields' keys.
        if let Some(geo) = &index.geo {
            use secantus_core::geoorder::KeyPart;
            let mut keys: Vec<Vec<Vec<u8>>> = geo
                .keys(doc)
                .into_iter()
                .map(|key| {
                    key.into_iter()
                        .zip(&fields)
                        .map(|(part, (_, dir))| match part {
                            KeyPart::Cell(c) => sort_key(&Bson::Int64(c)),
                            KeyPart::Hash(h) => sort_key(&Bson::Binary(bson::Binary {
                                subtype: bson::spec::BinarySubtype::UserDefined(128),
                                bytes: h.to_be_bytes().to_vec(),
                            })),
                            KeyPart::Value(bytes) if reversed(*dir) => reversed_key(&bytes),
                            KeyPart::Value(bytes) => bytes,
                        })
                        .collect()
                })
                .collect();
            keys.sort();
            keys.dedup();
            out.extend(keys.into_iter().map(|k| (k, row)));
            continue;
        }
        // mongod's keys: fields that share an array are keyed element by
        // element, and a sparse index keys nothing where no field reaches a
        // value (`secantus_core::btree_keys`).
        let paths: Vec<&str> = fields.iter().map(|(field, _)| &**field).collect();
        let tuples = secantus_core::index_keys::key_tuples(doc, &paths, index.sparse);
        let mut keys: Vec<Vec<Vec<u8>>> = tuples
            .into_iter()
            .map(|tuple| {
                tuple
                    .into_iter()
                    .enumerate()
                    .map(|(pos, value)| {
                        // A hashed field's key is the hash of its value.
                        let value = if index.is_hashed(pos) {
                            hashed_key(index, fields[pos].0, doc)
                        } else {
                            value
                        };
                        directed(&value, reversed(fields[pos].1), collation)
                    })
                    .collect()
            })
            .collect();
        if keys.len() > 1 {
            keys.sort();
            keys.dedup();
        }
        out.extend(keys.into_iter().map(|k| (k, row)));
    }
    out.extend(metadata_entries(index, backward));
    out
}

/// The row of an entry no document owns: a wildcard index's multikey
/// metadata key, which a scan examines and never returns.
pub(crate) const METADATA_ROW: usize = usize::MAX;

/// A compound wildcard index's multikey metadata keys, one for each path
/// some document holds an array at: `MinKey` in the fields beside `$**`,
/// then `1` and the path, where the entry's `$_path` and value slots are.
/// A scan reads them where its bounds take them, and one is the key past
/// the last range of a descending index (`{y: -1, $**: 1}` over
/// `{y: {$in: [0, 2]}}` examines 102 keys on mongod 8.2.11, RM-1115).
fn metadata_entries(index: &IndexInfo, backward: bool) -> Vec<Entry> {
    let Some(wild) = index.wildcard.as_ref().filter(|w| w.expanded) else {
        return Vec::new();
    };
    let fields = index.fields();
    let Some(at_path) = fields.iter().position(|(f, _)| *f == "$_path") else {
        return Vec::new();
    };
    let slots = if wild.path.is_some() { 2 } else { 1 };
    if wild.value_at.is_none() && fields.len() <= slots {
        return Vec::new();
    }
    let collation = index.collation.as_ref();
    let reversed = |dir: i64| (dir < 0) != backward;
    wild.arrays
        .iter()
        .map(|path| {
            let mut key: Vec<Vec<u8>> = Vec::new();
            for (at, (_, dir)) in fields.iter().enumerate() {
                if at == at_path {
                    key.push(directed(&Bson::Int32(1), reversed(1), None));
                    if let Some((_, value_dir)) = wild.value_at {
                        key.push(directed(
                            &Bson::String(path.clone()),
                            reversed(value_dir),
                            collation,
                        ));
                    }
                } else if wild.path.is_some() && at == at_path + 1 {
                    key.push(directed(
                        &Bson::String(path.clone()),
                        reversed(*dir),
                        collation,
                    ));
                } else {
                    key.push(directed(&Bson::MinKey, reversed(*dir), collation));
                }
            }
            (key, METADATA_ROW)
        })
        .collect()
}

/// Entries in the order the scan meets them: by key, and entries with one
/// key in RecordId order, last first for a backward scan.
fn sort_entries(out: &mut [Entry], backward: bool) {
    if backward {
        out.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    } else {
        out.sort_unstable();
    }
}

/// The documents an index scan returns, in the order it returns them.
pub(crate) fn scan_rows(ix: &IxScan, env: &Env) -> Vec<usize> {
    let mut scan = Scan::new(ix, env);
    let mut out = Vec::new();
    while let Some(row) = scan.next(env) {
        out.push(row);
    }
    out
}

/// What a DISTINCT_SCAN over the leading `width` fields of `ix` returns, in
/// order: for each new value of those fields, the first entry's document and
/// the value its key holds in the last of them (null for a document without
/// the field, undefined for an empty array, an element of an array).
pub(crate) fn distinct_entries(ix: &IxScan, width: usize, env: &Env) -> Vec<(usize, Bson)> {
    let fields = ix.index.fields();
    let Some(&(field, dir)) = width.checked_sub(1).and_then(|at| fields.get(at)) else {
        return Vec::new();
    };
    let reversed = (dir < 0) != ix.backward;
    let collation = ix.index.collation.as_ref();
    let mut scan = Scan::new(ix, env);
    let mut prefixes = BTreeSet::new();
    let mut out = Vec::new();
    while let Some(row) = scan.next_distinct(width, &mut prefixes) {
        let key = &scan.entries[scan.pos - 1].0[width - 1];
        let value = values_at(&env.docs[row], field)
            .0
            .into_iter()
            .find(|v| directed(v, reversed, collation) == *key)
            .unwrap_or(Bson::Null);
        out.push((row, value));
    }
    out
}

/// One interval: `(low, inclusive, high, inclusive)`.
type Range = (Vec<u8>, bool, Vec<u8>, bool);

/// One field's intervals in scan order, by their low ends.
pub(crate) struct Ranges {
    list: Vec<Range>,
    /// No two overlap, so one search finds the only one that can hold a key.
    apart: bool,
}

impl std::ops::Deref for Ranges {
    type Target = [Range];

    fn deref(&self) -> &[Range] {
        &self.list
    }
}

impl Ranges {
    fn new(mut list: Vec<Range>) -> Ranges {
        list.sort();
        let apart = list.iter().all(|r| r.0 <= r.2)
            && list
                .windows(2)
                .all(|w| w[0].2 < w[1].0 || (w[0].2 == w[1].0 && !(w[0].3 && w[1].1)));
        Ranges { list, apart }
    }

    /// How many intervals start at `part` or before it.
    fn started(&self, part: &[u8]) -> usize {
        self.list.partition_point(|r| r.0.as_slice() <= part)
    }

    fn hold(&self, part: &[u8]) -> bool {
        let started = &self.list[..self.started(part)];
        if self.apart {
            started.last().is_some_and(|r| inside(part, r))
        } else {
            started.iter().any(|r| inside(part, r))
        }
    }

    /// The first interval that starts past `part`. At one low end an
    /// exclusive interval is listed before an inclusive one.
    fn first_after(&self, part: &[u8]) -> Option<&Range> {
        let at = self.list.partition_point(|r| r.0.as_slice() < part);
        match self.list.get(at) {
            Some(r) if r.0.as_slice() == part && !r.1 => Some(r),
            _ => self.list.get(self.started(part)),
        }
    }
}

pub(crate) fn ranges(list: &[Interval], reversed: bool, collation: Option<&Collation>) -> Ranges {
    let list = list
        .iter()
        .map(|i| {
            if reversed {
                (
                    directed(&i.hi, true, collation),
                    i.hi_incl,
                    directed(&i.lo, true, collation),
                    i.lo_incl,
                )
            } else {
                (
                    directed(&i.lo, false, collation),
                    i.lo_incl,
                    directed(&i.hi, false, collation),
                    i.hi_incl,
                )
            }
        })
        .collect();
    Ranges::new(list)
}

fn inside(key: &[u8], r: &(Vec<u8>, bool, Vec<u8>, bool)) -> bool {
    let above = key > r.0.as_slice() || (r.1 && key == r.0.as_slice());
    let below = key < r.2.as_slice() || (r.3 && key == r.2.as_slice());
    above && below
}

/// What one call into an index scan did.
pub(crate) enum Step {
    Entry(usize),
    Seek,
    End,
}

/// A FETCH's rows its input handed it as documents already read (mongod's
/// `alreadyHasObj`): they count as examined again.
pub(crate) const HELD: &str = "alreadyHasObj";

/// Whether a stage hands on documents it read itself.
pub(crate) fn holds_documents(node: &Node) -> bool {
    matches!(
        node,
        Node::Fetch { .. } | Node::TextMatch { .. } | Node::TextOr(_)
    )
}

/// What one unit of work of a stage produced, as mongod's `PlanStage::work`
/// reports it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Work {
    Advanced(usize),
    NeedTime,
    Eof,
}

/// The order a SORT_MERGE hands back its children's heads in.
///
/// mongod keeps one head per child in a `std::priority_queue` whose
/// comparator is "sorts after", so the top is the least. Heads that compare
/// equal come out in the order the heap's sift steps leave them
/// (`secantus_core::heap`, libstdc++'s, as on the Linux build).
pub(crate) struct Head {
    key: Vec<Vec<u8>>,
    pub row: usize,
    pub child: usize,
}

impl secantus_core::heap::HeapOrder for Head {
    fn heap_less(&self, other: &Self) -> bool {
        self.key > other.key
    }
}

/// A document's key under a merge's sort pattern: each field as the index
/// holds it (a missing field is null), read in the pattern's direction.
pub(crate) fn merge_head(pattern: &Document, env: &Env, row: usize, child: usize) -> Head {
    let key = pattern
        .iter()
        .map(|(field, dir)| {
            let value = values_at(&env.docs[row], field)
                .0
                .into_iter()
                .next()
                .unwrap_or(Bson::Null);
            let descending = crate::util::as_i64(dir).is_some_and(|d| d < 0);
            directed(&value, descending, env.collation)
        })
        .collect();
    Head { key, row, child }
}

/// A scan in progress.
pub(crate) struct Scan {
    entries: Vec<Entry>,
    /// For a single run of keys, which keeps only its own entries: whether
    /// the index holds a key after it.
    after_run: Option<bool>,
    ranges: Vec<Ranges>,
    /// The bounds are one contiguous run of keys: nothing outside is examined.
    contiguous: bool,
    /// A DISTINCT_SCAN has counted the key past a contiguous run.
    ended_beyond: bool,
    multikey: bool,
    filter: Option<Document>,
    pos: usize,
    started: bool,
    done: bool,
    seen: BTreeSet<usize>,
    keys: i64,
    returned: i64,
    /// mongod's `seeks`: the first, and one per jump to a later interval,
    /// counted in the work that makes it (the one after the key that asks
    /// for it).
    seeks: i64,
    seek_pending: bool,
    /// A multikey scan's checks for a document it already returned.
    dups_tested: i64,
    dups_dropped: i64,
    /// Under a SORT of index keys: the entry each returned document was
    /// found at, the key its working-set member carries (RM-476).
    found: Option<HashMap<usize, usize>>,
}

/// Those of an index's entries `all` that `ix` scans when the command gave
/// `min` or `max`: from `min` to before `max`.
pub(super) fn between_ends<'a>(ix: &IxScan, all: &'a [Entry], env: &Env) -> Cow<'a, [Entry]> {
    let (first, past) = env.ends;
    if !ix.no_bounds || ix.index.text.is_some() || (first.is_none() && past.is_none()) {
        return Cow::Borrowed(all);
    }
    let end = |given: Option<&Document>| {
        given.map(|given| -> Vec<Vec<u8>> {
            let collation = ix.index.collation.as_ref();
            given
                .values()
                .zip(ix.index.fields())
                .map(|(v, (_, dir))| directed(v, (dir < 0) != ix.backward, collation))
                .collect()
        })
    };
    let (first, past) = (end(first), end(past));
    let ahead = |key: &Vec<Vec<u8>>, of: &Vec<Vec<u8>>| match ix.backward {
        true => key > of,
        false => key < of,
    };
    all.iter()
        .filter(|(key, _)| {
            first.as_ref().is_none_or(|first| !ahead(key, first))
                && past.as_ref().is_none_or(|past| ahead(key, past))
        })
        .cloned()
        .collect()
}

impl Scan {
    pub(crate) fn new(ix: &IxScan, env: &Env) -> Scan {
        let all = entries(&ix.index, ix.backward, env);
        Scan::over(ix, &between_ends(ix, &all, env))
    }

    /// A scan of `ix` over the index's entries, `all` (unordered), which
    /// several scans of one index may share.
    pub(crate) fn over(ix: &IxScan, all: &[Entry]) -> Scan {
        let slotted = with_value_slot(ix);
        let ix = slotted.as_ref().unwrap_or(ix);
        let fields = ix.index.fields();
        let ranges: Vec<Ranges> = if ix.no_bounds {
            vec![]
        } else {
            ix.bounds
                .iter()
                .zip(&fields)
                .map(|(list, (_, dir))| {
                    ranges(list, (*dir < 0) != ix.backward, ix.index.collation.as_ref())
                })
                .collect()
        };
        // The entry that names no path is checked against bounds one field
        // shorter than the keys it scans, which mongod does not run as one
        // range: the key past the bounds is examined (measured 8.2.11,
        // 2026-12-10).
        let contiguous = contiguous(&ix.bounds)
            && !ix
                .index
                .wildcard
                .as_ref()
                .is_some_and(|w| w.value_at.is_some());
        // A single run of keys examines none outside it, so only the run's
        // entries are kept (and sorted); whether a key follows the run is
        // all that is asked of the rest.
        let mut after_run = None;
        let mut all: Vec<Entry> = if contiguous && !ix.no_bounds {
            let mut after = false;
            let kept = all
                .iter()
                .filter(|(key, _)| match outside_of(&ranges, key) {
                    None => true,
                    Some((_, ahead)) => {
                        after |= !ahead;
                        false
                    }
                })
                .cloned()
                .collect();
            after_run = Some(after);
            kept
        } else {
            all.to_vec()
        };
        sort_entries(&mut all, ix.backward);
        // `IndexBoundsChecker::getStartSeekPoint` finds no start when a
        // field has no interval, and `IndexScan` is at EOF before it reads a
        // key (measured 8.2.11: `{a: {$gte: 99, $lt: 5}}` examines 0). RM-995.
        let done = ranges.iter().any(|list| list.is_empty());
        Scan {
            entries: all,
            after_run,
            ranges,
            contiguous,
            ended_beyond: false,
            // The entry that names no path scans an index that holds arrays
            // under the wildcard field, though it prints no multikey path.
            multikey: ix.index.is_multikey()
                || ix
                    .index
                    .wildcard
                    .as_ref()
                    .is_some_and(|w| w.value_at.is_some() && !w.arrays.is_empty()),
            filter: ix.filter.clone(),
            pos: 0,
            started: false,
            done,
            seen: BTreeSet::new(),
            keys: 0,
            returned: 0,
            seeks: 0,
            seek_pending: false,
            dups_tested: 0,
            dups_dropped: 0,
            found: None,
        }
    }

    /// Keep the key each returned document was found at (see
    /// [`Scan::found_at`]).
    pub(crate) fn keep_found(&mut self) {
        self.found = Some(HashMap::new());
    }

    /// The key the scan found `row` at when it returned it, once
    /// [`Scan::keep_found`] asked for it.
    pub(crate) fn found_at(&self, row: usize) -> Option<&[Vec<u8>]> {
        let at = *self.found.as_ref()?.get(&row)?;
        Some(&self.entries[at].0)
    }

    /// `row` was returned, found at the entry before `pos`.
    fn returning(&mut self, row: usize) {
        self.returned += 1;
        if let Some(found) = self.found.as_mut() {
            found.insert(row, self.pos - 1);
        }
    }

    /// The first field whose key is outside its bounds, and whether a later
    /// interval of that field could still be reached.
    fn outside(&self, key: &[Vec<u8>]) -> Option<(usize, bool)> {
        outside_of(&self.ranges, key)
    }

    /// Whether the index holds a key past the end of the bounds.
    pub(crate) fn key_beyond(&self) -> bool {
        if let Some(after) = self.after_run {
            return after;
        }
        self.entries[self.pos.min(self.entries.len())..]
            .iter()
            .any(|(key, _)| self.outside(key).is_some_and(|(_, ahead)| !ahead))
    }
}

/// Whether `bounds` are one contiguous run of keys -- points, then one
/// interval, then everything -- so that a scan examines no key outside it.
pub(crate) fn contiguous(bounds: &[Vec<Interval>]) -> bool {
    let mut open = false;
    for list in bounds {
        let [one] = list.as_slice() else {
            return false;
        };
        if open && !one.is_all() {
            return false;
        }
        if !one.is_point() {
            open = true;
        }
    }
    true
}

/// The first field whose key is outside `ranges`, and whether a later
/// interval of that field could still be reached.
pub(crate) fn outside_of(ranges: &[Ranges], key: &[Vec<u8>]) -> Option<(usize, bool)> {
    key.iter()
        .zip(ranges)
        .enumerate()
        .find(|(_, (part, list))| !list.hold(part))
        .map(|(f, (part, list))| (f, list.first_after(part).is_some()))
}

impl Scan {
    /// The first seek goes straight to the low end of the first intervals:
    /// the keys before it are never examined.
    fn seek_start(&mut self) {
        // `IndexBoundsChecker::getStartSeekPoint`: each field's first
        // interval's start. Where that start is exclusive, a key equal to it
        // there is still before the seek point.
        let start: Vec<(Vec<u8>, bool)> = self
            .ranges
            .iter()
            .map(|list| list.first().map_or((vec![], true), |r| (r.0.clone(), r.1)))
            .collect();
        self.skip_before(&start);
    }

    /// Move past every entry before the seek point `start` (each field's
    /// value, and whether a key equal to it there is at the point or
    /// before it).
    fn skip_before(&mut self, start: &[(Vec<u8>, bool)]) {
        while self.pos < self.entries.len() {
            let key = &self.entries[self.pos].0;
            let before = key
                .iter()
                .zip(start)
                .find_map(|(k, (s, inclusive))| {
                    if k != s {
                        Some(k < s)
                    } else if !inclusive {
                        Some(true)
                    } else {
                        None
                    }
                })
                .unwrap_or(false);
            if !before {
                break;
            }
            self.pos += 1;
        }
    }

    /// Whether every field before `field` holds the inclusive end of its
    /// last interval (a point, or a range's end): no later key can fall
    /// inside the bounds again (mongod's checker ends the scan there, RM-996).
    fn on_last_points(&self, key: &[Vec<u8>], field: usize) -> bool {
        key[..field].iter().zip(&self.ranges).all(|(part, list)| {
            list.last()
                .is_some_and(|r| r.3 && part == &r.2 && inside(part, r))
        })
    }

    /// One unit of mongod's work: an entry inside the bounds, a key that
    /// sends the scan seeking, or the end. The key that ends a scan of
    /// several intervals is examined in the work that ends it; a single run
    /// of keys ends without examining one, as does the end of the index.
    fn work_entry(&mut self) -> Step {
        if !self.started {
            self.started = true;
            self.seeks += 1;
            self.seek_start();
        }
        if std::mem::take(&mut self.seek_pending) {
            self.seeks += 1;
        }
        while !self.done && self.pos < self.entries.len() {
            let Some((field, ahead)) = self.outside(&self.entries[self.pos].0) else {
                self.keys += 1;
                self.pos += 1;
                let row = self.entries[self.pos - 1].1;
                // A multikey metadata key the bounds take in is skipped
                // with a seek (measured 8.2.11, 2026-12-10: a scan of every
                // key of `{y: 1, $**: 1}` over a collection holding an
                // array counts a second seek)...
                if row == METADATA_ROW {
                    // ... past every metadata key of the index: they differ
                    // only in the path they name, and the seek lands beyond
                    // them all (two paths: one key examined, not two).
                    self.seeks += 1;
                    while self.pos < self.entries.len() && self.entries[self.pos].1 == METADATA_ROW
                    {
                        self.pos += 1;
                    }
                }
                return Step::Entry(row);
            };
            let key = self.entries[self.pos].0.clone();
            if self.contiguous {
                // Before the run: not examined. After it: the scan is over.
                if ahead {
                    self.pos += 1;
                    continue;
                }
                self.done = true;
                return Step::End;
            }
            self.keys += 1;
            // `IndexBoundsChecker::checkKey`: past the last interval of a
            // field, the scan is over when no earlier field can move on to
            // another key -- the first field, or earlier fields each on the
            // inclusive end of their last interval.
            if !ahead && self.on_last_points(&key, field) {
                self.done = true;
                return Step::End;
            }
            self.pos += 1;
            if ahead {
                // Seek to the key's prefix, the field's next interval's
                // start, and the first interval's start of each later field.
                let part = &key[field];
                let next = self.ranges[field]
                    .first_after(part)
                    .map(|r| (r.0.clone(), r.1));
                let mut start: Vec<(Vec<u8>, bool)> =
                    key[..field].iter().map(|k| (k.clone(), true)).collect();
                start.extend(next);
                start.extend(
                    self.ranges[field + 1..]
                        .iter()
                        .map(|list| list.first().map_or((vec![], true), |r| (r.0.clone(), r.1))),
                );
                self.skip_before(&start);
            } else {
                // Seek past every key with the same prefix.
                let prefix = key[..field].to_vec();
                while self.pos < self.entries.len()
                    && self.entries[self.pos].0[..field] == prefix[..]
                {
                    self.pos += 1;
                }
            }
            self.seek_pending = true;
            return Step::Seek;
        }
        self.done = true;
        Step::End
    }

    /// The next entry inside the bounds, in scan order.
    fn next_entry(&mut self) -> Option<usize> {
        loop {
            match self.work_entry() {
                Step::Entry(row) => return Some(row),
                Step::Seek => continue,
                Step::End => return None,
            }
        }
    }

    /// One work of the scan as a stage: a document it returns, one it does
    /// not (a repeat, a key its filter rejects, a seek), or the end.
    pub(crate) fn work(&mut self, env: &Env) -> Work {
        match self.work_entry() {
            Step::End => Work::Eof,
            Step::Seek => Work::NeedTime,
            Step::Entry(METADATA_ROW) => Work::NeedTime,
            Step::Entry(row) => {
                if self.multikey {
                    self.dups_tested += 1;
                }
                let repeat = self.multikey && !self.seen.insert(row);
                if repeat {
                    self.dups_dropped += 1;
                }
                if repeat || !env.key_matches(row, &self.filter) {
                    Work::NeedTime
                } else {
                    self.returning(row);
                    Work::Advanced(row)
                }
            }
        }
    }

    fn next(&mut self, env: &Env) -> Option<usize> {
        loop {
            let row = self.next_entry()?;
            if row == METADATA_ROW {
                continue;
            }
            if self.multikey && !self.seen.insert(row) {
                continue;
            }
            if !env.key_matches(row, &self.filter) {
                continue;
            }
            self.returning(row);
            return Some(row);
        }
    }

    /// The keys the scan has examined.
    pub(crate) fn keys(&self) -> i64 {
        self.keys
    }

    /// `seeks`, `dupsTested` and `dupsDropped`.
    pub(crate) fn seek_counts(&self) -> (i64, i64, i64) {
        (self.seeks, self.dups_tested, self.dups_dropped)
    }

    /// One work of a DISTINCT_SCAN (mongod's `DistinctScan::doWork`): a key
    /// it returns, after which it seeks past every key holding the same
    /// leading `width` values; a key the bounds reject, which it examines
    /// and seeks from (a key on the trailing fields' bounds' wrong side
    /// included, RM-447); or the end, where the key past the bounds is
    /// examined too.
    pub(crate) fn work_distinct(
        &mut self,
        width: usize,
        prefixes: &mut BTreeSet<Vec<Vec<u8>>>,
    ) -> Step {
        match self.work_entry() {
            Step::Entry(METADATA_ROW) => Step::Seek,
            Step::Entry(row) => {
                let key = &self.entries[self.pos - 1].0;
                let prefix = key[..width.min(key.len())].to_vec();
                while self.pos < self.entries.len() && self.entries[self.pos].0.starts_with(&prefix)
                {
                    self.pos += 1;
                }
                self.seek_pending = true;
                if prefixes.insert(prefix) {
                    Step::Entry(row)
                } else {
                    Step::Seek
                }
            }
            Step::End => {
                if self.contiguous && !std::mem::replace(&mut self.ended_beyond, true) {
                    self.keys += i64::from(self.key_beyond());
                }
                Step::End
            }
            Step::Seek => Step::Seek,
        }
    }

    /// A DISTINCT_SCAN's next document: the first entry of a new value of
    /// the leading `width` fields (the scan seeks past the rest).
    pub(crate) fn next_distinct(
        &mut self,
        width: usize,
        prefixes: &mut BTreeSet<Vec<Vec<u8>>>,
    ) -> Option<usize> {
        loop {
            match self.work_distinct(width, prefixes) {
                Step::Entry(row) => return Some(row),
                Step::Seek => continue,
                Step::End => return None,
            }
        }
    }
}

/// The rows a scan of a clustered collection between two `_id`s reads, in
/// the order it reads them, and how many of them are within the range: the
/// scan seeks to its start, which no record before counts for, and reads
/// the first record past the other end too (measured 8.2.11, 2026-11-26).
/// The documents are the table's, in `_id` order.
pub(crate) fn clustered_reads(
    range: &super::node::RidRange,
    backward: bool,
    env: &Env,
) -> (Vec<usize>, usize) {
    use super::bounds::cmp;
    use std::cmp::Ordering::{Greater, Less};
    let mut order: Vec<usize> = (0..env.docs.len()).collect();
    // The RecordId order: the `_id`s' collation keys where the range is
    // keyed by them (RM-1037).
    let id = |row: usize| {
        range
            .keyed
            .key(env.docs[row].get("_id").unwrap_or(&Bson::Null))
    };
    order.sort_by(|&a, &b| cmp(&id(a), &id(b)));
    if backward {
        order.reverse();
    }
    // Whether a row is not before the start of the scan, and not past its end.
    let (min, max) = (range.keyed.key(&range.min), range.keyed.key(&range.max));
    let (near, far): (&Bson, &Bson) = if backward { (&max, &min) } else { (&min, &max) };
    let (near_incl, far_incl) = if backward {
        (range.max_incl, range.min_incl)
    } else {
        (range.min_incl, range.max_incl)
    };
    let started = |row: usize| {
        let o = cmp(&id(row), near);
        let toward = if backward { Greater } else { Less };
        o != toward && (near_incl || o != std::cmp::Ordering::Equal)
    };
    let within = |row: usize| {
        let o = cmp(&id(row), far);
        let past = if backward { Less } else { Greater };
        o != past && (far_incl || o != std::cmp::Ordering::Equal)
    };
    let start = order
        .iter()
        .position(|&r| started(r))
        .unwrap_or(order.len());
    let tail = &order[start..];
    let inside = tail.iter().position(|&r| !within(r)).unwrap_or(tail.len());
    let reads = (inside + 1).min(tail.len());
    (tail[..reads].to_vec(), inside)
}

/// A stage being run: its own state and its inputs.
struct Run<'a> {
    /// An `OR`'s or a SORT_MERGE's rows that came with their document.
    held: BTreeSet<usize>,
    node: &'a Node,
    inputs: Vec<Run<'a>>,
    scan: Option<Scan>,
    pos: usize,
    done: bool,
    seen: BTreeSet<usize>,
    prefixes: BTreeSet<Vec<Vec<u8>>>,
    buffer: Option<Vec<usize>>,
    /// A SORT_MERGE: the children without a head, and the heads.
    queue: Option<VecDeque<usize>>,
    heads: Heap<Head>,
    returned: i64,
    keys: i64,
    docs: i64,
    extra: Document,
    /// A GEO_NEAR stage's ring search, over the documents it reads.
    near: Option<Box<Near>>,
    /// A scan of a clustered collection between two `_id`s: the rows it
    /// reads and how many of them are within its range.
    clustered: Option<(Vec<usize>, usize)>,
}

/// A `$near`'s search, what it reads, and the bounds its scans have on the
/// index's other fields, as explain prints them.
struct Near(NearSearch<()>, Docs, Vec<Trailing>);

/// The collection as a `$near` search reads it, unchanging.
struct Docs(Vec<Candidate<()>>);

impl Source<()> for Docs {
    type Error = std::convert::Infallible;
    fn candidates(&mut self) -> Result<&[Candidate<()>], Self::Error> {
        Ok(&self.0)
    }
}

/// The ring search mongod's GEO_NEAR stage runs for `clause` over `index`,
/// or `None` when the search is not one this replays.
/// `planned`: the bounds the planner built for the index's fields, which a
/// `2dsphere` search scans (RM-1056); without them they are read from the
/// query.
fn near_search(
    index: &IndexInfo,
    clause: &Document,
    planned: Option<&[Vec<Interval>]>,
    env: &Env,
) -> Option<Near> {
    let geo = index.geo.as_ref()?;
    let found = crate::near::find_near(clause).ok()??;
    // Multikey as the documents make it (the catalog's record is not here).
    let key: Document = geo
        .fields
        .iter()
        .map(|f| (f.clone(), Bson::Int32(1)))
        .collect();
    let multikey: Vec<bool> = multikey_paths(env.docs, &key)
        .iter()
        .map(|p| !p.is_empty())
        .collect();
    let others = match planned {
        Some(planned) if planned.len() == geo.fields.len() => planned
            .iter()
            .enumerate()
            .map(|(at, list)| match list.as_slice() {
                _ if at == geo.geo_at => Trailing::Full,
                [one] if one.is_all() => Trailing::Full,
                [one] if one.is_point() => Trailing::Point(one.lo.clone()),
                _ => Trailing::Ranges(list.clone()),
            })
            .collect(),
        _ => trailing_intervals(geo, env.query.unwrap_or(clause), &multikey)?,
    };
    let base = trailing_keys(&others)?;
    let measure = secantus_core::geoorder::near::Measure::new(geo, &found.near)?
        .filtering(super::geo::on_entries(geo, env.query.unwrap_or(clause)));
    let docs = env
        .docs
        .iter()
        .enumerate()
        .map(|(i, d)| measure.candidate(i as i64, d, true, ()))
        .collect();
    Some(Near(NearSearch::new(measure, base), Docs(docs), others))
}

impl<'a> Run<'a> {
    fn new(node: &'a Node, env: &Env) -> Run<'a> {
        let inputs: Vec<&Node> = match node {
            Node::Fetch { input, .. }
            | Node::Sort { input, .. }
            | Node::TextMatch { input, .. }
            | Node::Projection { input, .. }
            | Node::Delete { input, .. } => vec![input],
            Node::Skip(_, input) | Node::Limit(_, input) => vec![input],
            Node::ReturnKey(input)
            | Node::SortKeyGenerator(input)
            | Node::Subplan(input)
            | Node::Count(input)
            | Node::Update(input) => vec![input],
            Node::Or(inputs)
            | Node::TextOr(inputs)
            | Node::AndSorted(inputs)
            | Node::SortMerge { inputs, .. } => inputs.iter().collect(),
            _ => vec![],
        };
        let scan = match node {
            Node::IxScan(ix) | Node::CountScan(ix) | Node::DistinctScan(ix, _, _) => {
                Some(Scan::new(ix, env))
            }
            _ => None,
        };
        let mut extra = Document::new();
        if let Node::AndSorted(inputs) = node {
            for i in 0..inputs.len() {
                extra.insert(format!("failedAnd_{i}"), 0_i32);
            }
        }
        let near = match node {
            Node::GeoNear {
                index,
                clause,
                sphere,
                bounds,
                ..
            } => near_search(index, clause, sphere.then_some(bounds.as_slice()), env).map(Box::new),
            _ => None,
        };
        let clustered = match node {
            Node::CollScan {
                backward,
                range: Some(range),
                ..
            } => Some(clustered_reads(range, *backward, env)),
            _ => None,
        };
        let mut inputs: Vec<Run> = inputs.into_iter().map(|n| Run::new(n, env)).collect();
        if let Node::Sort { on_keys: true, .. } = node {
            inputs[0].keep_found();
        }
        Run {
            clustered,
            node,
            inputs,
            scan,
            pos: 0,
            done: false,
            seen: BTreeSet::new(),
            held: BTreeSet::new(),
            prefixes: BTreeSet::new(),
            buffer: None,
            queue: None,
            heads: Heap::new(),
            returned: 0,
            keys: 0,
            docs: 0,
            extra,
            near,
        }
    }

    /// Below a SORT of index keys: each scan keeps the key it found each
    /// document at.
    fn keep_found(&mut self) {
        match self.node {
            Node::IxScan(_) => {
                if let Some(scan) = self.scan.as_mut() {
                    scan.keep_found();
                }
            }
            Node::Projection { .. } | Node::Or(_) => {
                self.inputs.iter_mut().for_each(Run::keep_found);
            }
            _ => {}
        }
    }

    /// The scan that returned `row` and the key it found it at: an `$or`'s
    /// first child to return it, the one whose copy it kept.
    fn found(&self, row: usize) -> Option<(&IxScan, &[Vec<u8>])> {
        match self.node {
            Node::IxScan(ix) => Some((ix, self.scan.as_ref()?.found_at(row)?)),
            Node::Projection { .. } | Node::Or(_) => self.inputs.iter().find_map(|i| i.found(row)),
            _ => None,
        }
    }

    /// Whether `row` came up from here as a document, not as the key an
    /// index scan found (an `OR` keeps the first copy of a repeat).
    fn holds(&self, row: usize) -> bool {
        match self.node {
            Node::Or(_) | Node::SortMerge { .. } => self.held.contains(&row),
            Node::IxScan(_) => false,
            _ => {
                self.inputs.is_empty()
                    || holds_documents(self.node)
                    || self.inputs.iter().any(|i| i.holds(row))
            }
        }
    }

    fn pull(&mut self, env: &Env) -> Option<usize> {
        if self.done {
            return None;
        }
        let row = self.step(env);
        match row {
            Some(_) => self.returned += 1,
            None => self.done = true,
        }
        row
    }

    fn step(&mut self, env: &Env) -> Option<usize> {
        match self.node {
            Node::CollScan {
                filter,
                range: Some(_),
                ..
            } => {
                let (reads, inside) = self.clustered.as_ref()?;
                while self.pos < reads.len() {
                    let row = reads[self.pos];
                    let past = self.pos >= *inside;
                    self.pos += 1;
                    self.docs += 1;
                    if past {
                        // The record that ends the scan.
                        return None;
                    }
                    if env.matches(row, filter) {
                        return Some(row);
                    }
                }
                None
            }
            Node::CollScan {
                filter, backward, ..
            } => {
                while self.pos < env.docs.len() {
                    let row = if *backward {
                        env.docs.len() - 1 - self.pos
                    } else {
                        self.pos
                    };
                    self.pos += 1;
                    self.docs += 1;
                    if env.matches(row, filter) {
                        return Some(row);
                    }
                }
                None
            }
            // mongod's ring search, ring by ring (RM-707).
            Node::GeoNear { .. } if self.near.is_some() => {
                let near = self.near.as_mut()?;
                let Near(search, docs, _) = &mut **near;
                let row = search.next(docs).unwrap_or_else(|e| match e {});
                self.keys = search.keys_examined;
                self.docs = search.docs_examined;
                row.map(|(rid, ())| rid as usize)
            }
            // A search this does not replay: the documents in storage order.
            Node::GeoNear { clause, .. } => {
                let clause = Some(clause.clone());
                while self.pos < env.docs.len() {
                    let row = self.pos;
                    self.pos += 1;
                    self.docs += 1;
                    if env.key_matches(row, &clause) {
                        return Some(row);
                    }
                }
                None
            }
            Node::IxScan(_) => {
                let scan = self.scan.as_mut()?;
                let row = scan.next(env);
                self.keys = scan.keys;
                row
            }
            Node::CountScan(_) => {
                let scan = self.scan.as_mut()?;
                let row = scan.next_entry();
                self.keys = scan.keys;
                // mongod's COUNT_SCAN counts the call that finds its end as
                // a key examined, a key past the bounds there or not
                // (`CountScan::doWork` counts before it looks; measured
                // 8.2.11: `{x: {$gt: 3}}` over keys 0 to 11 examines 9, and
                // `{x: 99}` over them 1). RM-356.
                if row.is_none() {
                    self.keys += 1;
                }
                row
            }
            Node::DistinctScan(_, width, _) => {
                // One entry per distinct value of the leading `width` fields.
                let scan = self.scan.as_mut()?;
                let row = scan.next_distinct(*width, &mut self.prefixes);
                self.keys = scan.keys;
                row
            }
            Node::Fetch { filter, .. } => loop {
                let row = self.inputs[0].pull(env)?;
                self.docs += 1;
                if self.inputs[0].holds(row) {
                    super::trial::bump(&mut self.extra, HELD);
                }
                if env.matches(row, filter) {
                    return Some(row);
                }
            },
            Node::SortMerge { pattern, dedup, .. } => {
                // Every child with no head is worked to its next document
                // (a repeat is dropped), in turn; then the least head goes.
                let mut queue = self
                    .queue
                    .take()
                    .unwrap_or_else(|| (0..self.inputs.len()).collect());
                while let Some(&child) = queue.front() {
                    match self.inputs[child].pull(env) {
                        Some(row) => {
                            if *dedup {
                                super::trial::bump(&mut self.extra, "dupsTested");
                            }
                            if self.seen.insert(row) {
                                if self.inputs[child].holds(row) {
                                    self.held.insert(row);
                                }
                                queue.pop_front();
                                self.heads.push(merge_head(pattern, env, row, child));
                            } else if *dedup {
                                super::trial::bump(&mut self.extra, "dupsDropped");
                            }
                        }
                        None => {
                            queue.pop_front();
                        }
                    }
                }
                let top = self.heads.pop();
                if let Some(top) = &top {
                    queue.push_back(top.child);
                }
                self.queue = Some(queue);
                top.map(|t| t.row)
            }
            // `AndSortedStage`: the first child names a target RecordId, and
            // each other child is worked until it reaches it; one that passes
            // it names a new target, a failure of the old target's child.
            Node::AndSorted(_) => {
                let (mut node, mut target) = (0usize, self.inputs[0].pull(env)?);
                let mut queue: VecDeque<usize> = (1..self.inputs.len()).collect();
                while let Some(&child) = queue.front() {
                    let row = self.inputs[child].pull(env)?;
                    if row == target {
                        queue.pop_front();
                    } else if row > target {
                        self.failed_and(node);
                        (node, target) = (child, row);
                        queue = (0..self.inputs.len()).filter(|&c| c != child).collect();
                    }
                }
                Some(target)
            }
            Node::TextMatch { search, .. } => {
                while let Some(row) = self.inputs[0].pull(env) {
                    if env.text_matches(row, &search.argument) {
                        return Some(row);
                    }
                    super::trial::bump(&mut self.extra, "docsRejected");
                }
                None
            }
            Node::TextOr(_) => {
                if self.buffer.is_none() {
                    let mut met = Vec::new();
                    for input in &mut self.inputs {
                        while let Some(row) = input.pull(env) {
                            if self.seen.insert(row) {
                                met.push(row);
                            }
                        }
                    }
                    self.docs = met.len() as i64;
                    self.buffer = Some(env.text_or_order(met));
                }
                let row = self.buffer.as_ref().and_then(|b| b.get(self.pos).copied());
                self.pos += 1;
                row
            }
            Node::Or(_) => {
                while self.pos < self.inputs.len() {
                    match self.inputs[self.pos].pull(env) {
                        Some(row) => {
                            super::trial::bump(&mut self.extra, "dupsTested");
                            if self.seen.insert(row) {
                                if self.inputs[self.pos].holds(row) {
                                    self.held.insert(row);
                                }
                                return Some(row);
                            }
                            super::trial::bump(&mut self.extra, "dupsDropped");
                        }
                        None => self.pos += 1,
                    }
                }
                None
            }
            Node::Sort {
                limit,
                pattern,
                input,
                keeps_metadata,
                ..
            } => {
                if self.buffer.is_none() {
                    let mut all = Vec::new();
                    while let Some(row) = self.inputs[0].pull(env) {
                        all.push(row);
                    }
                    let keys = key_members(pattern, &all, env, |r| self.inputs[0].found(r));
                    sort_stats(
                        &mut self.extra,
                        pattern,
                        *limit,
                        input,
                        &all,
                        keys,
                        *keeps_metadata,
                        env,
                    );
                    if let Some(n) = limit {
                        all.truncate(*n as usize);
                    }
                    self.buffer = Some(all);
                }
                let row = self.buffer.as_ref()?.get(self.pos).copied();
                self.pos += 1;
                row
            }
            Node::Skip(n, _) => {
                while (self.pos as i64) < *n {
                    self.pos += 1;
                    self.inputs[0].pull(env)?;
                }
                self.inputs[0].pull(env)
            }
            Node::Limit(n, _) => {
                if self.returned >= *n {
                    return None;
                }
                self.inputs[0].pull(env)
            }
            Node::Projection { .. }
            | Node::ReturnKey(_)
            | Node::SortKeyGenerator(_)
            | Node::Subplan(_) => self.inputs[0].pull(env),
            Node::Eof(_) | Node::FastCount => None,
            Node::Express { index, value } => {
                if self.pos > 0 {
                    return None;
                }
                self.pos = 1;
                let field = index.key.keys().next()?;
                // Under the index's collation, as its keys are (RM-1037).
                let key = |v: &Bson| match &index.collation {
                    Some(c) => sort_key(&secantus_core::collation::comparison_key(v, c)),
                    None => sort_key(v),
                };
                let want = key(value);
                let row = env
                    .docs
                    .iter()
                    .position(|d| values_at(d, field).0.iter().any(|v| key(v) == want))?;
                self.keys = i64::from(index.clustered.is_none());
                self.docs = 1;
                Some(row)
            }
            Node::IdHack(value) => {
                if self.pos > 0 {
                    return None;
                }
                self.pos = 1;
                let row = id_row(value, env)?;
                self.keys = 1;
                self.docs = 1;
                Some(row)
            }
            Node::Count(input) => {
                if self.pos > 0 {
                    return None;
                }
                self.pos = 1;
                let (mut counted, mut skipped) = (0i64, 0i64);
                if matches!(**input, Node::FastCount) {
                    (counted, skipped) = fast_count(env.docs.len() as i64, env.skip, env.limit);
                } else {
                    while env.limit == 0 || counted < env.limit {
                        if self.inputs[0].pull(env).is_none() {
                            break;
                        }
                        if skipped < env.skip {
                            skipped += 1;
                        } else {
                            counted += 1;
                        }
                    }
                }
                self.extra.insert("nCounted", num(counted));
                self.extra.insert("nSkipped", num(skipped));
                None
            }
            Node::Update(_) => {
                if self.pos > 0 {
                    return None;
                }
                self.pos = 1;
                let (mut matched, mut modified) = (0i64, 0i64);
                let mut first = None;
                while let Some(row) = self.inputs[0].pull(env) {
                    matched += 1;
                    first.get_or_insert(row);
                    // mongod's explain does not apply the update: every
                    // matched document counts as one it would modify.
                    modified += 1;
                    if !env.multi {
                        break;
                    }
                }
                self.extra.insert("nMatched", num(matched));
                self.extra.insert("nWouldModify", num(modified));
                self.extra
                    .insert("nWouldUpsert", num(i64::from(env.upsert && matched == 0)));
                first.filter(|_| env.returns)
            }
            Node::Delete { .. } => {
                if self.pos > 0 {
                    return None;
                }
                self.pos = 1;
                let mut deleted = 0i64;
                let mut first = None;
                while let Some(row) = self.inputs[0].pull(env) {
                    deleted += 1;
                    first.get_or_insert(row);
                    if !env.multi {
                        break;
                    }
                }
                self.extra.insert("nWouldDelete", num(deleted));
                first.filter(|_| env.returns)
            }
            Node::ExpressWrite {
                index,
                value,
                delete,
            } => {
                if self.pos > 0 {
                    return None;
                }
                self.pos = 1;
                let want = sort_key(value);
                let row = env
                    .docs
                    .iter()
                    .position(|d| d.get("_id").is_some_and(|v| sort_key(v) == want));
                let found = i64::from(row.is_some());
                self.keys = if index.clustered.is_some() { 0 } else { found };
                self.docs = found;
                let modify = row.is_some() && !*delete;
                self.extra.insert("nWouldModify", num(i64::from(modify)));
                self.extra.insert("nWouldUpsert", 0_i32);
                self.extra
                    .insert("nWouldDelete", num(if *delete { found } else { 0 }));
                row.filter(|_| env.returns)
            }
        }
    }

    /// One more document the target's child had that another passed over.
    fn failed_and(&mut self, child: usize) {
        let key = format!("failedAnd_{child}");
        let n = self
            .extra
            .get(&key)
            .and_then(crate::util::as_i64)
            .unwrap_or(0);
        self.extra.insert(key, num(n + 1));
    }

    fn stats(&self) -> Stats {
        let mut extra = self.extra.clone();
        fixed_extra(self.node, &mut extra);
        let docs = fetched(self.node, self.returned, &mut extra).unwrap_or(self.docs);
        let mut work = None;
        if let (
            Node::GeoNear {
                index,
                sphere,
                scan_filter,
                ..
            },
            Some(near),
        ) = (self.node, &self.near)
        {
            let search = &near.0;
            let c = &search.counts;
            work = Some(WorkCounts {
                works: c.works,
                advanced: c.advanced,
                need_time: c.need_time,
                eof: c.eof,
                ..WorkCounts::default()
            });
            near_extra(
                index,
                *sphere,
                scan_filter.as_ref(),
                search,
                &near.2,
                &mut extra,
            );
        }
        let children: Vec<Stats> = self.inputs.iter().map(Run::stats).collect();
        // mongod's LimitStage passes each work of its input through and
        // answers one more, its EOF, once it has returned `n` (RM-714).
        if let (Node::Limit(n, _), Some(Stats { work: Some(cw), .. })) =
            (self.node, children.first())
        {
            let stopped = self.returned >= *n && !cw.eof;
            work = Some(WorkCounts {
                works: cw.works + i64::from(stopped),
                advanced: self.returned,
                need_time: cw.need_time,
                eof: stopped || cw.eof,
                saved: cw.saved,
                restored: cw.restored,
                ..WorkCounts::default()
            });
        }
        Stats {
            n_returned: self.returned,
            keys: self.keys,
            docs,
            extra,
            children,
            work,
        }
    }
}

/// A GEO_NEAR stage's `searchIntervals` (the rings it finished) and
/// `inputStages` (each ring's FETCH over its IXSCAN), as mongod 8.2.11
/// reports them.
fn near_extra(
    index: &IndexInfo,
    sphere: bool,
    scan_filter: Option<&Document>,
    search: &NearSearch<()>,
    others: &[Trailing],
    extra: &mut Document,
) {
    let rings = &search.counts.intervals;
    // A ring is listed from when it is buffered, the one being handed out
    // with what it has returned so far.
    let intervals: Vec<Bson> = rings
        .iter()
        .map(|i| {
            Bson::Document(bson::doc! {
                "minDistance": i.min,
                "maxDistance": i.max,
                "maxInclusive": i.inclusive_max,
                "nBuffered": num(i.buffered),
                "nReturned": num(i.returned),
            })
        })
        .collect();
    let mut stages: Vec<Bson> = rings
        .iter()
        .map(|i| {
            Bson::Document(ring_stages(
                index,
                sphere,
                scan_filter,
                search.counts.multikey,
                others,
                i,
            ))
        })
        .collect();
    extra.insert("searchIntervals", intervals);
    // mongod lists a stage's children as an array only when it has several:
    // a search of one ring has an `inputStage`.
    match stages.len() {
        0 => {}
        1 => {
            extra.insert("inputStage", stages.remove(0));
        }
        _ => {
            extra.insert("inputStages", stages);
        }
    }
}

fn common(out: &mut Document, n: i64, works: i64, advanced: i64, need_time: i64) {
    out.insert("nReturned", num(n));
    out.insert("executionTimeMillisEstimate", 0_i32);
    out.insert("works", num(works));
    out.insert("advanced", num(advanced));
    out.insert("needTime", num(need_time));
    out.insert("needYield", 0_i32);
    out.insert("saveState", 0_i32);
    out.insert("restoreState", 0_i32);
    out.insert("isEOF", 1_i32);
}

/// One ring's FETCH over its IXSCAN.
fn ring_stages(
    index: &IndexInfo,
    sphere: bool,
    scan_filter: Option<&Document>,
    multikey: bool,
    others: &[Trailing],
    ring: &IntervalCounts,
) -> Document {
    let s = &ring.scan;
    let mut scan = bson::doc! { "stage": "IXSCAN" };
    if let Some(f) = scan_filter {
        scan.insert("filter", f.clone());
    }
    common(&mut scan, s.advanced, s.works, s.advanced, s.need_time);
    scan.insert("keyPattern", index.key.clone());
    scan.insert("indexName", index.name.clone());
    // A `2d` index is multikey when a document has several entries, not
    // for the array a point is (`[x, y]`).
    scan.insert(
        "isMultiKey",
        if sphere {
            index.is_multikey()
        } else {
            multikey
        },
    );
    if sphere {
        let mut paths = Document::new();
        for (at, field) in index.key.keys().enumerate() {
            let list: Vec<Bson> = index
                .multikey_paths
                .get(at)
                .map(|p| p.iter().cloned().map(Bson::String).collect())
                .unwrap_or_default();
            paths.insert(field.clone(), list);
        }
        scan.insert("multiKeyPaths", paths);
    }
    scan.insert("isUnique", index.unique);
    scan.insert("isSparse", index.sparse);
    scan.insert("isPartial", index.partial.is_some());
    scan.insert("indexVersion", index.version);
    scan.insert("direction", "forward");
    let geo_at = index.geo.as_ref().map_or(0, |g| g.geo_at);
    let mut bounds = Document::new();
    for (at, (field, direction)) in index.fields().into_iter().enumerate() {
        let list: Vec<Bson> = if at == geo_at {
            geo_bounds(&ring.bounds)
        } else {
            // A `2d` ring scans every key of them and filters instead.
            let descending = direction < 0;
            match others.get(at) {
                Some(bound) if sphere => bound.render(descending),
                _ => Trailing::Full.render(descending),
            }
        };
        bounds.insert(field, list);
    }
    scan.insert("indexBounds", bounds);
    scan.insert("keysExamined", num(s.keys_examined));
    scan.insert("seeks", num(s.seeks));
    scan.insert("dupsTested", 0_i32);
    scan.insert("dupsDropped", 0_i32);
    let mut fetch = bson::doc! { "stage": "FETCH" };
    if !sphere {
        fetch.insert("filter", bson::doc! { "$TwoDPtInAnnulusExpression": true });
    }
    // The FETCH works as often as its scan; the last work finds the end.
    let fetch_need = s.works - ring.fetch_advanced - 1;
    common(
        &mut fetch,
        ring.fetch_advanced,
        s.works,
        ring.fetch_advanced,
        fetch_need,
    );
    fetch.insert("docsExamined", num(ring.docs));
    fetch.insert("alreadyHasObj", 0_i32);
    fetch.insert("inputStage", scan);
    fetch
}

/// A geo field's intervals as mongod prints them: a `2d` geohash as
/// `BinData(128, ...)`, a `2dsphere` cell as its integer.
fn geo_bounds(bounds: &FieldBounds) -> Vec<Bson> {
    match bounds {
        FieldBounds::Hashes(list) => list
            .iter()
            .map(|(lo, hi)| {
                Bson::String(format!(
                    "[BinData(128, {lo:016X}), BinData(128, {hi:016X})]"
                ))
            })
            .collect(),
        FieldBounds::Cells(list) => list
            .iter()
            .map(|(lo, hi)| Bson::String(format!("[{lo}, {hi}]")))
            .collect(),
        _ => vec![Bson::String("[MinKey, MaxKey]".into())],
    }
}

/// A fetching DISTINCT_SCAN reads the document of each key it returns:
/// that count, also put in its `docsExamined`. `None`: not such a stage.
pub(crate) fn fetched(node: &Node, returned: i64, extra: &mut Document) -> Option<i64> {
    match node {
        Node::DistinctScan(_, _, true) => {
            extra.insert("docsExamined", num(returned));
            Some(returned)
        }
        _ => None,
    }
}

/// What a SORT of index keys (`type: "default"`, below the FETCH) holds
/// of each document it sorts, as mongod's working-set member does: its
/// sort key's values, under `pattern`, and the values of the index key it
/// was found at. `found`: the scan below that returned a row, and that
/// key. `None`: some row has no such key, a sort of documents.
/// Whether `db.coll` is clustered: its rows' RecordIds are `_id` KeyStrings.
pub(crate) fn is_clustered(storage: &dyn crate::storage::Storage, db: &str, coll: &str) -> bool {
    storage
        .get_collection_options(db, coll)
        .is_ok_and(|o| o.contains_key("clusteredIndex"))
}

/// The RecordId row `row` of `env` stands for: its place, or for a clustered
/// collection the KeyString of its `_id` as mongod's `keyForObj` makes it.
fn record_id_of(env: &Env, row: usize) -> RecordId {
    use secantus_core::keystring::{Builder, Ordering, Version};
    if env.clustered {
        let id = env.docs[row].get("_id").cloned().unwrap_or(Bson::Null);
        let mut b = Builder::new(Version::V1, Ordering::all_ascending());
        let appended = match env.collation {
            Some(c) => b.append_bson_element_with(
                &id,
                Some(&|s: &str| secantus_core::collation::sort_key(s, c)),
            ),
            None => b.append_bson_element(&id),
        };
        if appended.is_ok() {
            return RecordId::Bytes(b.buffer().to_vec());
        }
    }
    RecordId::Long(row as i64 + 1)
}

pub(crate) fn key_members<'s>(
    pattern: &Document,
    rows: &[usize],
    env: &Env,
    found: impl Fn(usize) -> Option<(&'s IxScan, &'s [Vec<u8>])>,
) -> Option<Vec<KeyMember>> {
    rows.iter()
        .map(|&row| {
            let (ix, key) = found(row)?;
            let fields = ix.index.fields();
            let collation = ix.index.collation.as_ref();
            // The value each key part was built from: of an array's
            // elements, the one the entry holds.
            let values: Vec<Bson> = fields
                .iter()
                .zip(key)
                .enumerate()
                .map(|(pos, ((field, dir), part))| {
                    let (values, _) = if ix.index.is_hashed(pos) {
                        (vec![hashed_key(&ix.index, field, &env.docs[row])], vec![])
                    } else {
                        values_at(&env.docs[row], field)
                    };
                    let reversed = (*dir < 0) != ix.backward;
                    values
                        .iter()
                        .find(|v| directed(v, reversed, collation) == *part)
                        .or(values.first())
                        .cloned()
                        .unwrap_or(Bson::Null)
                })
                .collect();
            let sort_key: Vec<Bson> = pattern
                .iter()
                .map(|(field, _)| {
                    fields
                        .iter()
                        .position(|(f, _)| f == field)
                        .map_or(Bson::Null, |at| values[at].clone())
                })
                .collect();
            Some(KeyMember {
                sort_key,
                index_key: values,
                key_pattern: ix.index.key.clone(),
                index: ix.index.name.clone(),
                // The rows are the collection's documents in the order
                // they are stored: each one's place stands for its
                // RecordId, which moves only what a spilled run
                // compresses to (RM-556). A clustered collection's is the
                // KeyString of `_id`, whose length is in the member's size.
                rid: record_id_of(env, row),
            })
        })
        .collect()
}

/// One member of a SORT of index keys, as its sorter holds it: its sort
/// key's values, and the index entry it was found at.
pub(crate) struct KeyMember {
    sort_key: Vec<Bson>,
    index_key: Vec<Bson>,
    key_pattern: Document,
    index: String,
    rid: RecordId,
}

/// A `SORT`'s memory and spill counters (RM-315): the rows it sorts, run
/// through the sorter its budget holds, as mongod's executes it. `keys`:
/// a SORT of index keys' members, counted as its sorter counts them
/// (RM-476), not the documents behind them. `keeps_metadata`: a `default`
/// sort of documents, which holds each as the working-set member it was
/// read in (RM-577).
#[allow(clippy::too_many_arguments)]
pub(crate) fn sort_stats(
    extra: &mut Document,
    pattern: &Document,
    limit: Option<i64>,
    input: &Node,
    rows: &[usize],
    keys: Option<Vec<KeyMember>>,
    keeps_metadata: bool,
    env: &Env,
) -> Option<usize> {
    // A sort by the text score sorts by a number the document's size does
    // not hold.
    let (scored, by_score) = crate::text::sort_by_score(pattern);
    let clause = by_score.then(|| super::node::scored_by(input)).flatten();
    let pattern = if clause.is_some() { &scored } else { pattern };
    if !crate::explain::order::plain_sort(pattern) {
        return None;
    }
    let top = limit.and_then(|n| usize::try_from(n).ok());
    if let (
        Some(members),
        Node::Projection {
            name: "PROJECTION_COVERED",
            spec,
            ..
        },
    ) = (&keys, input)
    {
        // A covered projection below the sort: it sorts the documents the
        // projection built of the keys, OWNED_OBJ members (RM-473).
        let members: Vec<_> = members
            .iter()
            .map(|m| secantus_core::sorter::OwnedObjMember {
                sort_key: m.sort_key.clone(),
                doc: secantus_core::projection::covered_document(
                    &m.key_pattern,
                    &m.index_key,
                    spec,
                ),
            })
            .collect();
        let (ran, report) = secantus_core::memlimit::captured(|| {
            let _disk = secantus_core::memlimit::allow_disk_use(true);
            secantus_core::sorter::sort_owned_objs(
                members,
                &descending(pattern),
                secantus_core::memlimit::budgets().sort,
                top.filter(|&k| k > 0),
            )
        });
        if ran.is_ok() {
            sort_extra(extra, &report);
        }
        return None;
    }
    if let Some(members) = keys {
        // In the order they came, each index's id its place among those
        // registered, as execution's sort takes them (RM-475).
        let mut registered: Vec<&str> = Vec::new();
        let members: Vec<_> = members
            .iter()
            .map(|m| {
                let index_id = registered
                    .iter()
                    .position(|n| *n == m.index)
                    .unwrap_or_else(|| {
                        registered.push(&m.index);
                        registered.len() - 1
                    });
                secantus_core::sorter::IndexKeyMember {
                    sort_key: m.sort_key.clone(),
                    key_pattern: &m.key_pattern,
                    index_key: m.index_key.clone(),
                    index_id: index_id as u32,
                    rid: m.rid.clone(),
                }
            })
            .collect();
        let descending = descending(pattern);
        let budget = secantus_core::memlimit::budgets().sort;
        let (ran, report) = secantus_core::memlimit::captured(|| {
            let _disk = secantus_core::memlimit::allow_disk_use(true);
            secantus_core::sorter::sort_index_keys(
                members,
                &descending,
                budget,
                top.filter(|&k| k > 0),
            )
        });
        if ran.is_ok() {
            sort_extra(extra, &report);
        }
        return None;
    }
    let member = keeps_metadata && !matches!(input, Node::Projection { .. });
    if member && clause.is_some() {
        // A `default` sort of the documents read: RID_AND_OBJ members, each
        // row's place standing for its RecordId, as `key_members`' do.
        let docs = rows
            .iter()
            .map(|&r| {
                let mut doc = env.docs[r].clone();
                if let Some(score) = clause.as_ref().and_then(|c| c.score(&doc)) {
                    doc.insert(crate::text::SCORE, score);
                }
                (doc, record_id_of(env, r))
            })
            .collect();
        let (ran, report) = secantus_core::memlimit::captured(|| {
            let _disk = secantus_core::memlimit::allow_disk_use(true);
            secantus_core::sorter::sort_rid_objs(
                docs,
                pattern,
                clause.is_some().then_some(crate::text::SCORE),
                secantus_core::memlimit::budgets().sort,
                top.filter(|&k| k > 0),
            )
        });
        if ran.is_ok() {
            sort_extra(extra, &report);
        }
        return None;
    }
    let sort = |spills: bool| {
        secantus_core::memlimit::captured(|| {
            let _disk = secantus_core::memlimit::allow_disk_use(spills);
            sort_each(pattern, top, member, rows, input, env)
        })
    };
    let (sorted, report) = sort(true);
    if sorted.is_ok() {
        sort_extra(extra, &report);
    }
    if secantus_core::memlimit::disk_allowed() {
        return None;
    }
    sort(false).0.err()
}

/// Sort `rows` as the query layer's sort by `pattern` does, each document
/// taken as it is come to: past what a sort may hold it is on disk. The place
/// of the row it failed at, if it did.
fn sort_each(
    pattern: &Document,
    top: Option<usize>,
    member: bool,
    rows: &[usize],
    input: &Node,
    env: &Env,
) -> Result<(), usize> {
    let sort = secantus_core::pulled::Sort::of_query(pattern, top, member).map_err(|_| 0_usize)?;
    let compare = |a: &[Bson], b: &[Bson]| sort.compare(a, b);
    let mut sorting = secantus_core::pulled::Sorting::new(&sort, &compare);
    let mut at = 0_usize;
    for some in rows.chunks(500) {
        let mut read = env
            .whole
            .and_then(|whole| whole.read(some))
            .map(Vec::into_iter);
        for &row in some {
            let doc = match read.as_mut().and_then(Iterator::next) {
                Some(doc) => std::borrow::Cow::Owned(doc),
                None => std::borrow::Cow::Borrowed(&env.docs[row]),
            };
            let added = match input {
                _ if member => sorting.add_member(&doc, &record_id_of(env, row)),
                Node::Projection { spec, .. } => {
                    secantus_core::projection::apply_projection(&doc, spec, env.query)
                        .and_then(|doc| sorting.add(vec![doc], None))
                }
                _ => sorting.add(vec![doc.into_owned()], None),
            };
            added.map_err(|_| at)?;
            at += 1;
        }
    }
    sorting.finish().map(|_| ()).map_err(|_| rows.len())
}

/// Each sort field's direction: descending or not.
fn descending(pattern: &Document) -> Vec<bool> {
    pattern
        .values()
        .map(|dir| crate::util::as_i64(dir).unwrap_or(1) < 0)
        .collect()
}

/// A `SORT`'s memory and spill counters from what its sorter reported.
pub(crate) fn sort_extra(extra: &mut Document, report: &secantus_core::memlimit::SpillReport) {
    // `appendNumber`: an int32 while the count fits (measured 8.2.11, the
    // trial's SORT in `allPlansExecution`).
    extra.insert("totalDataSizeSorted", num(report.sort_total_data_size));
    extra.insert("usedDisk", report.sort_spills > 0);
    extra.insert("spills", num(report.sort_spills));
    extra.insert("spilledRecords", num(report.sort_spilled_records));
    extra.insert("spilledBytes", num(report.sort_spilled_bytes));
    extra.insert(
        "spilledDataStorageSize",
        num(report.sort_spilled_data_storage_size),
    );
}

/// The counters a stage reports whatever it read.
pub(crate) fn fixed_extra(node: &Node, extra: &mut Document) {
    match node {
        Node::TextMatch { .. } => {
            if !extra.contains_key("docsRejected") {
                extra.insert("docsRejected", 0_i32);
            }
        }
        Node::Sort { .. } | Node::TextOr(_) => {
            if !extra.contains_key("usedDisk") {
                extra.insert("usedDisk", false);
                extra.insert("spills", 0_i32);
                extra.insert("spilledRecords", 0_i32);
                extra.insert("spilledBytes", 0_i32);
                extra.insert("spilledDataStorageSize", 0_i32);
            }
        }
        // `OrStats`, and `MergeSortStats`: zero when it tests for none.
        Node::Or(_) | Node::SortMerge { .. } => {
            for key in ["dupsTested", "dupsDropped"] {
                if !extra.contains_key(key) {
                    extra.insert(key, 0_i32);
                }
            }
        }
        Node::DistinctScan(..) => {
            extra.insert("docsExamined", 0_i32);
            extra.insert("chunkSkips", 0_i32);
            extra.insert("orphanChunkSkips", 0_i32);
        }
        _ => {}
    }
}

/// The document whose `_id` is `value`.
pub(crate) fn id_row(value: &Bson, env: &Env) -> Option<usize> {
    let want = sort_key(value);
    env.docs
        .iter()
        .position(|d| d.get("_id").is_some_and(|v| sort_key(v) == want))
}

/// What a count that reads no documents reports: `(counted, skipped)`.
fn fast_count(total: i64, skip: i64, limit: i64) -> (i64, i64) {
    // The skip asked for, past the collection's end or not
    // (`RecordStoreFastCountStage`; measured 8.2.11).
    let skipped = skip;
    let mut counted = (total - skipped).max(0);
    if limit > 0 {
        counted = counted.min(limit);
    }
    (counted, skipped)
}

/// What a count of a collection of `total` documents ran, reading none.
pub(crate) fn fast_count_run(total: i64, skip: i64, limit: i64) -> Stats {
    let (counted, skipped) = fast_count(total, skip, limit);
    let mut extra = Document::new();
    extra.insert("nCounted", num(counted));
    extra.insert("nSkipped", num(skipped));
    Stats {
        extra,
        work: Some(WorkCounts {
            works: 1,
            eof: true,
            ..WorkCounts::default()
        }),
        ..Stats::default()
    }
}

/// The documents a plan returns, in the order it returns them.
pub(crate) fn rows(plan: &Node, env: &Env) -> Vec<usize> {
    let mut root = Run::new(plan, env);
    std::iter::from_fn(|| root.pull(env)).collect()
}

/// Run the plan to completion and report what each stage counted. `tried`:
/// the works the plan's trial took, 0 where it had none.
pub(crate) fn run(plan: &Node, env: &Env, tried: i64) -> Stats {
    if let Some(stats) = super::trial::commanded(plan, env, tried) {
        return stats;
    }
    let mut root = Run::new(plan, env);
    if matches!(plan, Node::FastCount) {
        let (counted, skipped) = fast_count(env.docs.len() as i64, env.skip, env.limit);
        root.extra.insert("nCounted", num(counted));
        root.extra.insert("nSkipped", num(skipped));
    }
    while root.pull(env).is_some() {}
    let mut stats = root.stats();
    if matches!(plan, Node::FastCount) {
        stats.work = Some(WorkCounts {
            works: 1,
            eof: true,
            ..WorkCounts::default()
        });
    }
    if let Some(worked) = super::trial::worked_through(plan, env, tried) {
        graft_work(&mut stats, &worked);
    }
    over_geo_near(plan, env, &mut stats);
    stats
}

/// The work of a COUNT, UPDATE or DELETE over a `$near`'s GEO_NEAR, which
/// [`super::trial::commanded`] cannot step (RM-984). mongod 8.2.11 works the
/// command once per work of its input, a NEED_TIME for each but the one that
/// ends it, plus the document a findAndModify returns; a write saves and
/// restores its input around each document it writes, a BATCHED_DELETE's
/// explain commits no batch.
fn over_geo_near(plan: &Node, env: &Env, stats: &mut Stats) {
    let input = match plan {
        Node::Count(input) | Node::Update(input) | Node::Delete { input, .. } => input,
        _ => return,
    };
    if !matches!(input.as_ref(), Node::GeoNear { .. }) || stats.work.is_some() {
        return;
    }
    let Some(child) = stats.children.first_mut() else {
        return;
    };
    let Some(read) = child.work else {
        return;
    };
    let returned = i64::from(matches!(plan, Node::Update(_) | Node::Delete { .. }) && env.returns);
    let returned = returned.min(child.n_returned);
    stats.work = Some(WorkCounts {
        works: read.works + returned,
        advanced: returned,
        need_time: (read.works - 1).max(0),
        eof: true,
        ..WorkCounts::default()
    });
    if !matches!(plan, Node::Count(_) | Node::Delete { batched: true, .. }) {
        let wrote = child.n_returned;
        super::stream::yielded(
            child,
            super::stream::Yields {
                saved: wrote,
                restored: wrote,
            },
        );
        ring_yields(&mut child.extra);
    }
}

/// A yield reaches each ring a GEO_NEAR has opened, so a ring's FETCH and
/// IXSCAN save and restore once for each document written from it and the
/// rings after it (mongod 8.2.11, a multi-update over 25 rings).
fn ring_yields(extra: &mut Document) {
    let returned: Vec<i64> = match extra.get_array("searchIntervals") {
        Ok(rings) => rings
            .iter()
            .map(|r| {
                r.as_document()
                    .and_then(|d| d.get("nReturned"))
                    .and_then(bson_i64)
                    .unwrap_or(0)
            })
            .collect(),
        Err(_) => return,
    };
    let mut after: Vec<i64> = returned.clone();
    for i in (0..after.len().saturating_sub(1)).rev() {
        after[i] += after[i + 1];
    }
    fn set(stage: &mut Document, n: i64) {
        for key in ["saveState", "restoreState"] {
            if stage.contains_key(key) {
                stage.insert(key, num(n));
            }
        }
        if let Ok(input) = stage.get_document_mut("inputStage") {
            set(input, n);
        }
    }
    if let Ok(stage) = extra.get_document_mut("inputStage") {
        set(stage, after.first().copied().unwrap_or(0));
    } else if let Ok(stages) = extra.get_array_mut("inputStages") {
        for (stage, n) in stages.iter_mut().zip(after) {
            if let Bson::Document(stage) = stage {
                set(stage, n);
            }
        }
    }
}

fn bson_i64(b: &Bson) -> Option<i64> {
    match b {
        Bson::Int32(n) => Some(i64::from(*n)),
        Bson::Int64(n) => Some(*n),
        _ => None,
    }
}

/// [`run`], with what the plan had examined, `(keys, docs)`, as it
/// returned each of its documents: where a batch that ends at that
/// document stops counting, as mongod's executor stops working when the
/// batch is full (RM-708).
pub(crate) fn run_marks(plan: &Node, env: &Env) -> (Vec<(i64, i64)>, Stats) {
    let mut root = Run::new(plan, env);
    let mut marks = Vec::new();
    while root.pull(env).is_some() {
        marks.push(root.stats().totals());
    }
    (marks, root.stats())
}

/// Each stage's work accounting from `worked`, a tree of the same plan.
fn graft_work(stats: &mut Stats, worked: &Stats) {
    if worked.work.is_some() || stats.work.is_none() {
        stats.work = worked.work;
    }
    if stats.children.len() == worked.children.len() {
        for (s, w) in stats.children.iter_mut().zip(&worked.children) {
            graft_work(s, w);
        }
    }
}

#[cfg(test)]
mod clustered_tests {
    use super::*;
    use crate::explain::node::RidRange;
    use bson::doc;

    fn env(docs: &[Document]) -> Env<'_> {
        Env {
            ends: (None, None),
            rids: None,
            whole: None,
            failed: None,
            docs,
            collation: None,
            skip: 0,
            limit: 0,
            multi: true,
            upsert: false,
            returns: false,
            upsert_returns: false,
            known: None,
            query: None,
            clustered: true,
            vars: None,
        }
    }

    fn range(min: i32, min_incl: bool, max: i32, max_incl: bool) -> RidRange {
        RidRange {
            keyed: Default::default(),
            min: Bson::Int32(min),
            min_incl,
            max: Bson::Int32(max),
            max_incl,
        }
    }

    /// The `_id`s a scan reads of the table 1..5 (stored out of order), and
    /// how many are in the range: mongod 8.2.11 (2026-11-26) seeks to the
    /// start, which no record before counts for, and reads the first record
    /// past the end (`[2, 5)` of five documents examines 4, `[3, 3]` 2,
    /// `$gt: 4` 1, `$gt: 5` none, backward `$gt: 1` 4).
    fn read(r: &RidRange, backward: bool) -> (Vec<i32>, usize) {
        let docs: Vec<Document> = [3, 1, 5, 2, 4].map(|i| doc! {"_id": i}).to_vec();
        let (rows, inside) = clustered_reads(r, backward, &env(&docs));
        let ids = rows
            .iter()
            .map(|&row| docs[row].get_i32("_id").unwrap())
            .collect();
        (ids, inside)
    }

    #[test]
    fn a_scan_reads_the_first_record_past_its_end() {
        assert_eq!(
            read(&range(2, true, 5, false), false),
            (vec![2, 3, 4, 5], 3)
        );
        assert_eq!(read(&range(3, true, 3, true), false), (vec![3, 4], 1));
        assert_eq!(read(&range(1, true, 3, true), false), (vec![1, 2, 3, 4], 3));
    }

    #[test]
    fn a_scan_seeks_past_an_exclusive_start() {
        assert_eq!(read(&range(4, false, 9, true), false), (vec![5], 1));
        assert_eq!(read(&range(5, false, 9, true), false), (vec![], 0));
    }

    #[test]
    fn a_backward_scan_starts_at_the_end_and_stops_below_the_start() {
        assert_eq!(
            read(&range(1, false, 9, true), true),
            (vec![5, 4, 3, 2, 1], 4)
        );
        assert_eq!(read(&range(2, true, 4, false), true), (vec![3, 2, 1], 2));
    }

    #[test]
    fn an_empty_range_reads_one_record() {
        assert_eq!(read(&range(5, false, 5, false), false), (vec![], 0));
        assert_eq!(read(&range(3, true, 2, true), false), (vec![3], 0));
    }
}
