//! A bucket held in memory, and all that memory has of one series.

use std::collections::BTreeMap;

use bson::oid::ObjectId;
use bson::{Bson, Document};

use super::counters::Counter;
use super::document::{self, Body, Limits, Names, Unusable};
use super::ledger::Table;
use super::memory::{self, Footprint};
use super::{value, Settings, Stamp, Stored};

/// A bucket over this estimate takes nothing more, however few measurements it has.
const FAR_TOO_LARGE: i64 = 12 << 20;

/// A measurement of the current command.
#[derive(Debug)]
pub struct Row {
    /// Its place in the command.
    pub index: usize,
    pub time: i64,
    pub document: Document,
}

/// Why a held bucket does not take a measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Back,
    Forward,
    Count,
    Size,
    Pressure,
    Schema,
}

impl Refusal {
    /// A bucket refused for its time may take other measurements; for any other reason it takes none.
    pub fn is_final(self) -> bool {
        !matches!(self, Refusal::Back | Refusal::Forward)
    }

    /// What is counted when the bucket is rolled out.
    pub fn counter(self) -> Counter {
        match self {
            Refusal::Back => Counter::NotedBackward,
            Refusal::Forward => Counter::ClosedForward,
            Refusal::Count => Counter::ClosedCount,
            Refusal::Size => Counter::ClosedSize,
            Refusal::Pressure => Counter::ClosedPressure,
            Refusal::Schema => Counter::ClosedSchema,
        }
    }
}

/// What a bucket is asked against.
#[derive(Clone, Copy)]
pub struct Bounds<'a> {
    pub names: Names<'a>,
    pub span_ms: i64,
    pub settings: &'a Settings,
    /// The most bytes of the estimate: the setting, or less when many buckets share the cache.
    pub size: i64,
}

impl Bounds<'_> {
    pub fn size_for(settings: &Settings, buckets: i64) -> i64 {
        let share = settings.cache_bytes / 2 / buckets.max(1);
        settings.max_size.min(settings.min_size.max(share))
    }

    /// Whether a bucket from `lowest` on has room for `time`.
    pub fn check_time(&self, lowest: i64, time: i64) -> Result<(), Refusal> {
        if time < lowest {
            Err(Refusal::Back)
        } else if i128::from(time) >= i128::from(lowest) + i128::from(self.span_ms) {
            Err(Refusal::Forward)
        } else {
            Ok(())
        }
    }
}

/// The measurements of the current command that a bucket was chosen for. Dropping them brings the bucket
/// back to what is on disk.
#[derive(Debug)]
pub struct Pending {
    pub rows: Vec<Row>,
    limits: Limits,
    footprint: Footprint,
    /// The estimate of the fields that are new, and that of the values.
    fields: i64,
    values: i64,
    mark_before: Option<Refusal>,
}

#[derive(Debug)]
pub struct Held {
    pub id: ObjectId,
    pub lowest: i64,
    pub body: Body,
    /// That of the bucket on disk. A new one has none yet.
    pub stamp: Stamp,
    limits: Limits,
    footprint: Footprint,
    /// The estimate without the compressed columns.
    fixed: i64,
    pub pending: Option<Pending>,
    pub mark: Option<Refusal>,
    /// Its first write counts as opened for a new series.
    pub opens_series: bool,
    /// It was kept open for its few measurements, and that was counted.
    kept_large: bool,
    /// Its first command failed before its turn came. It stays, whatever its mark, and is never idle.
    pub stranded: bool,
    /// It was chosen in the current command.
    pub chosen: bool,
    /// It was made in the command that opened the series, and has its key in common with it.
    pub has_key_of_series: bool,
    /// It came first of the held ones of its series.
    pub is_first: bool,
    /// It came from disk, and nothing was written of it since.
    pub is_as_read: bool,
    /// The last answer of [`Held::waiting`] that is in the sum of the command.
    pub waiting_known: i64,
    /// The era it was made or last looked at in.
    pub era: u64,
    /// The number of the watch that tells of changes by others.
    pub watch: u64,
    /// The bytes that are counted for it.
    pub memory: i64,
}

impl Held {
    pub fn new(id: ObjectId, lowest: i64, meta: Option<&Bson>) -> Held {
        Held {
            id,
            lowest,
            body: Body::new(id, meta),
            stamp: 0,
            limits: Limits::default(),
            footprint: Footprint::default(),
            fixed: document::estimate_empty(meta),
            pending: None,
            mark: None,
            opens_series: false,
            kept_large: false,
            stranded: false,
            chosen: false,
            has_key_of_series: false,
            is_first: false,
            is_as_read: false,
            waiting_known: 0,
            era: 0,
            watch: 0,
            memory: 0,
        }
    }

    /// Takes up a compressed bucket from disk.
    pub fn reopen(stored: Stored, time: &str) -> Result<Held, Unusable> {
        let Stored { bucket, stamp } = stored;
        let id = bucket.get_object_id("_id");
        let id = id.map_err(|_| Unusable::Form("_id"))?;
        let lowest = document::time_in(&bucket, "min", time);
        let lowest = lowest.ok_or(Unusable::Form("control.min"))?;
        let limits = Limits::of(&bucket).ok_or(Unusable::Form("control"))?;
        let body = Body::open(bucket, time)?;
        Ok(Held {
            id,
            lowest,
            footprint: Footprint::of(&limits.min, &limits.max),
            limits,
            fixed: body.size() - body.compressed(),
            body,
            stamp,
            pending: None,
            mark: None,
            opens_series: false,
            kept_large: false,
            stranded: false,
            chosen: false,
            has_key_of_series: false,
            is_first: false,
            is_as_read: true,
            waiting_known: 0,
            era: 0,
            watch: 0,
            memory: 0,
        })
    }

    /// Nothing was written of it, and nothing waits.
    pub fn is_empty(&self) -> bool {
        self.body.count() == 0 && self.pending.is_none()
    }

    fn count(&self) -> u64 {
        self.body.count() + self.pending.as_ref().map_or(0, |p| p.rows.len() as u64)
    }

    /// The smallest values with those that wait.
    fn min(&self) -> &Document {
        let pending = self.pending.as_ref();
        &pending.map_or(&self.limits, |p| &p.limits).min
    }

    /// The estimate of what a measurement adds: for fields not seen before, and for its values.
    fn cost(&self, bounds: &Bounds, row: &Row) -> (i64, i64) {
        let (min, at) = (self.min(), self.count());
        let (mut fields, mut values) = (0, 0);
        for (name, v) in &row.document {
            if bounds.names.meta == Some(name) {
                continue;
            }
            values += document::estimate_value(at, v, bounds.settings.large_measurement);
            if !min.contains_key(name) {
                fields += document::estimate_field(name, v);
            }
        }
        (fields, values)
    }

    /// Whether the measurement fits. `large` becomes true when the bucket is over its size and is kept for its
    /// few measurements for the first time, also when it then refuses for another reason.
    pub fn ask(&mut self, bounds: &Bounds, row: &Row, large: &mut bool) -> Result<(), Refusal> {
        if let Some(mark) = self.mark.filter(|mark| mark.is_final()) {
            return Err(mark);
        }
        bounds.check_time(self.lowest, row.time)?;
        let settings = bounds.settings;
        if self.count() >= settings.max_count {
            return Err(Refusal::Count);
        }
        let waiting = self.pending.as_ref().map_or(0, |p| p.fields + p.values);
        let (fields, values) = self.cost(bounds, row);
        let size = self.fixed + self.body.compressed() + waiting + fields + values;
        if size > bounds.size {
            if bounds.size < settings.max_size {
                return Err(Refusal::Pressure);
            }
            if self.count() >= settings.min_count || size > FAR_TOO_LARGE {
                return Err(Refusal::Size);
            }
            *large = !std::mem::replace(&mut self.kept_large, true);
        }
        let min = self.min();
        let conflict = |(name, v): (&String, &Bson)| {
            let seen = min.get(name).filter(|_| bounds.names.meta != Some(name));
            seen.is_some_and(|seen| value::conflict(seen, v))
        };
        if row.document.iter().any(conflict) {
            return Err(Refusal::Schema);
        }
        Ok(())
    }

    /// Makes the measurement wait for the writing.
    pub fn add(&mut self, bounds: &Bounds, row: Row) {
        let (fields, values) = self.cost(bounds, &row);
        self.chosen = true;
        let pending = self.pending.get_or_insert_with(|| Pending {
            rows: Vec::new(),
            limits: self.limits.clone(),
            footprint: self.footprint.clone(),
            fields: 0,
            values: 0,
            mark_before: self.mark,
        });
        pending.fields += fields;
        pending.values += values;
        let limits = &mut pending.limits;
        limits.add(bounds.names, self.lowest, &row.document);
        let footprint = &mut pending.footprint;
        footprint.add(bounds.names, &row.document, &limits.min, &limits.max);
        pending.rows.push(row);
    }

    /// Whether the document may come out larger than `limit` with what waits.
    pub fn may_exceed(&self, limit: i64) -> bool {
        let Some(pending) = &self.pending else {
            return false;
        };
        let size = |row: &Row| value::len_of_document(&row.document) as i64;
        let raw: i64 = pending.rows.iter().map(size).sum();
        // A value stands in the smallest values, the greatest, and compressed with little around it.
        self.body.size() + 4 * raw + 4096 > limit
    }

    /// Puts what waits into the document. True: it turned unsorted. The rows stay until [`Held::settle`].
    pub fn build(&mut self, names: Names) -> bool {
        let Some(pending) = &self.pending else {
            return false;
        };
        let rows = pending.rows.iter().map(|row| &row.document);
        self.body.add(names, rows, &pending.limits)
    }

    /// What waited is on disk. Gives the number of measurements.
    pub fn settle(&mut self) -> usize {
        let Some(pending) = self.pending.take() else {
            return 0;
        };
        self.fixed += pending.fields;
        self.limits = pending.limits;
        self.footprint = pending.footprint;
        self.footprint.settle();
        self.waiting_known = 0;
        pending.rows.len()
    }

    /// Gives back what waits. The document must not have been built.
    pub fn give_back(&mut self) -> Vec<Row> {
        self.chosen = false;
        let Some(pending) = self.pending.take() else {
            return Vec::new();
        };
        self.mark = pending.mark_before;
        self.waiting_known = 0;
        pending.rows
    }

    /// The memory it takes more while something waits.
    pub fn waiting(&self) -> i64 {
        let Some(pending) = &self.pending else {
            return 0;
        };
        let key = if self.body.count() > 0 {
            0
        } else if self.has_key_of_series && !self.is_first {
            memory::EMPTY_KEY
        } else {
            // Until it is written, this stands for its key, or for that of the series it opened.
            memory::EMPTY_KEY - memory::of_meta(self.body.document().get("meta"))
        };
        key + self.footprint.waiting(&pending.limits.min)
    }

    /// The memory it takes when nothing waits. What it shares with its series is counted there.
    pub fn measure(&self) -> i64 {
        let key = if self.has_key_of_series {
            0
        } else {
            memory::of_meta(self.body.document().get("meta"))
        };
        let columns = if self.is_as_read {
            self.body.read_memory()
        } else {
            self.body.memory()
        };
        key + self.footprint.total(columns)
    }
}

/// A bucket of which only the place on disk is known.
#[derive(Clone, Copy, Debug)]
pub struct Note {
    pub id: ObjectId,
    /// It was found closed when it was fetched.
    pub frozen: bool,
}

/// The held buckets of one series.
#[derive(Debug, Default)]
pub struct Series {
    /// In the order in which they came into memory.
    pub held: Vec<Held>,
    /// The bucket written last is still held, and no command uses the series.
    pub idle: bool,
    /// That bucket, the only one that can be freed.
    pub last: Option<ObjectId>,
    /// When it became idle.
    pub stamp: u64,
    /// The bytes of the series itself, as long as it holds a bucket.
    pub own_bytes: i64,
    /// The command that brought its first held bucket.
    pub opened_by: u64,
    /// The server's list of its buckets.
    list: Table,
}

impl Series {
    /// After a bucket came: the bytes that the series grew by.
    pub fn shared_after_one_came(&mut self) -> i64 {
        let own = if self.held.len() == 1 {
            self.own_bytes
        } else {
            0
        };
        own + self.list.add()
    }

    /// After a bucket went: the same, negative.
    pub fn shared_after_one_went(&mut self) -> i64 {
        self.list.remove();
        if self.held.is_empty() {
            -(self.own_bytes + std::mem::take(&mut self.list).bytes())
        } else {
            0
        }
    }

    pub fn list_bytes(&self) -> i64 {
        self.list.bytes()
    }

    /// The place of the bucket that can be freed.
    pub fn idle_at(&self) -> Option<usize> {
        self.position(self.last?).filter(|_| self.idle)
    }

    pub fn position(&self, id: ObjectId) -> Option<usize> {
        self.held.iter().position(|held| held.id == id)
    }
}

/// What one turn covers: a series and its notes. Missing and null are two series with common notes.
#[derive(Debug, Default)]
pub struct Group {
    /// The second is used only for a missing metaField, when null is the first.
    pub series: [Series; 2],
    /// By lowest time.
    pub notes: BTreeMap<i64, Note>,
    /// How many of its series were counted as open and as idle.
    pub counted: (i64, i64),
    /// Tells it from all others. Notes in the same part of memory stand in this order.
    pub number: u64,
    /// The part of memory that its series are in.
    pub part: usize,
}

impl Group {
    pub fn new(number: u64, part: usize) -> Group {
        Group {
            number,
            part,
            ..Group::default()
        }
    }

    /// Notes a bucket that is not held any more. False: it is empty, or there is one of the same lowest time.
    pub fn note(&mut self, held: &Held) -> bool {
        let is_new = !held.is_empty() && !self.notes.contains_key(&held.lowest);
        if is_new {
            let note = Note {
                id: held.id,
                frozen: false,
            };
            self.notes.insert(held.lowest, note);
        }
        is_new
    }

    pub fn is_empty(&self) -> bool {
        self.notes.is_empty() && self.series.iter().all(|s| s.held.is_empty())
    }

    /// The places of the idle series, and since when they are.
    pub fn idle(&self) -> impl Iterator<Item = (usize, u64)> + '_ {
        let series = self.series.iter().enumerate();
        series
            .filter(|(_, s)| s.idle_at().is_some())
            .map(|(at, s)| (at, s.stamp))
    }

    /// Held and noted ones.
    pub fn buckets(&self) -> i64 {
        let held: usize = self.series.iter().map(|s| s.held.len()).sum();
        (held + self.notes.len()) as i64
    }

    /// The series with a held bucket, and the idle ones of them.
    pub fn open_and_idle(&self) -> (i64, i64) {
        let open = self.series.iter().filter(|s| !s.held.is_empty());
        let idle = open.clone().filter(|s| s.idle_at().is_some());
        (open.count() as i64, idle.count() as i64)
    }
}
