//! Which bucket a measurement goes to.

use bson::{Bson, Document};

use super::counters::Counter;
use super::document;
use super::held::{Held, Refusal, Row};
use super::value;
use super::work::{Batch, Place, Work};
use super::{Disk, RowError, Stored, Written};

const DURATION_OVERFLOW: i32 = 159;
/// A stored bucket a query found whose `control.version` has no layout.
const INVALID_VERSION: i32 = 6540602;

/// Why a search ends the command.
pub enum Stop<E> {
    Disk(E),
    Error(RowError),
}

impl<E> From<E> for Stop<E> {
    fn from(error: E) -> Stop<E> {
        Stop::Disk(error)
    }
}

/// What looking on disk gave.
enum Found {
    /// The place among the held buckets.
    Bucket(usize),
    Nothing,
    /// A bucket of another series or a closed one: the new bucket does not open the series.
    Other,
}

impl<D: Disk> Work<'_, D> {
    /// Finds a bucket for each measurement. Nothing is written but old buckets that need compressing.
    pub fn search(&mut self, (place, rows): Batch) -> Result<(), Stop<D::Error>> {
        let was_idle = std::mem::replace(&mut self.series(place).idle, false);
        self.woken += i64::from(was_idle);
        let mut current = None;
        for row in rows {
            let at = match current {
                Some(at) if self.fits_current(place, at, &row) => at,
                _ => self.find(place, &row)?,
            };
            current = Some(at);
            self.choose(place, at, row);
        }
        Ok(())
    }

    fn fits_current(&mut self, place: Place, at: usize, row: &Row) -> bool {
        match self.ask(place, at, row) {
            Ok(()) => true,
            Err(refusal) => {
                self.series(place).held[at].mark = Some(refusal);
                false
            }
        }
    }

    fn ask(&mut self, place: Place, at: usize, row: &Row) -> Result<(), Refusal> {
        let bounds = self.bounds();
        let mut large = false;
        let answer = self.series(place).held[at].ask(&bounds, row, &mut large);
        self.count(Counter::KeptLarge, large.into());
        answer
    }

    fn choose(&mut self, place: Place, at: usize, row: Row) {
        let bounds = self.bounds();
        let held = &mut self.turn.groups[place.0].1.series[place.1].held[at];
        let is_first = held.pending.is_none();
        held.add(&bounds, row);
        let id = held.id;
        if is_first {
            self.chosen.push((place, id));
        }
        if self.changed.last() != Some(&(place, id)) {
            self.changed.push((place, id));
        }
    }

    /// The place of a held bucket that takes the measurement.
    fn find(&mut self, place: Place, row: &Row) -> Result<usize, Stop<D::Error>> {
        if self.only_new {
            return Ok(self.make(place, row, false));
        }
        let series = self.series_ref(place);
        let mut opens = series.held.is_empty() && !self.disturbed.contains(&place);
        self.forget_changed(place);

        let mut all_back = true;
        let mut out = Vec::new();
        for at in 0..self.series_ref(place).held.len() {
            let Err(refusal) = self.ask(place, at, row) else {
                // Those before it leave, which moves it down.
                let leaving = out.len();
                self.roll_out_all(place, out);
                return Ok(at - leaving);
            };
            let held = &mut self.series(place).held[at];
            match held.mark {
                Some(old) if old.is_final() || !refusal.is_final() => {
                    if !held.chosen && !held.stranded {
                        out.push(held.id);
                    }
                }
                _ => held.mark = Some(refusal),
            }
            // One that leaves counts by its old mark.
            all_back &= held.mark == Some(Refusal::Back);
        }
        self.roll_out_all(place, out);

        let mut found = self.fetch_note(place, row)?;
        if found.is_none() && all_back {
            found = Some(self.query(place, row)?);
        }
        match found {
            Some(Found::Bucket(at)) => match self.ask(place, at, row) {
                Ok(()) => return Ok(at),
                Err(refusal) => {
                    self.series(place).held[at].mark = Some(refusal);
                    opens = false;
                }
            },
            Some(Found::Other) => opens = false,
            Some(Found::Nothing) | None => {}
        }
        let held = &self.series_ref(place).held;
        let marked = held
            .iter()
            .filter(|h| h.mark.is_some() && !h.chosen && !h.stranded);
        let marked = marked.map(|held| held.id).collect();
        self.roll_out_all(place, marked);
        Ok(self.make(place, row, opens))
    }

    fn roll_out_all(&mut self, place: Place, ids: Vec<bson::oid::ObjectId>) {
        for id in ids {
            if let Some(at) = self.series_ref(place).position(id) {
                self.roll_out(place, at);
            }
        }
    }

    /// Forgets the held buckets that others have changed on disk, but those that take nothing anyway. The
    /// others are brought to the present era.
    fn forget_changed(&mut self, place: Place) {
        let ids = self.series_ref(place).held.iter();
        for id in self.shared.changed_of(&self.turn, ids) {
            let series = self.series_ref(place);
            let Some(at) = series.position(id) else {
                continue;
            };
            let held = &series.held[at];
            if !held.chosen && !held.mark.is_some_and(Refusal::is_final) {
                self.forget(place, at);
            }
        }
        let shared = self.shared;
        for held in &mut self.series(place).held {
            held.era = shared.renew(held.era);
        }
    }

    fn make(&mut self, place: Place, row: &Row, opens: bool) -> usize {
        let lowest = document::lowest_time(row.time, self.rounding_ms);
        let id = self.shared.new_id(lowest);
        let mut held = Held::new(id, lowest, self.names.meta_of(&row.document));
        held.opens_series = opens;
        self.shared.watch(&self.turn, id);
        self.make_room(place);
        self.hold(place, held, true)
    }

    /// At most one note is tried, the latest that is not after the measurement.
    fn fetch_note(&mut self, place: Place, row: &Row) -> Result<Option<Found>, Stop<D::Error>> {
        let bounds = self.bounds();
        let notes = &self.turn.groups[place.0].1.notes;
        let Some((&lowest, &note)) = notes.range(..=row.time).next_back() else {
            return Ok(None);
        };
        if bounds.check_time(lowest, row.time).is_err() {
            return Ok(None);
        }
        if note.frozen {
            self.count(Counter::Fetched, 1);
            self.count(Counter::FoundFrozen, 1);
            return Ok(Some(Found::Other));
        }
        self.shared.watch(&self.turn, note.id);
        let bucket = self.disk.by_id(&note.id);
        let result = bucket.map(|stored| self.take_noted(place, row, lowest, stored));
        if !matches!(result, Ok(Ok(Found::Bucket(_)))) {
            self.shared.unwatch(&self.turn, note.id);
        }
        Ok(Some(result??))
    }

    fn take_noted(
        &mut self,
        place: Place,
        row: &Row,
        lowest: i64,
        stored: Option<Stored>,
    ) -> Result<Found, D::Error> {
        let Some(stored) = stored else {
            // The note stays.
            self.count(Counter::FetchFailed, 1);
            return Ok(Found::Nothing);
        };
        self.count(Counter::Fetched, 1);
        if document::is_closed(&stored.bucket) {
            self.count(Counter::Frozen, 1);
            self.count(Counter::FoundClosed, 1);
            if let Some(note) = self.group(place).notes.get_mut(&lowest) {
                note.frozen = true;
            }
            return Ok(Found::Other);
        }
        let meta = self.names.meta_of(&row.document);
        if value::series_key(meta) != value::series_key(stored.bucket.get("meta")) {
            self.count(Counter::Collision, 1);
            return Ok(Found::Other);
        }
        let held = match self.compressed(stored)? {
            Some((stored, _)) => Held::reopen(stored, self.names.time).ok(),
            None => None,
        };
        let Some(held) = held else {
            self.count(Counter::FetchFailed, 1);
            self.drop_note(place, lowest);
            return Ok(Found::Nothing);
        };
        self.count(Counter::Reopened, 1);
        let at = self.hold(place, held, false);
        // The note itself may be among those that go.
        self.make_room(place);
        self.drop_note(place, lowest);
        Ok(Found::Bucket(at))
    }

    /// Looks for a bucket on disk.
    fn query(&mut self, place: Place, row: &Row) -> Result<Found, Stop<D::Error>> {
        if !self.may_query {
            return Ok(Found::Nothing);
        }
        if !self.disk.has_query_index()? {
            self.count(Counter::QueryFailed, 1);
            return Ok(Found::Nothing);
        }
        let Some(after) = row.time.checked_sub(self.span_ms) else {
            return Err(Stop::Error(RowError {
                index: row.index,
                code: DURATION_OVERFLOW,
                message: format!(
                    "Overflow while adding -{}ms to {}ms",
                    self.span_ms, row.time
                ),
            }));
        };
        let meta = self.names.meta_of(&row.document).map(value::sorted);
        let changes = self.shared.changes(&self.turn);
        let mut buckets = self.disk.candidates(meta.as_ref(), after, row.time)?;
        loop {
            let ranks = buckets.iter().enumerate().filter_map(|(at, stored)| {
                Some((self.rank(place, row, meta.as_ref(), &stored.bucket)?, at))
            });
            let Some((_, at)) = ranks.min() else {
                self.count(Counter::QueryFailed, 1);
                return Ok(Found::Nothing);
            };
            let stored = buckets.swap_remove(at);
            if value::series_key(meta.as_ref()) != value::series_key(stored.bucket.get("meta")) {
                self.count(Counter::Queried, 1);
                self.count(Counter::Collision, 1);
                return Ok(Found::Other);
            }
            if let Some(at) = self.take_queried(place, row, meta.as_ref(), changes, stored)? {
                return Ok(Found::Bucket(at));
            }
        }
    }

    /// Holds the bucket that a query found. `None`: it cannot be used after all.
    fn take_queried(
        &mut self,
        place: Place,
        row: &Row,
        meta: Option<&Bson>,
        changes: u64,
        stored: Stored,
    ) -> Result<Option<usize>, Stop<D::Error>> {
        let Ok(id) = stored.bucket.get_object_id("_id") else {
            return Ok(None);
        };
        let taken = self.take_watched(place, row, meta, changes, id, stored);
        if !matches!(taken, Ok(Some(_))) {
            self.shared.unwatch(&self.turn, id);
        }
        taken
    }

    fn take_watched(
        &mut self,
        place: Place,
        row: &Row,
        meta: Option<&Bson>,
        changes: u64,
        id: bson::oid::ObjectId,
        mut stored: Stored,
    ) -> Result<Option<usize>, Stop<D::Error>> {
        // The bucket the query returned was looked at: that is a bucket queried.
        self.count(Counter::Queried, 1);
        // A version with no layout cannot be reopened; mongod fails the insert
        // over such a bucket rather than freezing it (measured 8.2.12, 2026-12-29).
        if !matches!(document::version(&stored.bucket), Some(1..=3)) {
            return Err(Stop::Error(RowError {
                index: row.index,
                code: INVALID_VERSION,
                message: "Invalid bucket version".to_string(),
            }));
        }
        if self.shared.watch(&self.turn, id) != changes {
            // Something was changed between the query and now, and this bucket may be it.
            match self.disk.by_id(&id)? {
                Some(newer) if self.rank(place, row, meta, &newer.bucket).is_some() => {
                    stored = newer
                }
                _ => return Ok(None),
            }
        }
        let (stored, converted) = match self.compressed(stored)? {
            Some(pair) => pair,
            // A version-1 bucket that cannot be compressed is frozen, not reopened.
            None => {
                self.freeze(id);
                return Ok(None);
            }
        };
        // Compressing a version-1 bucket on disk counts as a second query.
        if converted {
            self.count(Counter::Queried, 1);
        }
        // A bucket frozen by an earlier reopen attempt is found marked frozen:
        // the query above still counted (and any conversion still happened on
        // disk), as mongod 8.2.12 does, but it is not reopened or re-checked.
        if self.shared.is_frozen(&self.turn, id) {
            self.count(Counter::FoundFrozen, 1);
            return Ok(None);
        }
        // A bucket whose contents do not match its control is frozen, as mongod
        // 8.2.12 does; with the strict validator off (`validator` not strict) it
        // is not held to its contents.
        if self.fails_validator(&stored.bucket) {
            self.count(Counter::ValidatorFailed, 1);
            self.freeze(id);
            return Ok(None);
        }
        let Ok(held) = Held::reopen(stored, self.names.time) else {
            return Ok(None);
        };
        self.count(Counter::Reopened, 1);
        let at = self.hold(place, held, false);
        self.make_room(place);
        Ok(Some(at))
    }

    /// Whether the collection's validator holds `bucket` to its contents and
    /// finds them inconsistent. False when there is no validator or it is not
    /// the strict one (the strict validator turned off).
    fn fails_validator(&self, bucket: &Document) -> bool {
        let Some(validator) = self.validator else {
            return false;
        };
        let print = |v: &Bson| v.to_string();
        matches!(
            crate::buckets::strict_verdict(validator, bucket, &print),
            Some(Some(_))
        )
    }

    /// The order among several buckets that a query may take. `None`: not this one. A full one is taken too:
    /// it then refuses, which is counted.
    fn rank(
        &self,
        place: Place,
        row: &Row,
        meta: Option<&Bson>,
        bucket: &Document,
    ) -> Option<(i64, i64, [u8; 12])> {
        let bounds = self.bounds();
        let time = self.names.time;
        let id = bucket.get_object_id("_id").ok()?;
        let lowest = document::time_in(bucket, "min", time)?;
        let good = !document::is_closed(bucket)
            && bounds.check_time(lowest, row.time).is_ok()
            && document::found_by(meta, bucket.get("meta"))
            && (value::len_of_document(bucket) as i64) < bounds.size
            && self.series_ref(place).position(id).is_none();
        good.then_some((lowest, document::time_in(bucket, "max", time)?, id.bytes()))
    }

    /// A bucket of version 1 is compressed and written first. `None`: it is left alone. True: it was one.
    fn compressed(&mut self, stored: Stored) -> Result<Option<(Stored, bool)>, D::Error> {
        let Stored { bucket, stamp } = stored;
        if document::version(&bucket) != Some(1) {
            return Ok(Some((Stored { bucket, stamp }, false)));
        }
        let count = document::count(&bucket, self.names.time);
        if count.is_none_or(|count| count >= self.settings.max_count) {
            return Ok(None);
        }
        let Ok(Some(new)) = document::compress(&bucket, self.names) else {
            return Ok(None);
        };
        let stamp = match self.disk.replace(&new, stamp)? {
            Written::Done(stamp) => stamp,
            Written::Gone | Written::Refused { .. } => return Ok(None),
        };
        self.converted.extend(new.get_object_id("_id"));
        let bucket = new;
        Ok(Some((Stored { bucket, stamp }, true)))
    }
}
