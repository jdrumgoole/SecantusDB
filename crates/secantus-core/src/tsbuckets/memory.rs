//! The memory that the server reports for what it keeps, in bytes: the sizes of its containers.
//!
//! The parts of a held bucket are here; what all buckets share is in `ledger`, columns in `column`.

use std::collections::HashMap;

use bson::{Bson, Document};

use super::document::Names;
use super::value;
use crate::column::grown;

/// What is there before anything is kept.
pub const EMPTY: i64 = 8704;
/// The counters of a collection.
pub const COLLECTION: i64 = 360;
/// A series with a held bucket, without its key.
pub const SERIES: i64 = 104;
/// The entry of an idle series in the list of those.
pub const IDLE: i64 = 24;
/// A bucket without fields.
const BUCKET: usize = 648;
/// One place in the lists of smallest values, of greatest values and of types.
const PLACE: usize = 328;
/// One place in the list of types alone.
const TYPE_PLACE: usize = 112;
/// The measurements that wait for a bucket.
const BATCH: usize = 24;
/// What a bucket takes less before its first measurement is written.
const UNWRITTEN: i64 = 292;
/// The key of such a bucket.
pub const EMPTY_KEY: i64 = 528;
/// One place in the tables of a bucket's fields, and in that of the fields new in one command.
const FIELD: usize = 376;
const NEW_FIELD: usize = 40;
/// The longest text that lies inside its object.
const SHORT: usize = 15;

/// The places of a hash table that has held so many: one less than a power of two, 7 of 8 filled.
pub fn places(count: usize) -> usize {
    match count {
        0 => 0,
        1..=7 => (count + 1).next_power_of_two() - 1,
        _ => (count + 1 + (count - 1) / 7).next_power_of_two() - 1,
    }
}

/// The bytes of a hash table: a word, a byte for each place and 16 more, then the places.
pub fn table(places: usize, place: usize, alignment: usize) -> usize {
    match places {
        0 => 0,
        _ => (8 + places + 16).next_multiple_of(alignment) + places * place,
    }
}

/// The same for places of 8 bytes when the first lies in the table itself.
pub fn small_table(places: usize) -> i64 {
    if places > 1 {
        table(places, 8, 8) as i64
    } else {
        0
    }
}

/// The value of the metaField, sorted, in a buffer of its own.
pub fn of_meta(meta: Option<&Bson>) -> i64 {
    // The value in a document with an empty name; it is built from the value as it came.
    let of = |meta| grown(2 * (value::len(meta) + 7) - 2, 512) as i64;
    meta.map_or(0, of)
}

/// A name or value in memory of its own.
fn text(length: usize) -> usize {
    if length > SHORT {
        length + 1
    } else {
        0
    }
}

/// A list of bytes that only grows, and at least doubles then.
#[derive(Clone, Copy, Debug, Default)]
struct Bytes {
    used: usize,
    room: usize,
}

impl Bytes {
    fn hold(&mut self, needed: usize) -> usize {
        let before = self.room;
        if needed > self.room {
            self.room = needed.max(2 * self.used);
        }
        self.used = self.used.max(needed);
        self.room - before
    }
}

/// A field or a value inside one.
#[derive(Clone, Debug, Default)]
struct Place {
    min: Bytes,
    max: Bytes,
    inner: HashMap<String, Place>,
    items: Vec<Place>,
}

/// What a held bucket takes for the names, the smallest and the greatest values of its fields. It does not
/// shrink, and depends on the order in which values came.
#[derive(Clone, Debug, Default)]
pub struct Footprint {
    fields: HashMap<String, Place>,
    /// All fields and values inside them.
    places: usize,
    /// For names and values.
    bytes: usize,
    /// The most fields that were new in one command, and those new in this one.
    most_new: usize,
    new: usize,
}

impl Footprint {
    /// Of a bucket from disk.
    pub fn of(min: &Document, max: &Document) -> Footprint {
        let mut footprint = Footprint::default();
        // The smallest values are put in both places first.
        for limits in [min, max] {
            for (name, v) in min {
                footprint.field(name, v, limits.get(name).unwrap_or(v));
            }
        }
        footprint.new = 0;
        footprint
    }

    /// Takes a measurement in. `min` and `max` have it already.
    pub fn add(&mut self, names: Names, row: &Document, min: &Document, max: &Document) {
        // The smallest and greatest values are found through an index rather
        // than by a scan per field (a scan per field made a measurement of many
        // fields take time squared in their number).
        let min_index: HashMap<&str, &Bson> =
            min.iter().map(|(name, v)| (name.as_str(), v)).collect();
        let max_index: HashMap<&str, &Bson> =
            max.iter().map(|(name, v)| (name.as_str(), v)).collect();
        for (name, _) in row {
            if names.meta == Some(name) {
                continue;
            }
            if let (Some(&min), Some(&max)) =
                (min_index.get(name.as_str()), max_index.get(name.as_str()))
            {
                self.field(name, min, max);
            }
        }
    }

    /// The command is over.
    pub fn settle(&mut self) {
        self.most_new = self.most_new.max(std::mem::take(&mut self.new));
    }

    fn field(&mut self, name: &str, min: &Bson, max: &Bson) {
        if !self.fields.contains_key(name) {
            self.new += 1;
            self.places += 1;
            self.bytes += name_in_list(name) + 2 * text(name.len());
            self.fields.insert(name.to_string(), Place::default());
        }
        if let Some(place) = self.fields.get_mut(name) {
            let (places, bytes) = place.hold(min, max);
            self.places += places;
            self.bytes += bytes;
        }
    }

    /// What a bucket takes more while measurements wait that make its smallest values these: they are in its
    /// list of types and in the table of new fields, but not yet in the rest.
    pub fn waiting(&self, min: &Document) -> i64 {
        let (mut places, mut bytes, mut new) = (self.places, 0, 0);
        for (name, v) in min {
            let known = self.fields.get(name);
            if known.is_none() {
                new += 1;
                places += 1;
                bytes += name_in_list(name) / 2 + text(name.len());
            }
            more_types(known, v, &mut places, &mut bytes);
        }
        let list = (places + 1).next_power_of_two() - (self.places + 1).next_power_of_two();
        let table = |count| table(self::places(count), NEW_FIELD, 8);
        let tables = table(self.most_new.max(new)) - table(self.most_new);
        let unwritten = if self.places == 0 { UNWRITTEN } else { 0 };
        (BATCH + list * TYPE_PLACE + bytes + tables) as i64 - unwritten
    }

    /// `columns`: the bytes of the columns.
    pub fn total(&self, columns: usize) -> i64 {
        let list = (self.places + 1).next_power_of_two();
        let fields = places(self.fields.len());
        let tables = table(fields, 0, 8) + table(fields, 0, 16) + fields * FIELD;
        let new = table(places(self.most_new), NEW_FIELD, 8);
        (BUCKET + list * PLACE + tables + new + self.bytes + columns) as i64
    }
}

impl Place {
    /// Makes room for these values. Gives the places and bytes that are new.
    fn hold(&mut self, min: &Bson, max: &Bson) -> (usize, usize) {
        let (mut places, mut bytes) = (0, 0);
        let mut add = |(p, b)| {
            places += p;
            bytes += b;
        };
        match (min, max) {
            (Bson::Document(min), Bson::Document(max)) => {
                for (name, v) in min {
                    if !self.inner.contains_key(name) {
                        add((1, name_in_list(name)));
                        self.inner.insert(name.clone(), Place::default());
                    }
                    if let Some(place) = self.inner.get_mut(name) {
                        add(place.hold(v, max.get(name).unwrap_or(v)));
                    }
                }
            }
            (Bson::Array(min), Bson::Array(max)) => {
                add((min.len().saturating_sub(self.items.len()), 0));
                self.items
                    .resize_with(min.len().max(self.items.len()), Place::default);
                for (place, (min, max)) in self.items.iter_mut().zip(min.iter().zip(max)) {
                    add(place.hold(min, max));
                }
            }
            // Type, an empty name and the value.
            _ => add((
                0,
                self.min.hold(2 + value::len(min)) + self.max.hold(2 + value::len(max)),
            )),
        }
        (places, bytes)
    }
}

/// Counts the values inside `v` that a bucket did not have in this place.
fn more_types(known: Option<&Place>, v: &Bson, places: &mut usize, bytes: &mut usize) {
    match v {
        Bson::Document(inner) => {
            for (name, v) in inner {
                let known = known.and_then(|place| place.inner.get(name));
                if known.is_none() {
                    *places += 1;
                    *bytes += name_in_list(name) / 2;
                }
                more_types(known, v, places, bytes);
            }
        }
        Bson::Array(items) => {
            for (at, v) in items.iter().enumerate() {
                let known = known.and_then(|place| place.items.get(at));
                *places += usize::from(known.is_none());
                more_types(known, v, places, bytes);
            }
        }
        _ => {}
    }
}

/// A name in the lists of smallest and of greatest values. A long one was put where a short one was, which
/// doubles the room.
fn name_in_list(name: &str) -> usize {
    if name.len() > SHORT {
        2 * (name.len().max(2 * SHORT) + 1)
    } else {
        0
    }
}
