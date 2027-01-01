//! One command's work on its series: what it has chosen and written, and how buckets leave memory.

use std::sync::atomic::Ordering::Relaxed;

use bson::oid::ObjectId;

use super::counters::Counter;
use super::document::{Body, Names};
use super::held::{Bounds, Group, Held, Refusal, Row, Series};
use super::note_tree::place_of;
use super::shared::{Shared, Turn};
use super::{memory, Disk, RowError, Settings, Written};

/// The most bytes of a document.
const MAX_DOCUMENT: i64 = 16 << 20;
const TOO_LARGE: i32 = 10334;

/// One series among those of the command: the group, and the place in it.
pub type Place = (usize, usize);

/// Measurements of one series, sorted by time.
pub type Batch = (Place, Vec<Row>);

/// What came of the measurements of a command.
#[derive(Default)]
pub struct Outcome {
    pub errors: Vec<RowError>,
    /// Not written because another one failed. Only when the command is ordered.
    pub left: Vec<Row>,
    /// The whole command fails with the only error.
    pub refused: bool,
}

pub struct Work<'a, D: Disk> {
    pub shared: &'a Shared,
    pub disk: &'a D,
    pub names: Names<'a>,
    pub span_ms: i64,
    pub rounding_ms: i64,
    /// The validator a reopened bucket is held to (see [`super::Series::validator`]).
    pub validator: Option<&'a bson::Document>,
    pub settings: &'a Settings,
    pub turn: Turn,
    /// The bytes of the keys of the command's series, which it has for itself.
    pub own_keys: i64,
    /// What the chosen buckets take more while something waits, but for those that have `changed` since.
    pub waiting: i64,
    pub changed: Vec<(Place, ObjectId)>,
    /// The series that were idle and are not any more.
    pub woken: i64,
    /// Whether buckets on disk are looked for.
    pub may_query: bool,
    /// Only new buckets are used: others are too quick for this command.
    pub only_new: bool,
    /// The buckets chosen and not yet written, in that order.
    pub chosen: Vec<(Place, ObjectId)>,
    pub written: Vec<(Place, ObjectId)>,
    /// Series of which a bucket was lost to a change by others.
    pub disturbed: Vec<Place>,
    /// Buckets that were compressed on disk by this command.
    pub converted: Vec<ObjectId>,
    pub finished: bool,
}

/// What became of one write.
enum Wrote {
    Done,
    Gone,
    Refused(i32, String),
}

impl<'a, D: Disk> Work<'a, D> {
    pub fn count(&self, counter: Counter, n: i64) {
        self.shared.server.add(counter, n);
        self.turn.tally.add(counter, n);
    }

    pub fn group(&mut self, place: Place) -> &mut Group {
        &mut self.turn.groups[place.0].1
    }

    fn part(&self, place: Place) -> usize {
        self.turn.groups[place.0].1.part
    }

    pub fn series(&mut self, place: Place) -> &mut Series {
        &mut self.group(place).series[place.1]
    }

    pub fn series_ref(&self, place: Place) -> &Series {
        &self.turn.groups[place.0].1.series[place.1]
    }

    /// The held and noted buckets of the whole server.
    pub fn buckets(&self) -> i64 {
        self.shared.server.active.load(Relaxed)
    }

    pub fn bounds(&self) -> Bounds<'a> {
        Bounds {
            names: self.names,
            span_ms: self.span_ms,
            settings: self.settings,
            size: Bounds::size_for(self.settings, self.buckets()),
        }
    }

    // How buckets come and go.

    /// Holds a bucket. It must be watched already.
    pub fn hold(&mut self, place: Place, mut held: Held, is_new: bool) -> usize {
        let shared = self.shared;
        let part = self.part(place);
        let ticket = self.turn.ticket;
        let series = self.series(place);
        let opens = series.held.is_empty();
        if opens {
            series.opened_by = ticket;
        }
        held.has_key_of_series = is_new && series.opened_by == ticket;
        held.is_first = opens;
        held.memory = held.measure();
        shared.grow(&self.turn, 1, held.memory);
        let own = memory::of_meta(held.body.document().get("meta"));
        let mut series = std::mem::take(self.series(place));
        if opens {
            series.own_bytes = memory::SERIES + own;
        }
        series.held.push(held);
        shared.enter(&self.turn, part, &mut series);
        let at = series.held.len() - 1;
        *self.series(place) = series;
        at
    }

    pub fn forget(&mut self, place: Place, at: usize) -> Held {
        let part = self.part(place);
        let mut series = std::mem::take(self.series(place));
        let held = series.held.remove(at);
        let shared = self.shared;
        shared.leave(&self.turn, part, &held, &mut series);
        *self.series(place) = series;
        shared.grow(&self.turn, -1, -held.memory);
        held
    }

    /// A marked bucket leaves: for a note when its measurement came too late, else for good.
    pub fn roll_out(&mut self, place: Place, at: usize) {
        let held = self.forget(place, at);
        let Some(mark) = held.mark else {
            return;
        };
        self.count(mark.counter(), 1);
        if mark == Refusal::Back {
            self.note(place, &held);
        }
    }

    /// A stored bucket a reopen attempt refused is frozen: it is counted, and
    /// its `_id` is remembered so that a later query which finds it reports it
    /// marked frozen rather than reopening it (as `mongod`'s bucket-state
    /// registry does -- kept by `_id`, so it survives the bucket being deleted
    /// and another stored at the same `_id`).
    pub fn freeze(&mut self, id: ObjectId) {
        self.count(Counter::Frozen, 1);
        self.shared.freeze_bucket(&self.turn, id);
    }

    fn note(&mut self, place: Place, held: &Held) {
        if self.group(place).note(held) {
            let noted = place_of(self.group(place).number, held.lowest);
            self.shared.grow(&self.turn, 1, 0);
            self.shared
                .with_notes(self.part(place), |notes| notes.insert(noted));
        }
    }

    pub fn drop_note(&mut self, place: Place, lowest: i64) {
        if self.group(place).notes.remove(&lowest).is_some() {
            let noted = place_of(self.group(place).number, lowest);
            self.shared.grow(&self.turn, -1, 0);
            self.shared
                .with_notes(self.part(place), |notes| notes.remove(noted));
        }
    }

    /// After a bucket was made or reopened: frees some when memory is over the threshold.
    pub fn make_room(&mut self, place: Place) {
        let settings = self.settings;
        let limit = match settings.expiry_threshold {
            ..=0 => return,
            percent @ 1..=100 => {
                (i128::from(settings.machine_bytes) * i128::from(percent) / 100) as i64
            }
            bytes => bytes,
        };
        for (place, id) in std::mem::take(&mut self.changed) {
            let series = self.series(place);
            let Some(at) = series.position(id) else {
                continue;
            };
            let held = &mut series.held[at];
            let waiting = held.waiting();
            self.waiting += waiting - std::mem::replace(&mut held.waiting_known, waiting);
        }
        for _ in 0..=settings.expiry_attempts {
            let used = self.shared.server.memory.load(Relaxed) + self.own_keys + self.waiting
                - self.woken * memory::IDLE;
            if used <= limit {
                return;
            }
            if !self.free_idle(place) && !self.free_note(place) {
                return;
            }
        }
    }

    /// Frees a bucket of the series of this part of memory that is idle for the longest time, also when it is
    /// to be used later in this command. False: none is idle.
    fn free_idle(&mut self, place: Place) -> bool {
        let part = self.part(place);
        let groups = self.turn.groups.iter().enumerate();
        let own = groups.filter(|(_, (_, group))| group.part == part);
        let own = own.flat_map(|(at, (_, group))| {
            let idle = group.idle();
            idle.map(move |(series, stamp)| (stamp, (at, series)))
        });
        let own = own.min();
        let other = self.shared.next(part, false);
        let Some((stamp, idle)) = own else {
            if other.is_some() {
                self.shared.free_one(part, false);
            }
            return other.is_some();
        };
        if other.is_some_and(|other| other < stamp) {
            self.shared.free_one(part, false);
            return true;
        }
        let Some(at) = self.series_ref(idle).idle_at() else {
            return false;
        };
        self.series(idle).idle = false;
        self.woken += 1;
        let held = &self.series_ref(idle).held[at];
        let changed = self
            .shared
            .changed_of(&self.turn, std::iter::once(held))
            .len();
        let held = self.forget(idle, at);
        if changed == 0 {
            self.count(Counter::NotedMemory, 1);
            self.note(idle, &held);
        }
        true
    }

    /// Forgets a note of this part of memory: the latest one of the first series there that has any.
    /// False: there is none.
    fn free_note(&mut self, place: Place) -> bool {
        let part = self.part(place);
        let groups = self.turn.groups.iter().enumerate();
        let own = groups.filter(|(_, (_, group))| group.part == part && !group.notes.is_empty());
        let own = own.map(|(at, (_, group))| (group.number, at)).min();
        let other = self.shared.next(part, true);
        let Some((_, at)) = own.filter(|own| other.is_none_or(|other| own.0 < other)) else {
            if other.is_some() {
                self.shared.free_one(part, true);
            }
            return other.is_some();
        };
        let from = (at, 0);
        if let Some((&lowest, _)) = self.group(from).notes.last_key_value() {
            self.drop_note(from, lowest);
        }
        self.count(Counter::ClosedMemory, 1);
        true
    }

    // Writing.

    fn held(&mut self, (place, id): (Place, ObjectId)) -> Option<&mut Held> {
        let series = self.series(place);
        let at = series.position(id)?;
        series.held.get_mut(at)
    }

    /// Forgets a chosen bucket and gives its measurements back.
    fn lose(&mut self, (place, id): (Place, ObjectId)) -> Vec<Row> {
        match self.series(place).position(id) {
            Some(at) => self.forget(place, at).give_back(),
            None => Vec::new(),
        }
    }

    /// Writes what was chosen. Gives the measurements whose bucket was gone: they are to be searched again.
    pub fn write(&mut self, ordered: bool, outcome: &mut Outcome) -> Result<Vec<Batch>, D::Error> {
        let chosen = std::mem::take(&mut self.chosen);
        self.changed.clear();
        self.waiting = 0;
        if ordered || self.turn.groups.len() == 1 {
            self.shared.writes(&self.turn, None);
        }
        if ordered {
            self.write_together(chosen, outcome)
        } else {
            self.write_in_turn(chosen, outcome)
        }
    }

    /// All documents are made before the first is written, so that one that is too large stops them all.
    fn write_together(
        &mut self,
        chosen: Vec<(Place, ObjectId)>,
        outcome: &mut Outcome,
    ) -> Result<Vec<Batch>, D::Error> {
        let names = self.names;
        let mut doubtful = false;
        for &bucket in &chosen {
            doubtful |= self
                .held(bucket)
                .is_some_and(|held| held.may_exceed(MAX_DOCUMENT));
        }
        let mut before: Vec<Option<Body>> = Vec::new();
        let mut turned = Vec::with_capacity(chosen.len());
        for (at, &bucket) in chosen.iter().enumerate() {
            let Some(held) = self.held(bucket) else {
                continue;
            };
            let is_old = held.body.count() > 0;
            before.push((doubtful && is_old).then(|| held.body.clone()));
            turned.push(held.build(names));
            if held.body.size() > MAX_DOCUMENT {
                self.count_too_large(is_old);
                outcome.left.extend(self.lose(bucket));
                for (other, &bucket) in chosen.iter().enumerate().filter(|&(other, _)| other != at)
                {
                    let rows = self.undo(bucket, before.get_mut(other));
                    outcome.left.extend(rows);
                }
                return Ok(Vec::new());
            }
        }
        let mut again = Vec::new();
        let each = chosen.iter().zip(turned).enumerate();
        for (at, (&bucket, turned)) in each {
            match self.write_one(bucket, turned)? {
                Wrote::Done => {}
                Wrote::Gone => again.push((bucket.0, self.lose(bucket))),
                Wrote::Refused(code, _) => {
                    self.count_refused(bucket, code);
                    outcome.left.extend(self.lose(bucket));
                    for (other, &bucket) in chosen.iter().enumerate().skip(at + 1) {
                        // Without a copy the bucket is ahead of the disk and must go.
                        let rows = match before.get_mut(other) {
                            Some(copy @ Some(_)) => self.undo(bucket, Some(copy)),
                            _ => self.lose(bucket),
                        };
                        outcome.left.extend(rows);
                    }
                    break;
                }
            }
        }
        if !outcome.left.is_empty() {
            outcome
                .left
                .extend(again.drain(..).flat_map(|(_, rows)| rows));
        }
        Ok(again)
    }

    /// Brings a chosen bucket back to what it was before the command; a new one goes. `before` has the
    /// body when it was built since.
    fn undo(&mut self, bucket: (Place, ObjectId), before: Option<&mut Option<Body>>) -> Vec<Row> {
        let Some(held) = self.held(bucket) else {
            return Vec::new();
        };
        if let Some(body) = before {
            match body.take() {
                Some(body) => held.body = body,
                None => return self.lose(bucket),
            }
        }
        if held.body.count() == 0 {
            return self.lose(bucket);
        }
        held.give_back()
    }

    /// Gives up all that was chosen and not written.
    pub fn undo_all(&mut self) {
        for bucket in std::mem::take(&mut self.chosen) {
            self.undo(bucket, None);
        }
    }

    /// Each bucket is made and written in turn. After one that fails all later ones fail with its message.
    fn write_in_turn(
        &mut self,
        chosen: Vec<(Place, ObjectId)>,
        outcome: &mut Outcome,
    ) -> Result<Vec<Batch>, D::Error> {
        let names = self.names;
        let mut again = Vec::new();
        let mut failed: Option<(i32, String)> = None;
        let mut writes = None;
        for bucket in chosen {
            let (group, _) = bucket.0;
            if self.turn.groups.len() > 1 && writes != Some(group) {
                writes = Some(group);
                self.shared.writes(&self.turn, writes);
            }
            let Some(held) = self.held(bucket) else {
                continue;
            };
            let rows = if failed.is_some() {
                // A new bucket stays in memory without measurements.
                held.stranded |= held.body.count() == 0;
                held.opens_series = false;
                held.give_back()
            } else {
                let is_old = held.body.count() > 0;
                let turned = held.build(names);
                let size = held.body.size();
                let wrote = if size > MAX_DOCUMENT {
                    Wrote::Refused(TOO_LARGE, too_large(is_old, size))
                } else {
                    self.write_one(bucket, turned)?
                };
                match wrote {
                    Wrote::Done => continue,
                    Wrote::Gone => {
                        again.push((bucket.0, self.lose(bucket)));
                        continue;
                    }
                    Wrote::Refused(code, message) => {
                        self.count_refused(bucket, code);
                        failed = Some((code, message));
                        self.lose(bucket)
                    }
                }
            };
            if let Some((code, message)) = &failed {
                outcome.errors.extend(rows.iter().map(|row| RowError {
                    index: row.index,
                    code: *code,
                    message: message.clone(),
                }));
            }
        }
        Ok(again)
    }

    fn write_one(&mut self, bucket: (Place, ObjectId), turned: bool) -> Result<Wrote, D::Error> {
        let (place, id) = bucket;
        let held = self.series_ref(place).position(id);
        let held = held.map(|at| &self.series_ref(place).held[at]);
        let changed = !self
            .shared
            .changed_of(&self.turn, held.into_iter())
            .is_empty();
        let disk = self.disk;
        let Some(held) = self.held(bucket) else {
            return Ok(Wrote::Done);
        };
        let rows = held.pending.iter().flat_map(|p| &p.rows);
        disk.adds(rows.map(|row| row.index).collect());
        let waiting = held.pending.as_ref().map_or(0, |p| p.rows.len() as u64);
        let before = held.body.count() - waiting;
        let answer = if changed {
            Written::Gone
        } else if before == 0 {
            disk.insert(held.body.document())?
        } else {
            disk.replace(held.body.document(), held.stamp)?
        };
        match answer {
            Written::Done(stamp) => held.stamp = stamp,
            Written::Gone => {
                self.disturbed.push(place);
                return Ok(Wrote::Gone);
            }
            Written::Refused { code, message } => return Ok(Wrote::Refused(code, message)),
        }
        let measurements = held.settle() as i64;
        let opens_series = std::mem::take(&mut held.opens_series);
        held.is_as_read = false;
        let memory = held.measure();
        let more = memory - std::mem::replace(&mut held.memory, memory);
        self.shared.grow(&self.turn, 0, more);
        let kind = if before == 0 {
            Counter::Inserts
        } else {
            Counter::Updates
        };
        self.count(kind, 1);
        self.count(Counter::Commits, 1);
        self.count(Counter::Measurements, measurements);
        self.count(Counter::OpenedForMeta, opens_series.into());
        self.count(Counter::Unsorted, turned.into());
        self.written.push(bucket);
        Ok(Wrote::Done)
    }

    fn count_too_large(&self, is_old: bool) {
        let counter = if is_old {
            Counter::TooLargeUpdate
        } else {
            Counter::TooLargeInsert
        };
        self.count(counter, 1);
    }

    /// The bucket was built.
    fn count_refused(&mut self, bucket: (Place, ObjectId), code: i32) {
        if code == TOO_LARGE {
            let is_old = self.held(bucket).is_some_and(|held| {
                let waiting = held.pending.as_ref().map_or(0, |p| p.rows.len() as u64);
                held.body.count() > waiting
            });
            self.count_too_large(is_old);
        }
    }

    /// The end of a command that the disk took: used buckets with a mark are rolled out.
    pub fn finish(&mut self) {
        for (place, id) in std::mem::take(&mut self.written) {
            let Some(at) = self.series_ref(place).position(id) else {
                // Written twice and rolled out already.
                continue;
            };
            let held = &self.series_ref(place).held[at];
            let (marked, stranded) = (held.mark.is_some(), held.stranded);
            if marked && !stranded {
                self.roll_out(place, at);
            }
            let stamp = self.shared.now();
            let series = self.series(place);
            series.last = Some(id);
            series.idle = !marked && !stranded;
            series.stamp = stamp;
        }
        for (_, group) in &mut self.turn.groups {
            let held = group.series.iter_mut().flat_map(|s| &mut s.held);
            held.for_each(|held| held.chosen = false);
        }
        self.finished = true;
    }
}

impl<D: Disk> Drop for Work<'_, D> {
    fn drop(&mut self) {
        if !self.finished {
            // What the disk has of the buckets of this command is not known: they are found again there.
            for group in 0..self.turn.groups.len() {
                for place in [(group, 0), (group, 1)] {
                    for at in (0..self.series_ref(place).held.len()).rev() {
                        let held = &self.series_ref(place).held[at];
                        if held.chosen || self.converted.contains(&held.id) {
                            self.forget(place, at);
                        }
                    }
                }
            }
        }
        self.shared.end_turn(&mut self.turn);
    }
}

fn too_large(is_old: bool, size: i64) -> String {
    if is_old {
        format!(
            "Plan executor error during update :: caused by :: \
             Resulting document after update is larger than {MAX_DOCUMENT}"
        )
    } else {
        format!("object to insert too large. size in bytes: {size}, max size: {MAX_DOCUMENT}")
    }
}
