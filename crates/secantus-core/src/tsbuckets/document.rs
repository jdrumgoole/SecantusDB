//! Bucket documents: made from measurements, added to, and taken apart.

use std::collections::HashMap;
use std::fmt;

use bson::oid::ObjectId;
use bson::spec::BinarySubtype;
use bson::{doc, Binary, Bson, DateTime, Document};

use super::sort::by_time;
use super::value;
use crate::column::{self, Element, Reader, Writer};

pub use super::value::{compare, found_by, merge, series_key, sorted, Keep};

/// The names of the time field and of the metaField.
#[derive(Clone, Copy, Debug)]
pub struct Names<'a> {
    pub time: &'a str,
    pub meta: Option<&'a str>,
}

impl Names<'_> {
    fn is_meta(&self, name: &str) -> bool {
        self.meta == Some(name)
    }

    /// The time of a measurement in milliseconds.
    pub fn time_of(&self, row: &Document) -> Option<i64> {
        match row.get(self.time) {
            Some(Bson::DateTime(time)) => Some(time.timestamp_millis()),
            _ => None,
        }
    }

    pub fn meta_of<'r>(&self, row: &'r Document) -> Option<&'r Bson> {
        self.meta.and_then(|name| row.get(name))
    }
}

/// What [`set_meta`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaChange {
    /// The value was there already.
    Nothing,
    /// Null came where none was. That is a write like others: see [`super::Buckets::changed`].
    Written,
    /// See [`super::Buckets::meta_changed`].
    Moved,
}

/// Gives a bucket another metaField value.
pub fn set_meta(bucket: &mut Document, meta: &Bson) -> MetaChange {
    let new = sorted(meta);
    if let Some(old) = bucket.get_mut("meta") {
        if *old == new {
            return MetaChange::Nothing;
        }
        *old = new;
        return MetaChange::Moved;
    }
    let change = match new {
        Bson::Null => MetaChange::Written,
        _ => MetaChange::Moved,
    };
    let data = bucket.remove("data");
    bucket.insert("meta", new);
    bucket.extend(data.map(|data| ("data".to_string(), data)));
    change
}

/// Why a stored bucket cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unusable {
    /// A field that every bucket has is not there or has another type.
    Form(&'static str),
    Column(column::Error),
}

impl From<column::Error> for Unusable {
    fn from(error: column::Error) -> Unusable {
        Unusable::Column(error)
    }
}

impl fmt::Display for Unusable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unusable::Form(what) => write!(f, "bucket without a valid {what}"),
            Unusable::Column(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Unusable {}

/// The version of a bucket whose measurements are in the order of time.
pub const SORTED: i32 = 2;
/// The version of a compressed bucket whose measurements are not.
pub const UNSORTED: i32 = 3;

/// The lowest time of a bucket whose first measurement is at `time`.
pub fn lowest_time(time: i64, rounding_ms: i64) -> i64 {
    let rounding = rounding_ms.max(1);
    time.checked_sub(time.rem_euclid(rounding))
        .unwrap_or(i64::MIN)
}

/// The first 4 bytes of an `_id`.
pub fn seconds_of_id(lowest: i64) -> [u8; 4] {
    (lowest.div_euclid(1000) as u32).to_be_bytes()
}

pub fn control(bucket: &Document) -> Option<&Document> {
    bucket.get_document("control").ok()
}

pub fn is_closed(bucket: &Document) -> bool {
    control(bucket).is_some_and(|c| c.get_bool("closed") == Ok(true))
}

/// The date of the time field in `control.min` or `control.max`.
pub fn time_in(bucket: &Document, side: &str, time: &str) -> Option<i64> {
    let limits = control(bucket)?.get_document(side).ok()?;
    let time = limits.get_datetime(time).ok()?;
    Some(time.timestamp_millis())
}

fn whole_number(v: Option<&Bson>) -> Option<i64> {
    match v? {
        Bson::Int32(v) => Some((*v).into()),
        Bson::Int64(v) => Some(*v),
        Bson::Double(v) if v.fract() == 0.0 => Some(*v as i64),
        _ => None,
    }
}

pub fn version(bucket: &Document) -> Option<i64> {
    whole_number(control(bucket)?.get("version"))
}

/// The number of measurements.
pub fn count(bucket: &Document, time: &str) -> Option<u64> {
    if version(bucket)? == 1 {
        let times = bucket.get_document("data").ok()?.get_document(time).ok()?;
        return Some(times.len() as u64);
    }
    whole_number(control(bucket)?.get("count"))?.try_into().ok()
}

// The estimate of the size.

/// What a field name costs in the estimate when a bucket sees it for the first time.
pub fn estimate_field(name: &str, first: &Bson) -> i64 {
    let once = 2 + name.len() + value::len(first);
    (12 + name.len() + 2 * once) as i64
}

/// The estimate of a bucket without measurements.
pub fn estimate_empty(meta: Option<&Bson>) -> i64 {
    5 + meta.map_or(0, value::len) as i64
}

/// What a value costs until it is written: nothing up to `free` bytes. `row` counts from 0 in the bucket.
pub fn estimate_value(row: u64, v: &Bson, free: i64) -> i64 {
    let digits = row.checked_ilog10().map_or(0, |log| i64::from(log) + 1);
    let bytes = 2 + digits + value::len(v) as i64;
    if bytes > free {
        bytes
    } else {
        0
    }
}

/// The estimate of a bucket with these measurements before any is written.
pub fn estimate(names: Names, meta: Option<&Bson>, rows: &[Document], free: i64) -> i64 {
    let mut seen = Vec::new();
    let mut sum = estimate_empty(meta);
    for (at, row) in (0..).zip(rows) {
        for (name, v) in row.iter().filter(|(name, _)| !names.is_meta(name)) {
            sum += estimate_value(at, v, free);
            if !seen.contains(&name) {
                seen.push(name);
                sum += estimate_field(name, v);
            }
        }
    }
    sum
}

// Smallest and greatest values.

/// The smallest and greatest values of a bucket in memory. What is in `control.min` and `control.max` differs
/// from it in the order of names: there, names that a later write brings go to the end.
#[derive(Clone, Debug, Default)]
pub struct Limits {
    pub min: Document,
    pub max: Document,
}

impl Limits {
    pub fn of(bucket: &Document) -> Option<Limits> {
        let side = |name| control(bucket)?.get_document(name).ok().cloned();
        Some(Limits {
            min: side("min")?,
            max: side("max")?,
        })
    }

    /// Takes a measurement in. `lowest` stands in `min` for the time.
    pub fn add(&mut self, names: Names, lowest: i64, row: &Document) {
        let fields = || {
            let id = row.iter().filter(|(name, _)| *name == "_id");
            let others = row.iter().filter(|(name, _)| *name != "_id");
            id.chain(others).filter(|(name, _)| !names.is_meta(name))
        };
        let lowest = Bson::DateTime(DateTime::from_millis(lowest));
        let with_lowest = fields().map(|(name, v)| {
            let v = if name == names.time { &lowest } else { v };
            (name, v)
        });
        value::merge_fields(&mut self.min, with_lowest, Keep::Least);
        value::merge_fields(&mut self.max, fields(), Keep::Greatest);
    }
}

// A bucket that measurements can be added to.

#[derive(Clone, Debug)]
struct Column {
    name: String,
    writer: Writer,
}

/// A bucket document with the state that writing each of its columns needs.
#[derive(Clone, Debug)]
pub struct Body {
    document: Document,
    columns: Vec<Column>,
    count: u64,
    version: i32,
    /// The time of the last measurement.
    last: i64,
    /// The bytes of all columns together.
    compressed: usize,
}

impl Body {
    /// A bucket without measurements. `meta` is stored with its names sorted.
    pub fn new(id: ObjectId, meta: Option<&Bson>) -> Body {
        let mut document = doc! {
            "_id": id,
            "control": { "version": SORTED, "min": {}, "max": {}, "count": 0 },
        };
        if let Some(meta) = meta {
            document.insert("meta", sorted(meta));
        }
        document.insert("data", Document::new());
        Body {
            document,
            columns: Vec::new(),
            count: 0,
            version: SORTED,
            last: i64::MIN,
            compressed: 0,
        }
    }

    /// Takes a compressed bucket up.
    pub fn open(document: Document, time: &str) -> Result<Body, Unusable> {
        let version = match version(&document) {
            Some(2) => SORTED,
            Some(3) => UNSORTED,
            _ => return Err(Unusable::Form("control.version")),
        };
        let count = count(&document, time).ok_or(Unusable::Form("control.count"))?;
        for side in ["min", "max"] {
            time_in(&document, side, time).ok_or(Unusable::Form("control.min or max"))?;
        }
        let data = document.get_document("data");
        let data = data.map_err(|_| Unusable::Form("data"))?;
        let mut last = None;
        let mut compressed = 0;
        let mut columns = Vec::with_capacity(data.len());
        for (name, v) in data {
            let bytes = column_of(v)?;
            let mut rows = 0;
            let mut last_entry = None;
            for entry in Reader::new(bytes)? {
                last_entry = entry?;
                rows += 1;
            }
            if rows != count {
                return Err(Unusable::Form("number of values"));
            }
            if name == time {
                last = last_entry.and_then(|v| v.to_bson());
            }
            compressed += bytes.len();
            columns.push(Column {
                name: name.clone(),
                writer: Writer::resume(bytes)?,
            });
        }
        let Some(Bson::DateTime(last)) = last else {
            return Err(Unusable::Form("time"));
        };
        Ok(Body {
            document,
            columns,
            count,
            version,
            last: last.timestamp_millis(),
            compressed,
        })
    }

    pub fn document(&self) -> &Document {
        &self.document
    }

    pub fn into_document(self) -> Document {
        self.document
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    /// The bytes of all columns together.
    pub fn compressed(&self) -> i64 {
        self.compressed as i64
    }

    /// The bytes that the server keeps in memory for all columns.
    pub fn memory(&self) -> usize {
        self.columns.iter().map(|c| c.writer.memory()).sum()
    }

    /// The same for a document from disk to which nothing was added yet.
    pub fn read_memory(&self) -> usize {
        let columns = self.columns.iter().map(|c| c.writer.read_memory());
        // The buffer of the first column is not counted.
        columns.sum::<usize>().saturating_sub(48)
    }

    /// The bytes of the whole document.
    pub fn size(&self) -> i64 {
        value::len_of_document(&self.document) as i64
    }

    /// Adds measurements at the end; `limits` are those with them. True: the bucket was in the order of time
    /// and is not any more. Only the first time is looked at, as an unsigned number.
    pub fn add<'r>(
        &mut self,
        names: Names,
        rows: impl Iterator<Item = &'r Document>,
        limits: &Limits,
    ) -> bool {
        let mut first = None;
        let mut bytes = Vec::new();
        for row in rows {
            let time = names.time_of(row).unwrap_or(self.last);
            first = first.or(Some((time, self.last, self.count)));
            self.last = time;
            self.add_row(names, row, &mut bytes);
            self.count += 1;
        }
        let turns = self.version == SORTED
            && first.is_some_and(|(time, last, count)| count > 0 && (time as u64) < last as u64);
        if turns {
            self.version = UNSORTED;
        }
        self.renew(limits);
        turns
    }

    fn add_row(&mut self, names: Names, row: &Document, bytes: &mut Vec<u8>) {
        let mut push = |writer: &mut Writer, v: &Bson| {
            bytes.clear();
            value::write(v, bytes);
            writer.push(Element {
                ty: value::type_of(v),
                payload: bytes,
            });
        };
        let mut found = usize::from(names.meta_of(row).is_some());
        for column in &mut self.columns {
            match row.get(&column.name) {
                Some(v) => {
                    push(&mut column.writer, v);
                    found += 1;
                }
                None => column.writer.push_missing(),
            }
        }
        if found == row.len() {
            return;
        }
        let known = self.columns.len();
        for (name, v) in row {
            let is_known = self.columns[..known].iter().any(|c| c.name == *name);
            if names.is_meta(name) || is_known {
                continue;
            }
            let mut writer = Writer::new();
            for _ in 0..self.count {
                writer.push_missing();
            }
            push(&mut writer, v);
            self.columns.push(Column {
                name: name.clone(),
                writer,
            });
        }
    }

    /// Brings the document up to date.
    fn renew(&mut self, limits: &Limits) {
        if let Ok(control) = self.document.get_document_mut("control") {
            control.insert("version", self.version);
            for (side, new) in [("min", &limits.min), ("max", &limits.max)] {
                if let Ok(stored) = control.get_document_mut(side) {
                    value::bring_fields_to(stored, new);
                }
            }
            control.insert("count", self.count as i32);
        }
        self.columns.iter_mut().for_each(|c| c.writer.settle());
        self.compressed = 0;
        if let Ok(data) = self.document.get_document_mut("data") {
            // Linear in the number of columns: a column's place in `data` is
            // found through an index rather than by a scan per column (which
            // made a measurement of many fields take time squared in their
            // number).
            let mut fields: Vec<(String, Bson)> = std::mem::take(data).into_iter().collect();
            let index: HashMap<String, usize> = fields
                .iter()
                .enumerate()
                .map(|(at, (name, _))| (name.clone(), at))
                .collect();
            for column in &self.columns {
                let bytes = column.writer.bytes();
                self.compressed += bytes.len();
                let v = Bson::Binary(Binary {
                    subtype: BinarySubtype::Column,
                    bytes,
                });
                match index.get(column.name.as_str()) {
                    Some(&at) => fields[at].1 = v,
                    None => fields.push((column.name.clone(), v)),
                }
            }
            *data = fields.into_iter().collect();
        }
    }
}

fn column_of(v: &Bson) -> Result<&[u8], Unusable> {
    match v {
        Bson::Binary(Binary {
            subtype: BinarySubtype::Column,
            bytes,
        }) => Ok(bytes),
        _ => Err(Unusable::Form("compressed field")),
    }
}

// Whole documents.

/// A bucket with these measurements, sorted by time. The metaField is taken from the first.
pub fn from_rows(id: ObjectId, lowest: i64, names: Names, rows: Vec<Document>) -> Document {
    let meta = rows.first().and_then(|row| names.meta_of(row));
    let mut body = Body::new(id, meta);
    let rows = by_time(rows, |row| names.time_of(row).unwrap_or(lowest));
    let mut limits = Limits::default();
    for row in &rows {
        limits.add(names, lowest, row);
    }
    body.add(names, rows.iter(), &limits);
    body.into_document()
}

/// The bucket with these measurements added at its end, in the order given.
pub fn add_rows(bucket: Document, names: Names, rows: &[Document]) -> Result<Document, Unusable> {
    let mut body = Body::open(bucket, names.time)?;
    let form = Unusable::Form("control.min or max");
    let lowest = time_in(body.document(), "min", names.time).ok_or(form.clone())?;
    let mut limits = Limits::of(body.document()).ok_or(form)?;
    for row in rows {
        limits.add(names, lowest, row);
    }
    body.add(names, rows.iter(), &limits);
    Ok(body.into_document())
}

/// The measurements of a bucket of any version, in the order in which they are stored.
pub fn rows(bucket: &Document, names: Names) -> Result<Vec<Document>, Unusable> {
    let count = count(bucket, names.time).ok_or(Unusable::Form("control.count"))?;
    let data = bucket.get_document("data");
    let data = data.map_err(|_| Unusable::Form("data"))?;
    let mut rows = Vec::new();
    for (at, time) in entries(data.get(names.time).ok_or(Unusable::Form("time"))?)? {
        if at != rows.len() || !matches!(time, Bson::DateTime(_)) {
            return Err(Unusable::Form("time"));
        }
        rows.push(Document::from_iter([(names.time.to_string(), time)]));
    }
    if rows.len() as u64 != count {
        return Err(Unusable::Form("control.count"));
    }
    if let (Some(name), Some(meta)) = (names.meta, bucket.get("meta")) {
        for row in &mut rows {
            row.insert(name, meta.clone());
        }
    }
    for (name, values) in data.iter().filter(|(name, _)| *name != names.time) {
        for (at, v) in entries(values)? {
            let row = rows.get_mut(at).ok_or(Unusable::Form("number of values"))?;
            row.insert(name, v);
        }
    }
    Ok(rows)
}

/// The values of one field under `data` with their rows.
fn entries(field: &Bson) -> Result<Vec<(usize, Bson)>, Unusable> {
    if let Bson::Document(values) = field {
        let row = |(name, v): (&String, &Bson)| Some((name.parse().ok()?, v.clone()));
        let entries: Option<Vec<_>> = values.iter().map(row).collect();
        return entries.ok_or(Unusable::Form("row number"));
    }
    let mut found = Vec::new();
    for (at, v) in column::read_all(column_of(field)?)?.into_iter().enumerate() {
        if let Some(v) = v {
            found.push((at, v.to_bson().ok_or(Unusable::Form("value"))?));
        }
    }
    Ok(found)
}

/// What [`remove_rows`] did.
#[derive(Clone, Debug, PartialEq)]
pub enum Removed {
    /// No measurement matched; the bucket stays as it is.
    Nothing,
    /// The new document, and how many are gone.
    Some(Document, u64),
    /// None is left: the document goes.
    All(u64),
}

/// Removes the measurements that `matches` takes. What is left is sorted by time and has new smallest and
/// greatest values; `_id` and the lowest time stay. `matches` sees the metaField too.
pub fn remove_rows(
    bucket: &Document,
    names: Names,
    mut matches: impl FnMut(&Document) -> bool,
) -> Result<Removed, Unusable> {
    let mut left = rows(bucket, names)?;
    let before = left.len();
    left.retain(|row| !matches(row));
    let gone = (before - left.len()) as u64;
    Ok(match gone {
        0 => Removed::Nothing,
        _ if left.is_empty() => Removed::All(gone),
        _ => {
            let mut made = made_anew(bucket, names, left)?;
            put_time_first(&mut made, names.time);
            Removed::Some(made, gone)
        }
    })
}

/// In the smallest and greatest values. The other fields follow in any order on the server.
fn put_time_first(bucket: &mut Document, time: &str) {
    let Ok(control) = bucket.get_document_mut("control") else {
        return;
    };
    for side in ["min", "max"] {
        if let Ok(limits) = control.get_document_mut(side) {
            let mut fields: Vec<_> = std::mem::take(limits).into_iter().collect();
            fields.sort_by_key(|(name, _)| name != time);
            limits.extend(fields);
        }
    }
}

/// Converts a version-1 bucket to a compressed one, as `mongod`'s bucket
/// compressor does (measured against mongod 8.2.12, 2026-12-30). The time
/// field's subfields, in their stored order, are the measurements; each other
/// data field must have subfield keys that are an ordered subsequence of the
/// time field's keys, so its values line up with the measurements and a
/// measurement a field omits is missing there. `control.min` / `control.max`
/// and every other control field are kept exactly as they are -- only
/// `version` becomes compressed and a `count` is set. The compressor does not
/// recompute the smallest and greatest values or hold the bucket to its
/// contents; the strict validator, run afterwards, is what does that. `None`
/// when a data field does not line up -- a scalar, or keys that are reordered,
/// extra, or otherwise not a subsequence of the time keys -- so the bucket is
/// left at version 1.
pub fn compress(bucket: &Document, names: Names) -> Result<Option<Document>, Unusable> {
    let data = bucket
        .get_document("data")
        .map_err(|_| Unusable::Form("data"))?;
    // The measurements come from the time field's subfields, in stored order.
    let Some(time_entries) = field_entries(data.get(names.time)) else {
        return Ok(None);
    };
    let keys: Vec<&str> = time_entries.iter().map(|(k, _)| k.as_str()).collect();
    let count = keys.len();

    let mut columns = Document::new();
    for (name, field) in data {
        let entries = if name == names.time {
            time_entries.clone()
        } else {
            match field_entries(Some(field)) {
                Some(entries) => entries,
                None => return Ok(None),
            }
        };
        // Lay the field's values over the measurements. Its keys must be an
        // ordered subsequence of the time keys; a measurement the field has no
        // key for is missing in its column.
        let mut writer = Writer::new();
        let mut bytes = Vec::new();
        let mut at = 0;
        for (key, v) in &entries {
            let Some(step) = keys[at..].iter().position(|k| *k == key.as_str()) else {
                return Ok(None);
            };
            for _ in 0..step {
                writer.push_missing();
            }
            at += step;
            bytes.clear();
            value::write(v, &mut bytes);
            writer.push(Element {
                ty: value::type_of(v),
                payload: &bytes,
            });
            at += 1;
        }
        for _ in at..count {
            writer.push_missing();
        }
        writer.settle();
        columns.insert(
            name,
            Bson::Binary(Binary {
                subtype: BinarySubtype::Column,
                bytes: writer.bytes(),
            }),
        );
    }

    let mut made = bucket.clone();
    made.insert("data", columns);
    let control = made
        .get_document_mut("control")
        .map_err(|_| Unusable::Form("control"))?;
    control.insert("version", compressed_version(&time_entries));
    control.insert("count", count as i32);
    Ok(Some(made))
}

/// A data field's subfields as ordered (key, value) pairs. A document keeps its
/// field order; an array's keys are its indices. `None` for anything else -- a
/// scalar column has no measurements to lay over the time field.
fn field_entries(field: Option<&Bson>) -> Option<Vec<(String, Bson)>> {
    match field? {
        Bson::Document(d) => Some(d.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
        Bson::Array(a) => Some(
            a.iter()
                .enumerate()
                .map(|(i, v)| (i.to_string(), v.clone()))
                .collect(),
        ),
        _ => None,
    }
}

/// Whether a compressed bucket with these times is sorted. The times are
/// compared as `mongod` compares them, as unsigned numbers; a time that is not
/// a date leaves the bucket sorted.
fn compressed_version(time_entries: &[(String, Bson)]) -> i32 {
    let mut last = 0u64;
    let mut first = true;
    for (_, v) in time_entries {
        let Bson::DateTime(d) = v else {
            return SORTED;
        };
        let ms = d.timestamp_millis() as u64;
        if !first && ms < last {
            return UNSORTED;
        }
        last = ms;
        first = false;
    }
    SORTED
}

fn made_anew(bucket: &Document, names: Names, rows: Vec<Document>) -> Result<Document, Unusable> {
    let id = bucket.get_object_id("_id");
    let id = id.map_err(|_| Unusable::Form("_id"))?;
    let lowest = time_in(bucket, "min", names.time).ok_or(Unusable::Form("control.min"))?;
    Ok(from_rows(id, lowest, names, rows))
}

#[cfg(test)]
mod tests {
    use bson::bson;

    use super::*;

    const NAMES: Names = Names {
        time: "t",
        meta: Some("m"),
    };

    fn row(second: i64, id: i32, more: Document) -> Document {
        let mut row =
            doc! {"t": DateTime::from_millis(second * 1000), "m": {"b": 1, "a": 2}, "_id": id};
        row.extend(more);
        row
    }

    fn bucket() -> Document {
        let rows = vec![
            row(9, 0, doc! {"x": 5}),
            row(3, 1, doc! {"y": {"a": "p"}}),
            row(7, 2, doc! {"x": 2.5, "y": {"b": 1}}),
        ];
        from_rows(ObjectId::from_bytes([1; 12]), 0, NAMES, rows)
    }

    #[test]
    fn made_added_to_and_read() {
        let made = bucket();
        let date = DateTime::from_millis;
        let expected = doc! {
            "version": 2,
            "min": {"_id": 0, "t": date(0), "y": {"a": "p", "b": 1}, "x": 2.5},
            "max": {"_id": 2, "t": date(9000), "y": {"a": "p", "b": 1}, "x": 5},
            "count": 3,
        };
        assert_eq!(control(&made), Some(&expected));
        assert_eq!(made.get("meta"), Some(&bson!({"a": 2, "b": 1})));

        let more = [row(8, 9, doc! {"z": Bson::Null})];
        let more = add_rows(made.clone(), NAMES, &more).unwrap();
        assert_eq!(version(&more), Some(3));
        let ids = |b: &Document| -> Vec<i32> {
            rows(b, NAMES)
                .unwrap()
                .iter()
                .map(|r| r.get_i32("_id").unwrap())
                .collect()
        };
        assert_eq!(ids(&more), [1, 2, 0, 9]);

        let Removed::Some(left, 1) =
            remove_rows(&more, NAMES, |r| r.get("_id") == Some(&bson!(0))).unwrap()
        else {
            panic!("one goes")
        };
        assert_eq!((version(&left), ids(&left)), (Some(2), vec![1, 2, 9]));
        assert_eq!(remove_rows(&left, NAMES, |_| true), Ok(Removed::All(3)));
        assert_eq!(remove_rows(&left, NAMES, |_| false), Ok(Removed::Nothing));
    }

    #[test]
    fn added_one_by_one_or_together() {
        let all: Vec<_> = (0..300)
            .map(|i| {
                row(
                    i,
                    i as i32,
                    if i % 7 == 0 {
                        doc! {}
                    } else {
                        doc! {"x": i * i, "o": {"k": 0.5}}
                    },
                )
            })
            .collect();
        let whole = from_rows(ObjectId::from_bytes([1; 12]), 0, NAMES, all.clone());
        let mut steps = from_rows(ObjectId::from_bytes([1; 12]), 0, NAMES, all[..1].to_vec());
        for row in &all[1..] {
            steps = add_rows(steps, NAMES, std::slice::from_ref(row)).unwrap();
        }
        assert_eq!(rows(&steps, NAMES), rows(&whole, NAMES));
        assert_eq!(steps.get("control"), whole.get("control"));
    }

    #[test]
    fn a_bucket_of_version_1() {
        let made = bucket();
        let mut old = made.clone();
        let mut data = Document::new();
        for (at, row) in rows(&made, NAMES).unwrap().into_iter().enumerate() {
            for (name, v) in row.into_iter().filter(|(name, _)| name != "m") {
                let field = data.entry(name).or_insert_with(|| bson!({}));
                field.as_document_mut().unwrap().insert(at.to_string(), v);
            }
        }
        old.insert("data", data);
        let control = old.get_document_mut("control").unwrap();
        control.insert("version", 1);
        control.remove("count");
        assert_eq!(count(&old, "t"), Some(3));
        let compressed = compress(&old, NAMES).unwrap().unwrap();
        assert_eq!(rows(&compressed, NAMES), rows(&made, NAMES));
        assert_eq!(version(&compressed), Some(2));
        assert_eq!(count(&compressed, "t"), Some(3));

        // The compressor keeps the stored smallest and greatest values as they
        // are -- it does not recompute them or hold the bucket to its contents,
        // as mongod 8.2.12 does (the strict validator does that afterwards). A
        // wrong maximum is carried across unchanged, not a reason to refuse.
        let max = old
            .get_document_mut("control")
            .unwrap()
            .get_document_mut("max")
            .unwrap();
        max.insert("x", 6);
        let wrong = compress(&old, NAMES).unwrap().unwrap();
        let wrong_max = wrong
            .get_document("control")
            .unwrap()
            .get_document("max")
            .unwrap();
        assert_eq!(wrong_max.get("x"), Some(&bson!(6)));

        // A column whose rows are not an ordered subsequence of the time
        // field's rows does not line up, so the bucket is left at version 1.
        let mut crooked = old.clone();
        crooked
            .get_document_mut("data")
            .unwrap()
            .insert("x", bson!({"2": 1, "0": 2}));
        assert_eq!(compress(&crooked, NAMES), Ok(None));
        // A scalar column has no rows to lay over the time field.
        let mut scalar = old.clone();
        scalar.get_document_mut("data").unwrap().insert("x", 4);
        assert_eq!(compress(&scalar, NAMES), Ok(None));
    }

    #[test]
    fn damaged_buckets_are_refused() {
        for (path, v) in [
            ("version", bson!(4)),
            ("count", bson!(2)),
            ("max", bson!(1)),
        ] {
            let mut damaged = bucket();
            damaged.get_document_mut("control").unwrap().insert(path, v);
            assert!(Body::open(damaged, "t").is_err(), "{path}");
        }
        for v in [
            bson!(1),
            Bson::Binary(Binary {
                subtype: BinarySubtype::Column,
                bytes: vec![1],
            }),
        ] {
            let mut damaged = bucket();
            damaged.get_document_mut("data").unwrap().insert("x", v);
            assert!(Body::open(damaged.clone(), "t").is_err());
            assert!(rows(&damaged, NAMES).is_err());
        }
    }

    #[test]
    fn estimates() {
        // The numbers of the example with a text of one letter.
        let first = row(1, 0, doc! {"z": "a"});
        let names = NAMES;
        let meta = bson!(1);
        assert_eq!(estimate(names, Some(&meta), &[first], 32), 9 + 35 + 33 + 31);
        assert_eq!(estimate_value(0, &bson!("a".repeat(26)), 32), 33);
        assert_eq!(estimate_value(0, &bson!("a".repeat(25)), 32), 0);
        assert_eq!(estimate_value(10, &bson!("a".repeat(24)), 32), 33);
    }

    #[test]
    fn lowest_times() {
        assert_eq!(lowest_time(-1, 60_000), -60_000);
        assert_eq!(lowest_time(59_999, 60_000), 0);
        assert_eq!(lowest_time(i64::MIN, 60_000), i64::MIN);
        assert_eq!(seconds_of_id(-60_000), [0xff, 0xff, 0xff, 0xc4]);
    }
}
