//! A secondary index's entries in its table: one WiredTiger table per index
//! (`index-<UUID>`, `key_format=u,value_format=u`), each entry keyed by the
//! index key of its values ([`secantus_core::index_key`]) with the record id
//! after it, and holding the key's type note as its value (empty when every
//! type is the default one).
//!
//! Which values a document contributes (multikey expansion, sparse, partial
//! filters) is decided elsewhere (`index_key_values_c`); this module only
//! turns them into entries.

use std::collections::HashMap;

use bson::{Bson, Document};
use secantus_core::collation::Collation;
use secantus_core::engine_text::EngineText;
use secantus_core::index_key::{self, Directions, Edge, KeyError, KeyVersion, KeyWriter};
use secantus_core::order::BinDataOrder;
use secantus_core::recordid::RecordId;

use crate::{Result, StorageError};

/// An index entry, ready for its table: the key (index key and record id) and
/// the value (type note).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct EntryKey {
    pub key: Vec<u8>,
    pub note: Vec<u8>,
}

/// How a document's entries in one index change with an update.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct EntryChanges<'a> {
    /// Entries whose key the document had not.
    pub added: Vec<&'a EntryKey>,
    /// Entries whose key stays and whose type note changes: a value that
    /// changed its type and not its place in the order (`1.0` to `1`).
    pub retyped: Vec<&'a EntryKey>,
    /// Entries whose key the document has no longer.
    pub removed: Vec<&'a EntryKey>,
}

/// What changes between a document's `old` entries in an index and its `new`
/// ones. The key alone says whether an entry stays: the table holds one entry
/// a key, so an entry removed because its note changed takes the new one with
/// it. Of several with one key (`[1, 1.0]`) the first is the entry, as an
/// insert writes them.
pub(crate) fn entry_changes<'a>(old: &'a [EntryKey], new: &'a [EntryKey]) -> EntryChanges<'a> {
    fn by_key(entries: &[EntryKey]) -> HashMap<&[u8], &EntryKey> {
        let mut out = HashMap::with_capacity(entries.len());
        for e in entries {
            out.entry(e.key.as_slice()).or_insert(e);
        }
        out
    }
    let (had, has) = (by_key(old), by_key(new));
    let mut out = EntryChanges::default();
    for (key, entry) in &has {
        match had.get(key) {
            None => out.added.push(entry),
            Some(before) if before.note != entry.note => out.retyped.push(entry),
            Some(_) => {}
        }
    }
    out.removed.extend(
        had.iter()
            .filter(|(k, _)| !has.contains_key(*k))
            .map(|(_, e)| *e),
    );
    out
}

/// An `_id_` entry: the index key of `_id` alone as the key, and as the value
/// the record id followed by the type note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IdEntry {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
}

/// How an index's values become key bytes.
#[derive(Clone)]
pub(crate) struct KeyShape {
    dirs: Vec<i32>,
    directions: Directions,
    collation: Option<Collation>,
    /// PostgreSQL's order for `bytea` (the bytes, a shorter one first, then
    /// the subtype) where mongod orders BinData by length first: a
    /// BinData value is keyed as the text that orders so.
    bytes_order: bool,
    /// The collection is clustered: an entry ends in the record id as the
    /// key bytes of `_id`, not a number.
    clustered: bool,
    /// Key slots whose strings are never put through the collation (a
    /// wildcard index's `$_path`).
    uncollated: Vec<usize>,
    version: KeyVersion,
}

/// The key format of an index: its spec's `v`, 2 when it has none.
pub(crate) fn key_version(opts: &Document) -> KeyVersion {
    match opts.get("v").and_then(|v| match v {
        Bson::Int32(n) => Some(i64::from(*n)),
        Bson::Int64(n) => Some(*n),
        Bson::Double(f) => Some(*f as i64),
        _ => None,
    }) {
        Some(1) => KeyVersion::One,
        _ => KeyVersion::Two,
    }
}

fn unsupported(e: KeyError) -> StorageError {
    match e {
        // The code mongod gives it, in an update as an executor's error.
        KeyError::DecimalInVersionOne => StorageError::QueryError {
            code: 12,
            errmsg: e.to_string(),
            exec: true,
        },
        _ => StorageError::UnsupportedValue,
    }
}

impl KeyShape {
    pub fn new(key_spec: &Document, collation: Option<Collation>, order: BinDataOrder) -> Self {
        let dirs: Vec<i32> = key_spec
            .values()
            .map(|d| match d {
                Bson::Int32(n) => *n,
                Bson::Int64(n) => *n as i32,
                Bson::Double(f) => *f as i32,
                _ => 1,
            })
            .collect();
        KeyShape {
            directions: Directions::new(&dirs),
            dirs,
            collation,
            bytes_order: order == BinDataOrder::Bytes,
            clustered: false,
            uncollated: Vec::new(),
            version: KeyVersion::Two,
        }
    }

    /// This shape for an index of key format `version`.
    pub fn version(mut self, version: KeyVersion) -> Self {
        self.version = version;
        self
    }

    /// This shape with the strings of key slot `at` kept out of the
    /// collation too.
    pub fn uncollated_at(mut self, at: usize) -> Self {
        self.uncollated.push(at);
        self
    }

    /// This shape for a wildcard index, whose `$**` field at `at` is two
    /// key slots: `$_path`, always ascending and never collated, then the
    /// value under it in the field's direction.
    pub fn wildcard_at(mut self, at: usize) -> Self {
        self.dirs.insert(at, 1);
        self.directions = Directions::new(&self.dirs);
        self.uncollated.push(at);
        self
    }

    /// This shape for the entries of a clustered collection's index.
    pub fn clustered(mut self, clustered: bool) -> Self {
        self.clustered = clustered;
        self
    }

    /// Whether BinData values are keyed as `bytea`-ordered text (see
    /// `bytes_order`): such an index holds them under the string type byte.
    pub fn bytes_order(&self) -> bool {
        self.bytes_order
    }

    /// Each key field's direction, `1` or `-1`.
    pub fn dirs(&self) -> &[i32] {
        &self.dirs
    }

    fn writer(&self) -> KeyWriter {
        KeyWriter::new(self.version, self.directions)
    }

    fn put(&self, w: &mut KeyWriter, slot: usize, v: &Bson) -> Result<()> {
        let mapped;
        let v = if self.bytes_order && has_binary(v) {
            mapped = bytes_ordered(v);
            &mapped
        } else {
            v
        };
        let collation = self
            .collation
            .as_ref()
            .filter(|_| !self.uncollated.contains(&slot));
        w.field(v, &EngineText::collated(collation))
            .map_err(unsupported)
    }

    /// A key of `values`, all of them collated where the index is.
    fn key_of(&self, values: &[Bson]) -> Result<KeyWriter> {
        let mut w = self.writer();
        for v in values {
            self.put(&mut w, usize::MAX, v)?;
        }
        Ok(w)
    }

    /// The entry for `values` held by `rid`.
    pub fn entry(&self, values: &[Bson], rid: &RecordId) -> Result<EntryKey> {
        let mut w = self.writer();
        for (slot, v) in values.iter().enumerate() {
            self.put(&mut w, slot, v)?;
        }
        let (key, note) = match rid {
            RecordId::Long(n) => w.finish_with_number(*n),
            RecordId::Bytes(k) => w.finish_with_bytes(k),
        }
        .map_err(unsupported)?;
        Ok(EntryKey { key, note })
    }

    /// The `_id_` entry of document `id` held by `rid` (see [`IdEntry`]).
    pub fn id_entry(&self, id: &Bson, rid: i64) -> Result<IdEntry> {
        let e = self.entry(std::slice::from_ref(id), &RecordId::Long(rid))?;
        let (fields, _) = index_key::split_number_id(&e.key).map_err(unsupported)?;
        let at = fields.len();
        let mut key = e.key;
        let mut value = key.split_off(at);
        value.extend_from_slice(&e.note);
        Ok(IdEntry { key, value })
    }

    /// The `_id_` key of document `id`: what a lookup of it seeks.
    pub fn id_key(&self, id: &Bson) -> Result<Vec<u8>> {
        self.exact(std::slice::from_ref(id))
    }

    fn read(&self, key: &[u8], note: &[u8]) -> std::result::Result<Vec<Bson>, KeyError> {
        index_key::read_fields(key, self.version, self.directions, note, &EngineText::PLAIN)
    }

    /// An `_id_` entry's `_id` and record id.
    pub fn decode_id(&self, key: &[u8], value: &[u8]) -> Result<(Bson, i64)> {
        let bad = |e: KeyError| StorageError::Internal(format!("an _id index entry: {e}"));
        let (rid, used) = index_key::read_number_id(value).map_err(bad)?;
        let mut values = self.read(key, &value[used..]).map_err(bad)?;
        if values.len() != 1 {
            return Err(bad(KeyError::Malformed("not one value")));
        }
        Ok((values.remove(0), rid))
    }

    /// The bytes every entry of `values` starts with, end byte included and
    /// no record id: a seek for the first of them, and the prefix the rest
    /// share.
    pub fn exact(&self, values: &[Bson]) -> Result<Vec<u8>> {
        Ok(self.key_of(values)?.finish(Edge::Exact).0)
    }

    /// The values alone, no end byte: what every entry of those values, and
    /// of any longer key that starts with them, starts with.
    pub fn prefix(&self, values: &[Bson]) -> Result<Vec<u8>> {
        Ok(self.key_of(values)?.fields().to_vec())
    }

    /// A seek key for `values`: before every entry that starts with them, or
    /// after every one.
    pub fn seek(&self, values: &[Bson], after: bool) -> Result<Vec<u8>> {
        let edge = if after { Edge::After } else { Edge::Before };
        Ok(self.key_of(values)?.finish(edge).0)
    }

    /// The bytes of `v` as the key field at `pos` holds it (inverted when
    /// that field is descending), with no end byte.
    pub fn field_bytes(&self, pos: usize, v: &Bson) -> Result<Vec<u8>> {
        let down = self.dirs.get(pos).is_some_and(|d| *d < 0) && pos < 32;
        let mut w = KeyWriter::new(self.version, Directions::new(&[if down { -1 } else { 1 }]));
        self.put(&mut w, usize::MAX, v)?;
        Ok(w.fields().to_vec())
    }

    /// An entry's values and record id.
    pub fn decode(&self, key: &[u8], note: &[u8]) -> Result<(Vec<Bson>, RecordId)> {
        let bad = |e: KeyError| StorageError::Internal(format!("an index entry: {e}"));
        let (fields, rid) = split_entry(key, self.clustered).map_err(bad)?;
        Ok((self.read(fields, note).map_err(bad)?, rid))
    }
}

/// The record id an `_id_` entry's value starts with.
pub(crate) fn id_entry_rid(value: &[u8]) -> Option<i64> {
    index_key::read_number_id(value).ok().map(|(rid, _)| rid)
}

fn split_entry(key: &[u8], clustered: bool) -> std::result::Result<(&[u8], RecordId), KeyError> {
    if clustered {
        index_key::split_bytes_id(key).map(|(f, rid)| (f, RecordId::Bytes(rid.to_vec())))
    } else {
        index_key::split_number_id(key).map(|(f, rid)| (f, RecordId::Long(rid)))
    }
}

/// The record id at the end of an entry's key.
pub(crate) fn entry_rid(key: &[u8], clustered: bool) -> Option<RecordId> {
    split_entry(key, clustered).ok().map(|(_, rid)| rid)
}

/// An entry's key without its record id: its values and the end byte.
pub(crate) fn entry_prefix(key: &[u8], clustered: bool) -> Option<&[u8]> {
    if clustered {
        index_key::split_bytes_id(key).ok().map(|(f, _)| f)
    } else {
        index_key::split_number_id(key).ok().map(|(f, _)| f)
    }
}

fn has_binary(v: &Bson) -> bool {
    match v {
        Bson::Binary(_) => true,
        Bson::Array(a) => a.iter().any(has_binary),
        Bson::Document(d) => d.values().any(has_binary),
        _ => false,
    }
}

/// `v` with each BinData value replaced by text that orders as PostgreSQL
/// orders `bytea`: the bytes in hex, then a separator that sorts before
/// every hex digit (so a shorter value comes first), then the subtype.
fn bytes_ordered(v: &Bson) -> Bson {
    match v {
        Bson::Binary(b) => {
            let mut s = String::with_capacity(b.bytes.len() * 2 + 4);
            for byte in &b.bytes {
                s.push_str(&format!("{byte:02x}"));
            }
            s.push('\u{1}');
            s.push_str(&format!("{:02x}", u8::from(b.subtype)));
            Bson::String(s)
        }
        Bson::Array(a) => Bson::Array(a.iter().map(bytes_ordered).collect()),
        Bson::Document(d) => Bson::Document(
            d.iter()
                .map(|(k, x)| (k.clone(), bytes_ordered(x)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;
    use secantus_core::collation;

    #[test]
    fn an_entry_is_the_index_key_then_the_record_id() {
        let shape = KeyShape::new(&doc! {"a": 1, "b": -1}, None, BinDataOrder::Mongod);
        let e = shape
            .entry(
                &[Bson::Int32(1), Bson::String("x".into())],
                &RecordId::Long(7),
            )
            .unwrap();
        let mut w = KeyWriter::new(KeyVersion::Two, Directions::new(&[1, -1]));
        w.field(&Bson::Int32(1), &EngineText::PLAIN).unwrap();
        w.field(&Bson::String("x".into()), &EngineText::PLAIN)
            .unwrap();
        let (key, note) = w.finish_with_number(7).unwrap();
        assert_eq!((&e.key, &e.note), (&key, &note));
        assert_eq!(entry_rid(&e.key, false), Some(RecordId::Long(7)));
        let (values, rid) = shape.decode(&e.key, &e.note).unwrap();
        assert_eq!(values, vec![Bson::Int32(1), Bson::String("x".into())]);
        assert_eq!(rid, RecordId::Long(7));
    }

    #[test]
    fn an_id_entry_holds_the_record_id_in_its_value() {
        let shape = KeyShape::new(&doc! {"_id": 1}, None, BinDataOrder::Mongod);
        let id = Bson::Double(0.5);
        let e = shape.id_entry(&id, 7).unwrap();
        assert_eq!(e.key, shape.id_key(&id).unwrap());
        assert_eq!(id_entry_rid(&e.value), Some(7));
        let (back, rid) = shape.decode_id(&e.key, &e.value).unwrap();
        assert_eq!((back, rid), (id, 7));
    }

    #[test]
    fn exact_is_the_prefix_of_every_entry_of_those_values() {
        let shape = KeyShape::new(&doc! {"a": 1}, None, BinDataOrder::Mongod);
        let exact = shape.exact(&[Bson::Int32(5)]).unwrap();
        for rid in [1, 300, i64::MAX] {
            let e = shape
                .entry(&[Bson::Int32(5)], &RecordId::Long(rid))
                .unwrap();
            assert!(e.key.starts_with(&exact));
        }
        let other = shape.entry(&[Bson::Int32(6)], &RecordId::Long(1)).unwrap();
        assert!(!other.key.starts_with(&exact));
        assert!(shape.seek(&[Bson::Int32(5)], false).unwrap() < exact);
        assert!(shape.seek(&[Bson::Int32(5)], true).unwrap() > exact);
    }

    #[test]
    fn a_postgresql_index_orders_binary_values_as_bytea() {
        use bson::spec::BinarySubtype::Generic;
        let bin = |b: &[u8]| {
            Bson::Binary(bson::Binary {
                subtype: Generic,
                bytes: b.to_vec(),
            })
        };
        let key = |shape: &KeyShape, v: &Bson| {
            shape
                .entry(std::slice::from_ref(v), &RecordId::Long(1))
                .unwrap()
                .key
        };
        let pg = KeyShape::new(&doc! {"b": 1}, None, BinDataOrder::Bytes);
        let mongod = KeyShape::new(&doc! {"b": 1}, None, BinDataOrder::Mongod);
        // PostgreSQL: the bytes, a shorter value first when it is a prefix.
        assert!(key(&pg, &bin(&[1])) < key(&pg, &bin(&[1, 0])));
        assert!(key(&pg, &bin(&[1, 0xff])) < key(&pg, &bin(&[2])));
        // mongod: the length first.
        assert!(key(&mongod, &bin(&[2])) < key(&mongod, &bin(&[1, 0])));
    }

    #[test]
    fn a_collated_string_is_keyed_by_its_sort_key() {
        let c = collation::parse(&doc! {"locale": "en", "strength": 2}).unwrap();
        let shape = KeyShape::new(&doc! {"s": 1}, Some(c), BinDataOrder::Mongod);
        let a = shape
            .entry(&[Bson::String("Abc".into())], &RecordId::Long(1))
            .unwrap();
        let b = shape
            .entry(&[Bson::String("aBC".into())], &RecordId::Long(1))
            .unwrap();
        assert_eq!(a.key, b.key);
    }

    #[test]
    fn a_clustered_entry_ends_in_the_key_bytes_of_its_record_id() {
        // The record id of a clustered collection is the key bytes of `_id`;
        // an entry ends in them and their length (measured on mongod 8.2.11: `x: 1`
        // of `_id: 1` is `2b02 04 2b02 02`).
        let shape = KeyShape::new(&doc! {"x": 1}, None, BinDataOrder::Mongod).clustered(true);
        let rid = RecordId::Bytes(vec![0x2b, 0x02]);
        let e = shape.entry(&[Bson::Int32(1)], &rid).unwrap();
        assert_eq!(e.key, vec![0x2b, 0x02, 0x04, 0x2b, 0x02, 0x02]);
        assert_eq!(entry_rid(&e.key, true), Some(rid.clone()));
        assert_eq!(entry_prefix(&e.key, true), Some(&[0x2b, 0x02, 0x04][..]));
        let (values, back) = shape.decode(&e.key, &e.note).unwrap();
        assert_eq!(values, vec![Bson::Int32(1)]);
        assert_eq!(back, rid);
    }

    #[test]
    fn a_key_stays_when_its_type_note_alone_changes() {
        let shape = KeyShape::new(&doc! {"a": 1}, None, BinDataOrder::Mongod);
        let entry = |v: Bson| shape.entry(&[v], &RecordId::Long(1)).unwrap();
        let (int, double, two) = (
            entry(Bson::Int32(1)),
            entry(Bson::Double(1.0)),
            entry(Bson::Int32(2)),
        );
        assert_eq!(int.key, double.key);
        assert_ne!(int.note, double.note);

        let (old, new) = ([double.clone()], [int.clone()]);
        let changes = entry_changes(&old, &new);
        assert_eq!(changes.retyped, [&int]);
        assert!(changes.added.is_empty() && changes.removed.is_empty());

        // `[1, 1.0]` to `[1.0, 2]`: one entry held the two, by its first.
        let (old, new) = ([int, double.clone()], [double.clone(), two.clone()]);
        let changes = entry_changes(&old, &new);
        assert_eq!(changes.retyped, [&double]);
        assert_eq!(changes.added, [&two]);
        assert!(changes.removed.is_empty());

        assert_eq!(entry_changes(&new, &new), EntryChanges::default());
        assert_eq!(entry_changes(&new, &[]).removed.len(), 2);
    }
}
