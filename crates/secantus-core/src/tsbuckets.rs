//! Puts time-series measurements into buckets as `mongod` 8.2 does.
//!
//! * `document`: bucket documents; `value`, `number`, `sort`: values, their order, and that of rows.
//! * `held`: a bucket in memory, and whether a measurement fits.
//! * `shared`: what connections share, and the turns that keep two writers off one bucket.
//! * `work`, `search`: one command on its series: finding buckets, and writing them.
//! * `counters`, `memory`: what is reported; `ledger`, `note_tree`, `remains`: what `memory` needs of all buckets.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::sync::atomic::Ordering::Relaxed;

use bson::oid::ObjectId;
use bson::{doc, Bson, Document};

mod counters;
pub mod document;
mod held;
mod ledger;
pub mod memory;
mod note_tree;
mod number;
mod remains;
mod search;
mod shared;
mod sort;
#[cfg(test)]
mod tests;
mod value;
mod work;

pub use counters::Counters;
use document::Names;
use held::Row;
use search::Stop;
use shared::{Key, Shared};
use work::{Batch, Outcome, Place, Work};

/// So often a command searches again when others changed its buckets. Then it makes new ones.
const ROUNDS: u32 = 16;
/// So often it tries new ones.
const ROUNDS_WITH_NEW: u32 = 16;
const WRITE_CONFLICT: i32 = 112;

/// The server parameters that matter here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub max_count: u64,
    pub max_size: i64,
    pub min_count: u64,
    pub min_size: i64,
    pub large_measurement: i64,
    /// 1 to 100: per cent of the machine's memory. More: bytes. Less: no limit.
    pub expiry_threshold: i64,
    pub expiry_attempts: i64,
    /// The size of the storage engine's cache.
    pub cache_bytes: i64,
    pub machine_bytes: i64,
}

impl Default for Settings {
    /// The sizes of cache and machine are those of a machine with 16 GiB. Set the real ones.
    fn default() -> Settings {
        Settings {
            max_count: 1000,
            max_size: 128_000,
            min_count: 10,
            min_size: 5120,
            large_measurement: 32,
            expiry_threshold: 5,
            expiry_attempts: 3,
            cache_bytes: 15 << 29,
            machine_bytes: 16 << 30,
        }
    }
}

/// One collection as it is now. `id` tells collections apart.
#[derive(Clone, Copy, Debug)]
pub struct Series<'a> {
    pub id: &'a [u8],
    pub time: &'a str,
    pub meta: Option<&'a str>,
    pub span_ms: i64,
    pub rounding_ms: i64,
    /// The validator a bucket is held to when it is reopened: the collection's
    /// `$_secantusBucketConsistency` validator ([`crate::buckets::strict_validator`]),
    /// or, with the strict validator turned off, the schema-only one (then a
    /// reopened bucket is not held to its contents). `None` does not validate.
    pub validator: Option<&'a Document>,
}

/// Tells one state of a stored bucket from every other state of the same `_id`, for as long as a
/// [`Buckets`] lives. The library only keeps it and hands it back.
///
/// Best a number stored with the bucket that every write of it changes, never back to an old one. Where
/// there is none, [`stamp_of`] the stored bytes.
pub type Stamp = u64;

/// A stamp made of all bytes of a stored bucket. Any change gives another one, but for one chance in 2^64.
pub fn stamp_of(bucket: &[u8]) -> Stamp {
    let mut hasher = DefaultHasher::new();
    hasher.write(bucket);
    hasher.finish()
}

/// A bucket as it is on disk. Both parts must come from the same read.
#[derive(Clone, Debug)]
pub struct Stored {
    pub bucket: Document,
    pub stamp: Stamp,
}

/// What the caller does on disk. An error it returns goes back out of [`Buckets::insert`] unchanged.
pub trait Disk {
    type Error;

    fn by_id(&self, id: &ObjectId) -> Result<Option<Stored>, Self::Error>;

    /// Whether an index serves the query of [`Disk::candidates`].
    fn has_query_index(&self) -> Result<bool, Self::Error>;

    /// Stored buckets with `control.closed` not true, the lowest time in (after, up_to], and `meta` equal to
    /// the value as `find` compares. `None` looks only for a missing `meta`. In any order. There may be more
    /// than match; only a regular expression as `meta` is not tested again.
    fn candidates(
        &self,
        meta: Option<&Bson>,
        after: i64,
        up_to: i64,
    ) -> Result<Vec<Stored>, Self::Error>;

    /// The places in the command of the measurements the next `insert` or
    /// `replace` adds to its bucket.
    fn adds(&self, _rows: Vec<usize>) {}

    /// `Gone`: the `_id` is taken.
    fn insert(&self, bucket: &Document) -> Result<Written, Self::Error>;

    /// Replaces the stored bucket with this `_id` if its stamp is still `stamp`; else nothing is written and
    /// the answer is `Gone`, as when it is not there. `stamp` is that of its last read or write. Comparing
    /// and writing must be one step: no other write may come between.
    fn replace(&self, bucket: &Document, stamp: Stamp) -> Result<Written, Self::Error>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Written {
    /// With the stamp of what is stored now.
    Done(Stamp),
    Gone,
    Refused {
        code: i32,
        message: String,
    },
}

/// Why a measurement was not written; `index` is its place in the command.
///
/// Code 159 stands for the whole command: it is then the only error, and nothing was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowError {
    pub index: usize,
    pub code: i32,
    pub message: String,
}

/// Everything the server keeps in memory about buckets; one for the process, shared by its connections.
pub struct Buckets {
    shared: Shared,
}

impl Default for Buckets {
    fn default() -> Buckets {
        Buckets::new()
    }
}

impl Buckets {
    pub fn new() -> Buckets {
        Buckets {
            shared: Shared::new(None),
        }
    }

    /// The series fall into parts of memory by chance, and are in any order there, which shows in
    /// `memoryUsage`. Here the n-th series falls into the n-th of these parts, in the order of the second
    /// number, and those after them by chance.
    pub fn with_parts(parts: Vec<(usize, u32)>) -> Buckets {
        Buckets {
            shared: Shared::new(Some(parts)),
        }
    }

    /// Places and writes the measurements of one command. `rows` holds those with a valid time, each with its
    /// index in the command; with none the collection gets its counters. `one_by_one`: each is searched and written alone, up to the first that fails.
    ///
    /// When the disk gives an error, every bucket the command chose is forgotten, also those written, so the
    /// caller may roll all of it back. If rolling back is needed after `insert` has returned, call
    /// [`Buckets::changed`] for each bucket that was written.
    ///
    /// No lock is held while the disk works, but the turn on the series is: a disk that waits for another
    /// command on the same series waits for ever.
    pub fn insert<D: Disk>(
        &self,
        s: &Series,
        settings: &Settings,
        disk: &D,
        rows: Vec<(usize, Document)>,
        ordered: bool,
        one_by_one: bool,
    ) -> Result<Vec<RowError>, D::Error> {
        let names = Names {
            time: s.time,
            meta: s.meta,
        };
        let row = |(index, document): (usize, Document)| Row {
            index,
            // The caller has checked it. A row without a time would be put at 0.
            time: names.time_of(&document).unwrap_or(0),
            document,
        };
        let rows: Vec<Row> = rows.into_iter().map(row).collect();
        if one_by_one && !rows.is_empty() {
            return self.insert_singly(s, settings, disk, rows, true);
        }
        let mut outcome = self.run(s, settings, disk, rows, ordered, true)?;
        outcome.errors.sort_by_key(|error| error.index);
        if outcome.left.is_empty() || outcome.refused {
            return Ok(outcome.errors);
        }
        outcome.left.sort_by_key(|row| row.index);
        self.insert_singly(s, settings, disk, outcome.left, false)
    }

    /// Each measurement in a command of its own, up to the first that fails.
    fn insert_singly<D: Disk>(
        &self,
        s: &Series,
        settings: &Settings,
        disk: &D,
        rows: Vec<Row>,
        may_query: bool,
    ) -> Result<Vec<RowError>, D::Error> {
        for row in rows {
            let outcome = self.run(s, settings, disk, vec![row], false, may_query)?;
            if !outcome.errors.is_empty() {
                return Ok(outcome.errors);
            }
        }
        Ok(Vec::new())
    }

    fn run<D: Disk>(
        &self,
        s: &Series,
        settings: &Settings,
        disk: &D,
        rows: Vec<Row>,
        ordered: bool,
        may_query: bool,
    ) -> Result<Outcome, D::Error> {
        let mut outcome = Outcome::default();
        if rows.is_empty() {
            // The collection has counters from now on all the same.
            self.shared
                .end_turn(&mut self.shared.take_turn(s.id, Vec::new()));
            return Ok(outcome);
        }
        let names = Names {
            time: s.time,
            meta: s.meta,
        };
        let (keys, mut batches) = split(s.id, names, rows);
        let metas = batches.iter().filter_map(|(_, rows)| rows.first());
        let keys_of = metas.map(|row| memory::of_meta(names.meta_of(&row.document)));
        let mut work = Work {
            own_keys: keys_of.sum(),
            waiting: 0,
            changed: Vec::new(),
            woken: 0,
            shared: &self.shared,
            disk,
            names,
            span_ms: s.span_ms,
            rounding_ms: s.rounding_ms,
            validator: s.validator,
            settings,
            turn: self.shared.take_turn(s.id, keys),
            may_query,
            only_new: false,
            chosen: Vec::new(),
            written: Vec::new(),
            disturbed: Vec::new(),
            converted: Vec::new(),
            finished: false,
        };
        for round in 0.. {
            work.only_new = round >= ROUNDS;
            for batch in batches {
                match work.search(batch) {
                    Ok(()) => {}
                    Err(Stop::Disk(error)) => return Err(error),
                    Err(Stop::Error(error)) => {
                        work.undo_all();
                        outcome.errors = vec![error];
                        outcome.refused = true;
                        work.finish();
                        return Ok(outcome);
                    }
                }
            }
            batches = work.write(ordered, &mut outcome)?;
            if batches.is_empty() {
                break;
            }
            if round >= ROUNDS + ROUNDS_WITH_NEW {
                let rows = batches.iter().flat_map(|(_, rows)| rows);
                outcome.errors.extend(rows.map(|row| RowError {
                    index: row.index,
                    code: WRITE_CONFLICT,
                    message: "the bucket was changed by others again and again".to_string(),
                }));
                break;
            }
        }
        work.finish();
        Ok(outcome)
    }

    /// The collection is dropped, or `id` stands for another one now. To be called for any collection that is
    /// dropped, also when it holds no time series; not for a view.
    pub fn forget_collection(&self, id: &[u8]) {
        self.shared.forget_collection(id);
    }

    /// A database is dropped that has these time-series collections, at least one. Their counters stay in the
    /// numbers of the server. A database without any needs no call.
    pub fn forget_database<'a>(&self, ids: impl IntoIterator<Item = &'a [u8]>) {
        self.shared.forget_database(ids.into_iter());
    }

    /// The document was written or deleted by something other than an insert. To be called after the change
    /// is visible to [`Disk::by_id`]. Without the call nothing is overwritten, as the stamp differs, but until
    /// then measurements are judged by the old bucket.
    ///
    /// To be called once for each document. An update of the metaField deletes the old document and writes a
    /// new one with the same `_id` (see [`document::set_meta`]): that is [`Buckets::meta_changed`].
    pub fn changed(&self, collection: &[u8], bucket: &ObjectId) {
        self.shared.changed(collection, bucket);
    }

    /// As [`Buckets::changed`], for an update of the metaField.
    pub fn meta_changed(&self, collection: &[u8], bucket: &ObjectId, meta: &Bson) {
        self.shared.meta_changed(collection, bucket, meta);
    }

    /// Empty for a collection that nothing was inserted into: then `collStats` has none of them.
    pub fn collection_counters(&self, id: &[u8]) -> Counters {
        self.shared
            .tally_of(id)
            .map_or_else(Counters::default, |tally| tally.report())
    }

    /// The `bucketCatalog` section of `serverStatus`; `None` when no collection has counters.
    pub fn server_section(&self) -> Option<Document> {
        let eras = self.shared.eras()?;
        let server = &self.shared.server;
        let buckets = server.active.load(Relaxed);
        let open = server.open.load(Relaxed);
        let mut section = doc! {
            "numBuckets": buckets,
            "numOpenBuckets": open,
            "numIdleBuckets": server.idle.load(Relaxed),
            "numArchivedBuckets": buckets - open,
            "memoryUsage": server.memory.load(Relaxed),
        };
        for (name, value) in server.report().iter() {
            section.insert(name, value);
        }
        section.insert(
            "stateManagement",
            doc! {
                "bucketsManaged": eras.managed,
                "currentEra": eras.current,
                "erasWithRemainingBuckets": eras.with_buckets,
                "trackedClearOperations": eras.drops,
            },
        );
        Some(section)
    }
}

/// Divides the measurements into series, each sorted by time. Series come in the order in which they first
/// appear; on the server their order is chance.
fn split(collection: &[u8], names: Names, rows: Vec<Row>) -> (Vec<Key>, Vec<Batch>) {
    let mut groups: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut places: HashMap<Place, usize> = HashMap::new();
    let mut batches: Vec<Batch> = Vec::new();
    let null = value::series_key(Some(&Bson::Null));
    for row in rows {
        let mut key = value::series_key(names.meta_of(&row.document));
        let is_missing = key.is_empty();
        if is_missing {
            key.clone_from(&null);
        }
        let next = groups.len();
        let place = (*groups.entry(key).or_insert(next), usize::from(is_missing));
        let at = *places.entry(place).or_insert_with(|| {
            batches.push((place, Vec::new()));
            batches.len() - 1
        });
        batches[at].1.push(row);
    }
    let mut keys = vec![Key::from([]); groups.len()];
    for (key, at) in groups {
        let length = (collection.len() as u64).to_le_bytes();
        keys[at] = [&length, collection, &key].concat().into();
    }
    for (_, rows) in &mut batches {
        *rows = sort::by_time(std::mem::take(rows), |row| row.time);
    }
    (keys, batches)
}
