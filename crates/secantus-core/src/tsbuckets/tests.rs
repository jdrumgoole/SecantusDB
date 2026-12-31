//! What the recorded cases do not reach: several threads, failures of the disk, and changes by others.

use std::collections::{BTreeMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::Duration;

use bson::{doc, DateTime};

use super::document::{self, Body, Removed};
use super::*;

const COLLECTION: &[u8] = b"c";
const SERIES: Series = Series {
    id: COLLECTION,
    time: "t",
    meta: Some("m"),
    span_ms: 3_600_000,
    rounding_ms: 60_000,
    validator: None,
};
const NAMES: Names = Names {
    time: "t",
    meta: Some("m"),
};

/// What a [`Memory`] does instead of working, `one in n` times.
#[derive(Default)]
struct Trouble {
    error: u64,
    gone: u64,
    refused: u64,
}

#[derive(Default)]
struct Memory {
    buckets: Mutex<BTreeMap<ObjectId, Document>>,
    busy: Mutex<HashSet<ObjectId>>,
    trouble: Trouble,
    random: AtomicU64,
}

impl Memory {
    fn below(&self, n: u64) -> u64 {
        let old = self.random.fetch_add(0x9e37_79b9_7f4a_7c15, SeqCst);
        let mixed = (old ^ (old >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        ((mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb) >> 33) % n
    }

    fn is_time_for(&self, one_in: u64) -> bool {
        one_in > 0 && self.below(one_in) == 0
    }

    fn check(&self) -> Result<(), &'static str> {
        if self.is_time_for(self.trouble.error) {
            return Err("disk");
        }
        Ok(())
    }

    /// Nobody else may write the bucket at the same time.
    fn write(
        &self,
        bucket: &Document,
        write: impl FnOnce(&mut BTreeMap<ObjectId, Document>) -> Written,
    ) -> Result<Written, &'static str> {
        let id = bucket.get_object_id("_id").unwrap();
        assert!(self.busy.lock().unwrap().insert(id), "two writers");
        std::thread::yield_now();
        let answer = self.check().map(|()| {
            if self.is_time_for(self.trouble.refused) {
                Written::Refused {
                    code: 121,
                    message: "no".into(),
                }
            } else if self.is_time_for(self.trouble.gone) {
                Written::Gone
            } else {
                write(&mut self.buckets.lock().unwrap())
            }
        });
        self.busy.lock().unwrap().remove(&id);
        answer
    }

    /// The `_id`s of all measurements, sorted. Checks the buckets.
    fn stored(&self) -> Vec<i32> {
        let mut ids = Vec::new();
        for bucket in self.buckets.lock().unwrap().values() {
            let rows = document::rows(bucket, NAMES).unwrap();
            let times: Vec<i64> = rows.iter().map(|row| NAMES.time_of(row).unwrap()).collect();
            let lowest = document::time_in(bucket, "min", "t").unwrap();
            assert!(times
                .iter()
                .all(|t| (lowest..lowest + SERIES.span_ms).contains(t)));
            assert_eq!(
                document::time_in(bucket, "max", "t"),
                times.iter().max().copied()
            );
            if document::version(bucket) == Some(2) {
                assert!(times.is_sorted());
            }
            ids.extend(rows.iter().map(|row| row.get_i32("_id").unwrap()));
        }
        ids.sort_unstable();
        ids
    }

    /// Removes measurements as a delete does, and tells the library.
    fn delete(&self, buckets: &Buckets, matches: impl Fn(i32) -> bool) -> usize {
        let mut gone = 0;
        let mut touched = Vec::new();
        self.buckets.lock().unwrap().retain(|id, bucket| {
            let matches = |row: &Document| matches(row.get_i32("_id").unwrap());
            let removed = document::remove_rows(bucket, NAMES, matches).unwrap();
            match removed {
                Removed::Nothing => true,
                Removed::Some(left, n) => {
                    *bucket = left;
                    gone += n as usize;
                    touched.push(*id);
                    true
                }
                Removed::All(n) => {
                    gone += n as usize;
                    touched.push(*id);
                    false
                }
            }
        });
        touched
            .iter()
            .for_each(|id| buckets.changed(COLLECTION, id));
        gone
    }
}

fn stored(bucket: &Document) -> Stored {
    Stored {
        bucket: bucket.clone(),
        stamp: stamp_of(&crate::bsondoc::to_vec(bucket).unwrap()),
    }
}

impl Disk for Memory {
    type Error = &'static str;

    fn by_id(&self, id: &ObjectId) -> Result<Option<Stored>, Self::Error> {
        self.check()?;
        Ok(self.buckets.lock().unwrap().get(id).map(stored))
    }

    fn has_query_index(&self) -> Result<bool, Self::Error> {
        self.check()?;
        Ok(true)
    }

    fn candidates(&self, _: Option<&Bson>, _: i64, _: i64) -> Result<Vec<Stored>, Self::Error> {
        self.check()?;
        Ok(self.buckets.lock().unwrap().values().map(stored).collect())
    }

    fn insert(&self, bucket: &Document) -> Result<Written, Self::Error> {
        self.write(bucket, |buckets| {
            let id = bucket.get_object_id("_id").unwrap();
            assert!(buckets.insert(id, bucket.clone()).is_none());
            Written::Done(stored(bucket).stamp)
        })
    }

    fn replace(&self, bucket: &Document, stamp: Stamp) -> Result<Written, Self::Error> {
        self.write(bucket, |buckets| {
            let old = buckets.get_mut(&bucket.get_object_id("_id").unwrap());
            let old = old.filter(|old| stored(old).stamp == stamp);
            old.map_or(Written::Gone, |old| {
                *old = bucket.clone();
                Written::Done(stored(bucket).stamp)
            })
        })
    }
}

fn row(second: i64, meta: i32, id: i32) -> Document {
    doc! {"t": DateTime::from_millis(second * 1000), "m": meta, "_id": id, "v": f64::from(id) / 4.0}
}

fn small() -> Settings {
    Settings {
        max_count: 40,
        ..Settings::default()
    }
}

fn insert(buckets: &Buckets, disk: &Memory, rows: Vec<Document>) -> Vec<RowError> {
    let rows = rows.into_iter().enumerate().collect();
    buckets
        .insert(&SERIES, &small(), disk, rows, true, false)
        .unwrap()
}

/// The numbers are those of what is there, and the section goes with the last collection.
fn check_numbers(buckets: &Buckets) {
    let server = &buckets.shared.server;
    let numbers = [&server.active, &server.open, &server.idle].map(|n| n.load(Relaxed));
    assert_eq!(numbers, buckets.shared.recount());
    assert!(server.memory.load(Relaxed) >= memory::EMPTY);
    buckets.forget_collection(COLLECTION);
    assert_eq!(buckets.server_section(), None);
}

#[test]
fn threads_share_series() {
    const THREADS: i32 = 8;
    const COMMANDS: i32 = 60;
    fn is_shared<T: Send + Sync>(_: &T) {}
    let buckets = Buckets::new();
    is_shared(&buckets);
    let disk = Memory::default();
    let next = AtomicU32::new(0);
    let written = AtomicU32::new(0);
    let deleted = AtomicU32::new(0);
    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let (buckets, disk, next, written, deleted) =
                (&buckets, &disk, &next, &written, &deleted);
            scope.spawn(move || {
                for command in 0..COMMANDS {
                    let rows: Vec<_> = (0..1 + disk.below(9))
                        .map(|_| {
                            let id = next.fetch_add(1, SeqCst) as i32;
                            row(disk.below(20_000) as i64, disk.below(3) as i32, id)
                        })
                        .collect();
                    written.fetch_add(rows.len() as u32, SeqCst);
                    assert_eq!(insert(buckets, disk, rows), []);
                    if thread == 0 && command % 5 == 0 {
                        let gone = disk.delete(buckets, |id| id % 11 == command % 11);
                        deleted.fetch_add(gone as u32, SeqCst);
                    }
                }
            });
        }
    });
    let stored = disk.stored();
    assert!(stored.windows(2).all(|pair| pair[0] < pair[1]));
    let written = written.into_inner();
    assert_eq!(stored.len() as u32 + deleted.into_inner(), written);
    let counters = buckets.collection_counters(COLLECTION);
    assert_eq!(
        counters.get("numMeasurementsCommitted"),
        Some(written.into())
    );
    assert!(counters.get("numWaits") > Some(0));
    assert!(buckets.shared.is_quiet());
    check_numbers(&buckets);
}

/// Tells when an insert begins, and waits until it may go on.
struct Slow {
    begun: Sender<()>,
    go: Mutex<Receiver<()>>,
}

impl Disk for Slow {
    type Error = ();

    fn by_id(&self, _: &ObjectId) -> Result<Option<Stored>, ()> {
        Ok(None)
    }

    fn has_query_index(&self) -> Result<bool, ()> {
        Ok(false)
    }

    fn candidates(&self, _: Option<&Bson>, _: i64, _: i64) -> Result<Vec<Stored>, ()> {
        Ok(Vec::new())
    }

    fn insert(&self, _: &Document) -> Result<Written, ()> {
        self.begun.send(()).unwrap();
        let go = self.go.lock().unwrap();
        go.recv_timeout(Duration::from_secs(20)).map_err(|_| ())?;
        Ok(Written::Done(0))
    }

    fn replace(&self, _: &Document, _: Stamp) -> Result<Written, ()> {
        Ok(Written::Done(0))
    }
}

#[test]
fn other_series_do_not_wait_for_the_disk() {
    let buckets = Buckets::new();
    let (begun, has_begun) = channel();
    let (go, may_go) = channel();
    let slow = Slow {
        begun,
        go: Mutex::new(may_go),
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            let rows = vec![(0, row(0, 1, 1))];
            buckets.insert(&SERIES, &small(), &slow, rows, true, false)
        });
        has_begun.recv_timeout(Duration::from_secs(20)).unwrap();
        // The first one is in the middle of its write.
        assert_eq!(insert(&buckets, &Memory::default(), vec![row(0, 2, 2)]), []);
        let same = scope.spawn(|| {
            let rows = vec![(0, row(1, 1, 3))];
            buckets.insert(&SERIES, &small(), &slow, rows, true, false)
        });
        while !buckets.shared.has_waiting() {
            std::thread::yield_now();
        }
        go.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Ok(vec![]));
        assert_eq!(same.join().unwrap(), Ok(vec![]));
    });
    let counters = buckets.collection_counters(COLLECTION);
    assert_eq!(counters.get("numWaits"), Some(1));
    assert_eq!(counters.get("numBucketUpdates"), Some(1));
}

/// Only who needs a bucket that is being written is counted as waiting: for an ordered command these are all of
/// its buckets, for another one the one at hand.
#[test]
fn waiting_is_counted_by_order() {
    for (ordered, waits) in [(true, 1), (false, 0)] {
        let buckets = Buckets::new();
        let (begun, has_begun) = channel();
        let (go, may_go) = channel();
        let slow = Slow {
            begun,
            go: Mutex::new(may_go),
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let rows = vec![(0, row(0, 1, 1)), (1, row(0, 2, 2))];
                buckets.insert(&SERIES, &small(), &slow, rows, ordered, false)
            });
            has_begun.recv_timeout(Duration::from_secs(20)).unwrap();
            // The first series is in the middle of its write, the second has not begun.
            scope.spawn(|| {
                let rows = vec![(0, row(1, 2, 3))];
                buckets.insert(&SERIES, &small(), &slow, rows, true, false)
            });
            while !buckets.shared.has_waiting() {
                std::thread::yield_now();
            }
            (0..2).for_each(|_| go.send(()).unwrap());
        });
        let counters = buckets.collection_counters(COLLECTION);
        assert_eq!(counters.get("numWaits"), Some(waits));
    }
}

#[test]
fn failures_of_every_kind() {
    std::thread::scope(|scope| {
        for part in 0..4 {
            scope.spawn(move || (part..60).step_by(4).for_each(failures));
        }
    });
}

fn failures(seed: u64) {
    let disk = Memory {
        trouble: Trouble {
            error: if seed.is_multiple_of(2) { 25 } else { 0 },
            gone: if seed.is_multiple_of(3) { 6 } else { 0 },
            refused: if seed % 5 < 2 { 9 } else { 0 },
        },
        random: AtomicU64::new(seed << 32),
        ..Memory::default()
    };
    let buckets = Buckets::new();
    let mut settings = small();
    settings.expiry_threshold = if seed.is_multiple_of(4) { 9000 } else { 5 };
    let mut expected: Vec<i32> = Vec::new();
    let mut next = 0;
    for _ in 0..60 {
        let rows: Vec<_> = (0..1 + disk.below(12) as usize)
            .map(|index| {
                next += 1;
                (
                    index,
                    row(disk.below(16_000) as i64, disk.below(3) as i32, next),
                )
            })
            .collect();
        let ids: Vec<i32> = rows
            .iter()
            .map(|(_, row)| row.get_i32("_id").unwrap())
            .collect();
        let before = disk.buckets.lock().unwrap().clone();
        let ordered = disk.below(2) == 0;
        let one_by_one = ordered && disk.below(4) == 0;
        match buckets.insert(&SERIES, &settings, &disk, rows, ordered, one_by_one) {
            Err(error) => {
                assert_eq!(error, "disk");
                // The caller rolls everything back.
                *disk.buckets.lock().unwrap() = before;
            }
            Ok(errors) if ordered => {
                assert!(errors.len() <= 1);
                let stored = disk.stored();
                let first = errors.first().map_or(ids.len(), |error| error.index);
                // All before the error are there, the failed one is not. Of those after it some may be:
                // a refusal can come after other buckets were written.
                for (index, id) in ids.iter().enumerate() {
                    let is_there = stored.contains(id);
                    assert!(is_there == (index < first) || index > first);
                    if is_there {
                        expected.push(*id);
                    }
                }
            }
            Ok(errors) => {
                let failed = |index| errors.iter().any(|error| error.index == index);
                let good = ids.iter().enumerate().filter(|(index, _)| !failed(*index));
                expected.extend(good.map(|(_, id)| id));
            }
        }
        if disk.below(8) == 0 {
            let rest = disk.below(7) as i32;
            disk.delete(&buckets, |id| id % 7 == rest);
            expected.retain(|id| id % 7 != rest);
        }
        expected.sort_unstable();
        assert_eq!(disk.stored(), expected, "seed {seed}");
    }
    assert!(buckets.shared.is_quiet());
    check_numbers(&buckets);
}

#[test]
fn others_that_are_always_quicker() {
    let mut disk = Memory::default();
    let buckets = Buckets::new();
    insert(&buckets, &disk, vec![row(0, 1, 1)]);
    // Every write finds its bucket gone, new ones too.
    disk.trouble.gone = 1;
    let errors = insert(&buckets, &disk, vec![row(1, 1, 2), row(2, 1, 3)]);
    let errors: Vec<_> = errors
        .iter()
        .map(|error| (error.index, error.code))
        .collect();
    assert_eq!(errors, [(0, 112), (1, 112)]);
    disk.trouble.gone = 0;
    assert_eq!(insert(&buckets, &disk, vec![row(3, 1, 4)]), []);
    assert_eq!(disk.stored(), [1, 4]);
    check_numbers(&buckets);
}

/// Others change a bucket between its read or last write and the next write, and nobody says so.
#[test]
fn a_change_that_nobody_told_is_not_overwritten() {
    type Change = fn(&mut Document);
    let changes: [Change; 3] = [
        |bucket| {
            let control = bucket.get_document_mut("control").unwrap();
            control.insert("closed", true);
        },
        |bucket| {
            bucket.insert("meta", 7);
        },
        // The same count, and the same least and greatest values.
        |bucket| {
            let rows = [row(0, 1, 1), row(1, 1, 3), row(2, 1, 2), row(3, 1, 4)];
            let mut other = Body::new(bucket.get_object_id("_id").unwrap(), Some(&Bson::Int32(1)));
            let mut limits = document::Limits::default();
            for row in &rows {
                limits.add(NAMES, 0, row);
            }
            other.add(NAMES, rows.iter(), &limits);
            *bucket = other.document().clone();
        },
    ];
    let rows = |ids: std::ops::Range<i32>| ids.map(|i| row(i64::from(i) - 1, 1, i)).collect();
    for change in changes {
        for is_held in [true, false] {
            let disk = Memory::default();
            let mut buckets = Buckets::new();
            assert_eq!(insert(&buckets, &disk, rows(1..5)), []);
            let change = || {
                let mut stored = disk.buckets.lock().unwrap();
                let (id, bucket) = stored.iter_mut().next().unwrap();
                let before = bucket.clone();
                change(bucket);
                assert_ne!(*bucket, before);
                (*id, bucket.clone())
            };
            let (id, changed) = if is_held {
                change()
            } else {
                // It is read again, and changed before it is written.
                buckets = Buckets::new();
                let after_read = AfterRead(&disk, Mutex::new(None), &change);
                let new = rows(5..6).into_iter().enumerate().collect();
                let errors = buckets.insert(&SERIES, &small(), &after_read, new, true, false);
                assert_eq!(errors, Ok(vec![]));
                after_read.1.into_inner().unwrap().unwrap()
            };
            if is_held {
                assert_eq!(insert(&buckets, &disk, rows(5..6)), []);
            }
            assert_eq!(disk.stored(), [1, 2, 3, 4, 5]);
            let now = disk.buckets.lock().unwrap()[&id].clone();
            let is_usable = changed.get_i32("meta") == Ok(1) && !document::is_closed(&changed);
            if is_usable {
                // It was read again and went on with what the others had written.
                let old = document::rows(&changed, NAMES).unwrap();
                assert_eq!(document::rows(&now, NAMES).unwrap()[..4], old);
            } else {
                assert_eq!(now, changed);
            }
            check_numbers(&buckets);
        }
    }
}

type Changed = (ObjectId, Document);

/// Lets others change a bucket right after the first query.
struct AfterRead<'a>(&'a Memory, Mutex<Option<Changed>>, &'a dyn Fn() -> Changed);

impl Disk for AfterRead<'_> {
    type Error = &'static str;

    fn by_id(&self, id: &ObjectId) -> Result<Option<Stored>, Self::Error> {
        self.0.by_id(id)
    }

    fn has_query_index(&self) -> Result<bool, Self::Error> {
        Ok(true)
    }

    fn candidates(&self, m: Option<&Bson>, a: i64, b: i64) -> Result<Vec<Stored>, Self::Error> {
        let found = self.0.candidates(m, a, b);
        self.1.lock().unwrap().get_or_insert_with(self.2);
        found
    }

    fn insert(&self, bucket: &Document) -> Result<Written, Self::Error> {
        self.0.insert(bucket)
    }

    fn replace(&self, bucket: &Document, stamp: Stamp) -> Result<Written, Self::Error> {
        self.0.replace(bucket, stamp)
    }
}

#[test]
fn a_panic_of_the_disk_gives_the_turn_back() {
    struct Broken;
    impl Disk for Broken {
        type Error = ();
        fn by_id(&self, _: &ObjectId) -> Result<Option<Stored>, ()> {
            panic!("broken")
        }
        fn has_query_index(&self) -> Result<bool, ()> {
            Ok(false)
        }
        fn candidates(&self, _: Option<&Bson>, _: i64, _: i64) -> Result<Vec<Stored>, ()> {
            panic!("broken")
        }
        fn insert(&self, _: &Document) -> Result<Written, ()> {
            panic!("broken")
        }
        fn replace(&self, _: &Document, _: Stamp) -> Result<Written, ()> {
            panic!("broken")
        }
    }
    let buckets = Buckets::new();
    let rows = vec![(0, row(0, 1, 1))];
    let work = AssertUnwindSafe(|| buckets.insert(&SERIES, &small(), &Broken, rows, true, false));
    assert!(catch_unwind(work).is_err());
    let disk = Memory::default();
    assert_eq!(insert(&buckets, &disk, vec![row(0, 1, 2)]), []);
    assert_eq!(disk.stored(), [2]);
    check_numbers(&buckets);
}

#[test]
fn a_bucket_of_version_1_is_compressed_and_taken() {
    let id = ObjectId::from_bytes([9; 12]);
    let date = DateTime::from_millis;
    let old = doc! {
        "_id": id,
        "control": {
            "version": 1,
            "min": {"_id": 1, "t": date(0), "v": 0.25},
            "max": {"_id": 2, "t": date(9000), "v": 0.5},
        },
        "meta": 1,
        "data": {
            "t": {"0": date(9000), "1": date(4000)},
            "_id": {"0": 1, "1": 2},
            "v": {"0": 0.25, "1": 0.5},
        },
    };
    let disk = Memory::default();
    disk.buckets.lock().unwrap().insert(id, old.clone());
    let buckets = Buckets::new();
    assert_eq!(insert(&buckets, &disk, vec![row(20, 1, 3)]), []);
    assert_eq!(disk.stored(), [1, 2, 3]);
    assert_eq!(disk.buckets.lock().unwrap().len(), 1);
    let counters = buckets.collection_counters(COLLECTION);
    assert_eq!(counters.get("numBucketsQueried"), Some(2));
    assert_eq!(counters.get("numBucketsReopened"), Some(1));

    // The compressor does not hold a bucket to its contents, so one whose
    // greatest value is wrong is compressed and reopened all the same (mongod
    // 8.2.12, 2026-12-30). The strict validator -- not set on this series --
    // is what would refuse it; here there is none.
    let mut wrong = old.clone();
    wrong
        .get_document_mut("control")
        .unwrap()
        .get_document_mut("max")
        .unwrap()
        .insert("v", 7.0);
    let disk = Memory::default();
    disk.buckets.lock().unwrap().insert(id, wrong);
    let buckets = Buckets::new();
    assert_eq!(insert(&buckets, &disk, vec![row(20, 1, 3)]), []);
    assert_eq!(disk.buckets.lock().unwrap().len(), 1);
    let counters = buckets.collection_counters(COLLECTION);
    assert_eq!(counters.get("numBucketsQueried"), Some(2));
    assert_eq!(counters.get("numBucketsReopened"), Some(1));

    // A bucket whose columns do not line up with the time field -- here a
    // column whose rows are out of the time field's order -- cannot be
    // compressed, so it is left on disk exactly as it was.
    let mut crooked = old;
    crooked
        .get_document_mut("data")
        .unwrap()
        .insert("v", doc! {"1": 0.5, "0": 0.25});
    let disk = Memory::default();
    disk.buckets.lock().unwrap().insert(id, crooked.clone());
    let buckets = Buckets::new();
    assert_eq!(insert(&buckets, &disk, vec![row(20, 1, 3)]), []);
    assert_eq!(disk.buckets.lock().unwrap().get(&id), Some(&crooked));
    let counters = buckets.collection_counters(COLLECTION);
    assert_eq!(counters.get("numBucketQueriesFailed"), Some(1));
}

#[test]
fn idle_series_give_their_memory_back() {
    let settings = Settings {
        expiry_threshold: 101,
        ..Settings::default()
    };
    let buckets = Buckets::new();
    let disk = Memory::default();
    for meta in 0..400 {
        let rows = vec![(0, row(0, meta, meta))];
        assert_eq!(
            buckets.insert(&SERIES, &settings, &disk, rows, true, false),
            Ok(vec![])
        );
    }
    let section = buckets.server_section().unwrap();
    // One for each part of memory; now and then a part has no series.
    assert!((25..=32).contains(&section.get_i64("numBuckets").unwrap()));
    assert!(
        section
            .get_i64("numBucketsArchivedDueToMemoryThreshold")
            .unwrap()
            > 300
    );
    // All of them are found again.
    for meta in 0..400 {
        assert_eq!(insert(&buckets, &disk, vec![row(1, meta, 1000 + meta)]), []);
    }
    assert_eq!(disk.buckets.lock().unwrap().len(), 400);
    check_numbers(&buckets);
}

#[test]
fn a_collection_dropped_while_a_command_writes() {
    struct Dropping<'a>(&'a Buckets, Memory);
    impl Disk for Dropping<'_> {
        type Error = &'static str;
        fn by_id(&self, id: &ObjectId) -> Result<Option<Stored>, Self::Error> {
            self.1.by_id(id)
        }
        fn has_query_index(&self) -> Result<bool, Self::Error> {
            Ok(true)
        }
        fn candidates(&self, m: Option<&Bson>, a: i64, b: i64) -> Result<Vec<Stored>, Self::Error> {
            self.1.candidates(m, a, b)
        }
        fn insert(&self, bucket: &Document) -> Result<Written, Self::Error> {
            self.0.forget_collection(COLLECTION);
            self.1.insert(bucket)
        }
        fn replace(&self, bucket: &Document, stamp: Stamp) -> Result<Written, Self::Error> {
            self.1.replace(bucket, stamp)
        }
    }
    let buckets = Buckets::new();
    let disk = Dropping(&buckets, Memory::default());
    let rows = vec![(0, row(0, 1, 1)), (1, row(0, 2, 2)), (2, row(9000, 1, 3))];
    assert_eq!(
        buckets.insert(&SERIES, &small(), &disk, rows, true, false),
        Ok(vec![])
    );
    assert_eq!(buckets.server_section(), None);
    let counters = buckets.collection_counters(COLLECTION);
    assert!(counters.iter().all(|(_, v)| v == 0));
    check_numbers(&buckets);
}
