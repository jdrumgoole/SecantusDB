//! What all connections share, and the turns by which one command at a time works on a series.
//!
//! A command takes its turn for all its series at once, in one queue for each series. While it has the turn,
//! the buckets of the series are its own and not in the shared state, so searching, compressing and writing
//! need no lock. Queues are joined under the lock, all in one go, so two commands never wait for each other.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, Hash, RandomState};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use bson::{oid::ObjectId, Bson};

use super::counters::{Counter, Tally};
use super::document;
use super::held::{Group, Held, Series};
use super::ledger::{Eras, Ledger, Table, Tables};
use super::memory;
use super::note_tree::{place_of, NoteTree};
use super::remains::Remains;
use super::value::series_key;

/// Memory is freed only among series that fall into the same part.
const PARTS: usize = 32;

/// A collection, or a series with its collection before it.
pub type Key = Arc<[u8]>;

pub struct Shared {
    state: Mutex<State>,
    pub server: Tally,
    /// The 8 last bytes of the next `_id`.
    next_id: AtomicU64,
    hasher: RandomState,
    clock: AtomicU64,
    /// The parts of the first series and their order there, when they are given.
    parts: Option<Vec<(usize, u32)>>,
}

#[derive(Default)]
struct State {
    /// Who waits for a series or has it; the first one has it. They outlive the collection.
    turns: HashMap<Key, VecDeque<u64>>,
    sleepers: HashMap<u64, Arc<Condvar>>,
    /// The commands that write at the moment, and the one series they write, or none for all of theirs.
    writers: HashMap<u64, Option<Key>>,
    next_ticket: u64,
    collections: HashMap<Key, Collection>,
    next_serial: u64,
    parts: Vec<Part>,
    ledger: Ledger,
    /// The collections with counters, those of dropped databases too.
    counted: Table,
    groups_made: u64,
    /// The series so far, when their parts are given.
    given: HashMap<Key, usize>,
}

struct Collection {
    /// Tells it from a collection of the same id that was forgotten.
    serial: u64,
    tally: Arc<Tally>,
    /// The series that no command has at the moment.
    groups: HashMap<Key, Box<Group>>,
    /// All held buckets, and those that are fetched at the moment.
    held: HashMap<ObjectId, Watched>,
    watches: u64,
    /// Grows with every change by others.
    changes: u64,
    /// The `_id`s of buckets a reopen attempt refused (a validator failure):
    /// a later query that finds one of them reports it marked frozen rather
    /// than reopening it, as `mongod`'s bucket-state registry does. It is kept
    /// by `_id` and survives a direct write to the bucket (the window's bucket
    /// being deleted and another stored at the same `_id`), but goes with the
    /// collection when it is dropped (measured against mongod 8.2.12).
    frozen: HashSet<ObjectId>,
}

impl Collection {
    fn is_changed(&self, held: &Held) -> bool {
        let watched = self.held.get(&held.id);
        // Without a watch of its own: the bucket went to another series.
        watched.is_none_or(|w| w.changed || w.number != held.watch)
    }

    /// The bucket is not held any more. True: others have changed it.
    fn end_watch(&mut self, held: &Held) -> bool {
        let changed = self.is_changed(held);
        if self
            .held
            .get(&held.id)
            .is_some_and(|w| w.number == held.watch)
        {
            self.held.remove(&held.id);
        }
        changed
    }
}

#[derive(Clone, Default)]
struct Watched {
    /// Tells this watch from others of the same bucket: with a new meta value another series may hold it.
    number: u64,
    /// Something else changed it on disk.
    changed: bool,
    /// The series that holds it, and whether it still has that metaField value on disk.
    series: Option<Key>,
    is_there: bool,
}

/// A series that memory can be freed from.
enum Free {
    /// Collection, group of series, and series in it when it is one that holds buckets.
    There(Key, Key, usize),
    /// Of a dropped collection.
    Dropped(Remains),
}

/// In the order in which they are freed.
type Freed = BTreeMap<u64, Free>;

#[derive(Default)]
struct Part {
    /// By the time since when they are idle.
    idle: Freed,
    /// By the number of the group.
    noted: Freed,
    tables: Tables,
}

impl Part {
    /// From the lists of what can be freed.
    fn take_out(&mut self, group: &Group) {
        for (_, stamp) in group.idle() {
            self.idle.remove(&stamp);
        }
        self.noted.remove(&group.number);
    }

    fn put_in(&mut self, group: &Group, collection: &Key, key: &Key) {
        for (at, stamp) in group.idle() {
            let place = Free::There(collection.clone(), key.clone(), at);
            self.idle.insert(stamp, place);
        }
        if !group.notes.is_empty() {
            let place = Free::There(collection.clone(), key.clone(), 0);
            self.noted.insert(group.number, place);
        }
    }
}

/// A command's turn on some series of one collection.
pub struct Turn {
    /// Tells the command from all others.
    pub ticket: u64,
    pub collection: Key,
    serial: u64,
    pub tally: Arc<Tally>,
    pub groups: Vec<(Key, Box<Group>)>,
}

impl Shared {
    pub fn new(given: Option<Vec<(usize, u32)>>) -> Shared {
        let hasher = RandomState::new();
        let parts = (0..PARTS).map(|_| Part::default()).collect();
        Shared {
            state: Mutex::new(State {
                parts,
                ..State::default()
            }),
            server: Tally::with_memory(memory::EMPTY),
            next_id: AtomicU64::new(hasher.hash_one(std::process::id())),
            hasher,
            clock: AtomicU64::new(0),
            parts: given,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing under this lock leaves the state half changed when it panics.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn new_id(&self, lowest: i64) -> ObjectId {
        let mut bytes = [0; 12];
        bytes[..4].copy_from_slice(&document::seconds_of_id(lowest));
        bytes[4..].copy_from_slice(&self.next_id.fetch_add(1, Relaxed).to_be_bytes());
        ObjectId::from_bytes(bytes)
    }

    /// A number greater than all before.
    pub fn now(&self) -> u64 {
        self.clock.fetch_add(1, Relaxed) + 1
    }

    /// Waits until no other command has any of these series, and takes them. The keys differ.
    pub fn take_turn(&self, collection: &[u8], keys: Vec<Key>) -> Turn {
        let mut state = self.lock();
        let ticket = state.next_ticket;
        state.next_ticket += 1;
        let (mut before, mut waits) = (false, false);
        for key in &keys {
            let state = &mut *state;
            let queue = state.turns.entry(key.clone()).or_default();
            if let Some(first) = queue.front() {
                before = true;
                let writes = state.writers.get(first);
                waits |= writes.is_some_and(|one| one.as_ref().is_none_or(|one| one == key));
            }
            queue.push_back(ticket);
        }
        if before {
            let bell = Arc::new(Condvar::new());
            state.sleepers.insert(ticket, bell.clone());
            drop(state);
            let is_first = |state: &State, key| state.turns[key].front() == Some(&ticket);
            // Who has the turn may need the execution ticket this one holds.
            crate::deadline::unticketed(&mut || {
                let mut state = self.lock();
                while !keys.iter().all(|key| is_first(&state, key)) {
                    state = bell.wait(state).unwrap_or_else(PoisonError::into_inner);
                }
                state.sleepers.remove(&ticket);
            });
            state = self.lock();
        }
        let state = &mut *state;
        if !state.collections.contains_key(collection) {
            state.next_serial += 1;
            let new = Collection {
                serial: state.next_serial,
                tally: Arc::default(),
                groups: HashMap::new(),
                held: HashMap::new(),
                watches: 0,
                changes: 0,
                frozen: HashSet::new(),
            };
            state.collections.insert(collection.into(), new);
            let grown = state.counted.add();
            self.tell(memory::COLLECTION + grown);
        }
        let (name, _) = state
            .collections
            .get_key_value(collection)
            .expect("it is there");
        let name = name.clone();
        let collection = state.collections.get_mut(&name).expect("it is there");
        let mut groups = Vec::with_capacity(keys.len());
        for key in keys {
            let group = collection.groups.remove(&key).unwrap_or_else(|| {
                state.groups_made += 1;
                let part = self.parts.as_ref().and_then(|parts| {
                    let next = state.given.len();
                    let nth = *state.given.entry(key.clone()).or_insert(next);
                    parts.get(nth).copied()
                });
                let (part, order) = part.unwrap_or_else(|| (part_of(&self.hasher, &key), 0));
                let number = u64::from(order) << 48 | state.groups_made;
                Box::new(Group::new(number, part % PARTS))
            });
            let part = &mut state.parts[group.part];
            part.take_out(&group);
            groups.push((key, group));
        }
        for tally in [&self.server, &collection.tally] {
            tally.add(Counter::Waits, waits.into());
        }
        Turn {
            ticket,
            collection: name,
            serial: collection.serial,
            tally: collection.tally.clone(),
            groups,
        }
    }

    /// The command writes this one of its series from now on, or all of them. Only who comes then is counted
    /// as waiting.
    pub fn writes(&self, turn: &Turn, one: Option<usize>) {
        let one = one.map(|at| turn.groups[at].0.clone());
        self.lock().writers.insert(turn.ticket, one);
    }

    /// Gives the series back and calls who waits for them.
    pub fn end_turn(&self, turn: &mut Turn) {
        let mut state = self.lock();
        state.writers.remove(&turn.ticket);
        let state = &mut *state;
        let mut collection = state.collections.get_mut(&turn.collection);
        for (key, mut group) in turn.groups.drain(..) {
            let known = collection.as_mut().filter(|c| c.serial == turn.serial);
            match known {
                Some(collection) => {
                    self.count_series(&turn.tally, &mut group);
                    if !group.is_empty() {
                        state.parts[group.part].put_in(&group, &turn.collection, &key);
                        collection.groups.insert(key.clone(), group);
                    }
                }
                None => self.bury(&mut state.parts, *group),
            }
            if let Some(queue) = state.turns.get_mut(&key) {
                debug_assert_eq!(queue.front(), Some(&turn.ticket));
                queue.pop_front();
                match queue.front() {
                    Some(next) => {
                        if let Some(bell) = state.sleepers.get(next) {
                            bell.notify_one();
                        }
                    }
                    None => {
                        state.turns.remove(&key);
                    }
                }
            }
        }
    }

    /// Brings the numbers of open and idle series up to date.
    fn count_series(&self, tally: &Tally, group: &mut Group) {
        let new = group.open_and_idle();
        let old = std::mem::replace(&mut group.counted, new);
        self.tell((new.1 - old.1) * memory::IDLE);
        for tally in [&self.server, tally] {
            tally.open.fetch_add(new.0 - old.0, Relaxed);
            tally.idle.fetch_add(new.1 - old.1, Relaxed);
        }
    }

    /// Adds to the bytes the server reports.
    fn tell(&self, bytes: i64) {
        self.server.memory.fetch_add(bytes, Relaxed);
    }

    /// Changes the ledger, and counts the bytes it grows by.
    fn note<T>(&self, ledger: &mut Ledger, change: impl FnOnce(&mut Ledger) -> T) -> T {
        let before = ledger.bytes();
        let answer = change(ledger);
        self.tell(ledger.bytes() - before);
        answer
    }

    /// The buckets of a dropped collection are not reported any more. All else of them stays until memory is
    /// freed: no one looks for them again.
    fn bury(&self, parts: &mut [Part], group: Group) {
        let part = &mut parts[group.part];
        self.server.active.fetch_sub(group.buckets(), Relaxed);
        // A bucket that is not idle is never freed.
        for (series, stamp) in group.series.iter().map(|series| (series, series.stamp)) {
            let Some(at) = series.idle_at() else {
                continue;
            };
            let remains = Remains::of_bucket(series, at);
            part.idle.insert(stamp, Free::Dropped(remains));
        }
        if !group.notes.is_empty() {
            let remains = Remains::of_notes(&group);
            part.noted.insert(group.number, Free::Dropped(remains));
        }
    }

    /// Forgets the collection and its counters.
    fn drop_collection(&self, state: &mut State, id: &[u8]) {
        let Some(collection) = state.collections.remove(id) else {
            return;
        };
        for group in collection.groups.into_values() {
            state.parts[group.part].take_out(&group);
            self.bury(&mut state.parts, *group);
        }
        state.counted.remove();
        self.tell(-memory::COLLECTION);
    }

    /// The collection keeps its buckets and counters, but no command finds it any more.
    fn hide_collection(&self, state: &mut State, id: &[u8]) {
        let Some(collection) = state.collections.remove(id) else {
            return;
        };
        let number = collection.serial.to_le_bytes();
        let chance = self.hasher.hash_one(number).to_le_bytes();
        let name: Key = [&number[..], &chance, id].concat().into();
        for (key, group) in &collection.groups {
            let part = &mut state.parts[group.part];
            part.take_out(group);
            part.put_in(group, &name, key);
        }
        state.collections.insert(name, collection);
    }

    pub fn forget_collection(&self, id: &[u8]) {
        let mut state = self.lock();
        self.note(&mut state.ledger, Ledger::drop_begins);
        self.drop_collection(&mut state, id);
    }

    pub fn forget_database<'a>(&self, collections: impl Iterator<Item = &'a [u8]>) {
        let mut state = self.lock();
        self.note(&mut state.ledger, Ledger::drop_begins);
        collections.for_each(|id| self.hide_collection(&mut state, id));
    }

    pub fn changed(&self, collection: &[u8], bucket: &ObjectId) {
        self.written(collection, bucket, None);
    }

    /// The old document is deleted, and a new one written that no one holds.
    pub fn meta_changed(&self, collection: &[u8], bucket: &ObjectId, meta: &Bson) {
        self.written(collection, bucket, Some(series_key(Some(meta)).into()));
    }

    fn written(&self, collection: &[u8], bucket: &ObjectId, moved: Option<Key>) {
        let mut state = self.lock();
        let (mut is_held, mut is_held_then) = (false, false);
        if let Some(collection) = state.collections.get_mut(collection) {
            collection.changes += 1;
            if let Some(watched) = collection.held.get_mut(bucket) {
                watched.changed = true;
                is_held = watched.is_there;
                if moved.is_some() {
                    is_held_then = watched.series == moved;
                    watched.is_there = is_held_then;
                }
            }
        }
        self.note(&mut state.ledger, |ledger| {
            ledger.write(&[is_held, is_held_then][..1 + usize::from(moved.is_some())])
        });
    }

    /// `None` when no collection has counters.
    pub fn eras(&self) -> Option<Eras> {
        let state = self.lock();
        (state.counted.count() > 0).then(|| state.ledger.report())
    }

    pub fn tally_of(&self, collection: &[u8]) -> Option<Arc<Tally>> {
        let state = self.lock();
        Some(state.collections.get(collection)?.tally.clone())
    }

    // For a command that has its turn.

    fn with_collection<T: Default>(
        &self,
        turn: &Turn,
        work: impl FnOnce(&mut Collection) -> T,
    ) -> T {
        let mut state = self.lock();
        let collection = state.collections.get_mut(&turn.collection);
        let known = collection.filter(|c| c.serial == turn.serial);
        known.map(work).unwrap_or_default()
    }

    /// From now on changes by others to this bucket are seen. Gives the number of changes so far.
    pub fn watch(&self, turn: &Turn, bucket: ObjectId) -> u64 {
        self.with_collection(turn, |collection| {
            collection.watches += 1;
            let watched = Watched {
                number: collection.watches,
                ..Watched::default()
            };
            collection.held.insert(bucket, watched);
            collection.changes
        })
    }

    /// A watched bucket is held from now on, as the last of `series`.
    pub fn enter(&self, turn: &Turn, part: usize, series: &mut Series) {
        let Some(held) = series.held.last_mut() else {
            return;
        };
        held.watch = self.with_collection(turn, |collection| {
            let watched = collection.held.get_mut(&held.id);
            watched.map_or(0, |watched| {
                watched.series = Some(series_key(held.body.document().get("meta")).into());
                watched.is_there = true;
                watched.number
            })
        });
        let mut state = self.lock();
        let tables = &mut state.parts[part].tables;
        let grown = tables.buckets.add();
        let first = series.held.len() == 1;
        self.tell(grown + if first { tables.series.add() } else { 0 });
        self.tell(series.shared_after_one_came());
        let era = self.note(&mut state.ledger, Ledger::enter);
        if let Some(held) = series.held.last_mut() {
            held.era = era;
        }
    }

    /// The bucket has gone from `series`.
    pub fn leave(&self, turn: &Turn, part: usize, held: &Held, series: &mut Series) {
        self.with_collection(turn, |collection| collection.end_watch(held));
        let mut state = self.lock();
        let state = &mut *state;
        let tables = &mut state.parts[part].tables;
        self.remove_held(tables, &mut state.ledger, held.era, series);
    }

    fn remove_held(&self, tables: &mut Tables, ledger: &mut Ledger, era: u64, series: &mut Series) {
        tables.buckets.remove();
        if series.held.is_empty() {
            tables.series.remove();
        }
        self.tell(series.shared_after_one_went());
        self.note(ledger, |ledger| ledger.leave(era));
    }

    /// Brings a held bucket that is looked at to the present era.
    pub fn renew(&self, era: u64) -> u64 {
        let mut state = self.lock();
        self.note(&mut state.ledger, |ledger| ledger.renew(era))
    }

    pub fn unwatch(&self, turn: &Turn, bucket: ObjectId) {
        self.with_collection(turn, |collection| {
            collection.held.remove(&bucket);
        });
    }

    pub fn changes(&self, turn: &Turn) -> u64 {
        self.with_collection(turn, |collection| collection.changes)
    }

    /// Marks a bucket's `_id` frozen: a later query that finds it reports it
    /// marked frozen instead of reopening it. Kept by `_id`, so it survives the
    /// bucket being deleted and another stored at the same `_id`.
    pub fn freeze_bucket(&self, turn: &Turn, bucket: ObjectId) {
        self.with_collection(turn, |collection| {
            collection.frozen.insert(bucket);
        });
    }

    /// Whether a bucket's `_id` was frozen by an earlier reopen attempt.
    pub fn is_frozen(&self, turn: &Turn, bucket: ObjectId) -> bool {
        self.with_collection(turn, |collection| collection.frozen.contains(&bucket))
    }

    /// Which of these held buckets others have changed.
    pub fn changed_of<'a>(
        &self,
        turn: &Turn,
        buckets: impl Iterator<Item = &'a Held>,
    ) -> Vec<ObjectId> {
        self.with_collection(turn, |collection| {
            let changed = buckets.filter(|held| collection.is_changed(held));
            changed.map(|held| held.id).collect()
        })
    }

    /// What is freed next in this part of memory of all that no command uses: since when the series is idle, or
    /// the number of the group with the note.
    pub fn next(&self, part: usize, notes: bool) -> Option<u64> {
        let state = self.lock();
        let part = &state.parts[part];
        let list = if notes { &part.noted } else { &part.idle };
        list.first_key_value().map(|(stamp, _)| *stamp)
    }

    /// Frees one bucket of the [`Shared::next`]: an idle held one becomes a note, unless others
    /// changed it, which is not counted, else a note is forgotten. One of a dropped collection is forgotten in any case.
    pub fn free_one(&self, part: usize, notes: bool) {
        let mut state = self.lock();
        let state = &mut *state;
        let part = &mut state.parts[part];
        let list = if notes {
            &mut part.noted
        } else {
            &mut part.idle
        };
        let Some(mut first) = list.first_entry() else {
            return;
        };
        let (name, key, at) = match first.get_mut() {
            Free::There(name, key, at) => (name.clone(), key.clone(), *at),
            Free::Dropped(remains) => {
                let gone = remains.free_one(&mut part.tables, &mut state.ledger, &self.server);
                if !gone {
                    first.remove();
                }
                return;
            }
        };
        let entry = state.collections.get_mut(&name);
        let Some((collection, mut group)) =
            entry.and_then(|c| c.groups.remove(&key).map(|group| (c, group)))
        else {
            debug_assert!(false, "the list has only series that are there");
            first.remove();
            return;
        };
        part.take_out(&group);
        let tally = collection.tally.clone();
        let buckets = group.buckets();
        let number = group.number;
        let before = part.tables.notes.bytes();
        let mut changed = false;
        if notes {
            if let Some((lowest, _)) = group.notes.pop_last() {
                part.tables.notes.remove(place_of(number, lowest));
            }
        } else {
            let series = &mut group.series[at];
            let held = series.held.remove(series.idle_at().unwrap_or(0));
            series.idle = false;
            self.remove_held(&mut part.tables, &mut state.ledger, held.era, series);
            self.tell(-held.memory);
            changed = collection.end_watch(&held);
            if !changed && group.note(&held) {
                part.tables.notes.insert(place_of(number, held.lowest));
            }
        }
        self.tell(part.tables.notes.bytes() - before);
        let counter = if notes {
            Counter::ClosedMemory
        } else {
            Counter::NotedMemory
        };
        let left = group.buckets();
        for tally in [&self.server, &*tally] {
            tally.add(counter, i64::from(!changed));
            tally.active.fetch_add(left - buckets, Relaxed);
        }
        self.count_series(&tally, &mut group);
        if !group.is_empty() {
            part.put_in(&group, &name, &key);
            collection.groups.insert(key, group);
        }
    }

    /// Adds buckets to the numbers of the turn's collection and of the server, and bytes to those of the server.
    pub fn grow(&self, turn: &Turn, buckets: i64, bytes: i64) {
        for tally in [&self.server, &*turn.tally] {
            tally.active.fetch_add(buckets, Relaxed);
        }
        self.tell(bytes);
    }

    /// Calls `change` with the tree of the notes of this part.
    pub fn with_notes(&self, part: usize, change: impl FnOnce(&mut NoteTree)) {
        let mut state = self.lock();
        let notes = &mut state.parts[part].tables.notes;
        let before = notes.bytes();
        change(notes);
        self.tell(notes.bytes() - before);
    }

    #[cfg(test)]
    pub fn has_waiting(&self) -> bool {
        !self.lock().sleepers.is_empty()
    }

    /// What there is of buckets with notes, open series and idle ones, counted anew.
    #[cfg(test)]
    pub fn recount(&self) -> [i64; 3] {
        let state = self.lock();
        let groups = state.collections.values().flat_map(|c| c.groups.values());
        groups.fold([0; 3], |[active, open, idle], group| {
            let more = group.open_and_idle();
            [active + group.buckets(), open + more.0, idle + more.1]
        })
    }

    /// No command has a turn or waits for one, and what is watched is what is held.
    #[cfg(test)]
    pub fn is_quiet(&self) -> bool {
        let state = self.lock();
        let is_right = |collection: &Collection| {
            let groups = collection.groups.values().flat_map(|group| &group.series);
            let held: usize = groups.map(|series| series.held.len()).sum();
            held == collection.held.len()
        };
        state.turns.is_empty()
            && state.sleepers.is_empty()
            && state.collections.values().all(is_right)
    }
}

fn part_of(hasher: &RandomState, key: &Key) -> usize {
    let mut state = hasher.build_hasher();
    key.hash(&mut state);
    std::hash::Hasher::finish(&state) as usize % PARTS
}
