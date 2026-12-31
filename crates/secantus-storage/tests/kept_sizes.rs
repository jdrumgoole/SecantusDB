//! The sizes of a store opened with `files` survive whatever ends it: at any
//! moment the files are copied while the store is written, a store opened on
//! the copy knows each collection's sizes without reading its documents.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use bson::{doc, Bson, Document};
use secantus_core::vars::Vars;
use secantus_storage::{Files, Storage, StorageOptions};
use secantus_wt::fs::{File, FileKind, FileSystem};

type Bytes = Arc<RwLock<Vec<u8>>>;

/// Files in memory, every change in one order: a copy is the files at one
/// moment.
#[derive(Clone, Default)]
struct Memory(Arc<Mutex<BTreeMap<String, Bytes>>>);

struct Open {
    all: Memory,
    file: Bytes,
}

impl Memory {
    fn copy(&self) -> Memory {
        let files = self.0.lock().unwrap();
        let copied = files
            .iter()
            .map(|(name, b)| {
                (
                    name.clone(),
                    Arc::new(RwLock::new(b.read().unwrap().clone())),
                )
            })
            .collect();
        Memory(Arc::new(Mutex::new(copied)))
    }

    fn get(&self, name: &str) -> io::Result<Bytes> {
        let files = self.0.lock().unwrap();
        files
            .get(name)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, name.to_string()))
    }
}

impl FileSystem for Memory {
    fn list(&self, directory: &str, prefix: &str) -> io::Result<Vec<String>> {
        let directory = match directory {
            "" => String::new(),
            d => format!("{d}/"),
        };
        let files = self.0.lock().unwrap();
        Ok(files
            .keys()
            .filter_map(|name| name.strip_prefix(&directory))
            .filter(|name| name.starts_with(prefix) && !name.contains('/'))
            .map(str::to_string)
            .collect())
    }

    fn exists(&self, name: &str) -> io::Result<bool> {
        Ok(self.0.lock().unwrap().contains_key(name))
    }

    fn open(&self, name: &str, _: FileKind, create: bool) -> io::Result<Box<dyn File>> {
        if create {
            self.0.lock().unwrap().entry(name.to_string()).or_default();
        }
        Ok(Box::new(Open {
            all: self.clone(),
            file: self.get(name)?,
        }))
    }

    fn remove(&self, name: &str, _: bool) -> io::Result<()> {
        self.get(name)?;
        self.0.lock().unwrap().remove(name);
        Ok(())
    }

    fn rename(&self, from: &str, to: &str, _: bool) -> io::Result<()> {
        let mut files = self.0.lock().unwrap();
        let file = files
            .remove(from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, from.to_string()))?;
        files.insert(to.to_string(), file);
        Ok(())
    }

    fn size(&self, name: &str) -> io::Result<u64> {
        Ok(self.get(name)?.read().unwrap().len() as u64)
    }
}

impl File for Open {
    fn read_at(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let file = self.file.read().unwrap();
        let from = offset as usize;
        let held = file
            .get(from..from + out.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        out.copy_from_slice(held);
        Ok(())
    }

    fn write_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let _order = self.all.0.lock().unwrap();
        let mut file = self.file.write().unwrap();
        let end = offset as usize + bytes.len();
        if file.len() < end {
            file.resize(end, 0);
        }
        file[offset as usize..end].copy_from_slice(bytes);
        Ok(())
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.file.read().unwrap().len() as u64)
    }

    fn truncate(&self, size: u64) -> io::Result<()> {
        let _order = self.all.0.lock().unwrap();
        self.file.write().unwrap().resize(size as usize, 0);
        Ok(())
    }

    fn sync(&self, _: bool) -> io::Result<()> {
        Ok(())
    }
}

/// [`Memory`], and every state a kill can leave: at each write to the log, the
/// files with that write cut short wherever a record of it can end.
#[derive(Clone, Default)]
struct Cut {
    files: Memory,
    states: Arc<Mutex<Option<Vec<Memory>>>>,
}

struct CutFile {
    of: Cut,
    name: String,
    file: Box<dyn File>,
}

impl FileSystem for Cut {
    fn list(&self, directory: &str, prefix: &str) -> io::Result<Vec<String>> {
        self.files.list(directory, prefix)
    }

    fn exists(&self, name: &str) -> io::Result<bool> {
        self.files.exists(name)
    }

    fn open(&self, name: &str, kind: FileKind, create: bool) -> io::Result<Box<dyn File>> {
        Ok(Box::new(CutFile {
            of: self.clone(),
            name: name.to_string(),
            file: self.files.open(name, kind, create)?,
        }))
    }

    fn remove(&self, name: &str, durable: bool) -> io::Result<()> {
        self.files.remove(name, durable)
    }

    fn rename(&self, from: &str, to: &str, durable: bool) -> io::Result<()> {
        self.files.rename(from, to, durable)
    }

    fn size(&self, name: &str) -> io::Result<u64> {
        self.files.size(name)
    }
}

impl File for CutFile {
    fn read_at(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        self.file.read_at(offset, out)
    }

    fn write_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.file.write_at(offset, bytes)?;
        if let Some(states) = &mut *self.of.states.lock().unwrap() {
            // A log record starts at a multiple of 128 bytes.
            let records = match self.name.contains("WiredTigerLog.") {
                true => bytes.len().div_ceil(128),
                false => 0,
            };
            for cut in (0..records).map(|r| r * 128) {
                let state = self.of.files.copy();
                let log = state.get(&self.name)?;
                log.write().unwrap()[offset as usize + cut..][..bytes.len() - cut].fill(0);
                states.push(state);
            }
        }
        Ok(())
    }

    fn size(&self) -> io::Result<u64> {
        self.file.size()
    }

    fn truncate(&self, size: u64) -> io::Result<()> {
        self.file.truncate(size)
    }

    fn sync(&self, wait: bool) -> io::Result<()> {
        self.file.sync(wait)
    }
}

static HOMES: AtomicU64 = AtomicU64::new(0);

/// The home of one open: it holds nothing the next one needs.
struct Home(PathBuf);

impl Home {
    fn new() -> Home {
        let n = HOMES.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("secantus-kept-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Home(dir)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, Debug)]
struct Mode {
    data_nonlogged: bool,
    oplog_nonlogged: bool,
    member: Option<bool>,
}

const MODES: [Mode; 4] = [
    Mode {
        data_nonlogged: false,
        oplog_nonlogged: false,
        member: None,
    },
    Mode {
        data_nonlogged: true,
        oplog_nonlogged: false,
        member: None,
    },
    Mode {
        data_nonlogged: true,
        oplog_nonlogged: false,
        member: Some(true),
    },
    Mode {
        data_nonlogged: false,
        oplog_nonlogged: true,
        member: None,
    },
];

fn open(files: &Memory, mode: Mode) -> (Storage, Home) {
    open_on(Arc::new(files.clone()), mode)
}

fn open_on(files: Arc<dyn FileSystem>, mode: Mode) -> (Storage, Home) {
    let home = Home::new();
    let storage = Storage::open_with_options(
        home.0.to_str().unwrap(),
        &StorageOptions {
            durable: Some(true),
            files: Some(Files(files)),
            data_nonlogged: Some(mode.data_nonlogged),
            oplog_nonlogged: Some(mode.oplog_nonlogged),
            replica_set: mode.member,
            checkpoint_seconds: Some(1),
            oplog_size_bytes: Some(1 << 20),
            ..StorageOptions::default()
        },
    )
    .unwrap();
    // A store is a member's once it holds a configuration, as mongod's is.
    if mode.member == Some(true)
        && !storage
            .collection_exists("local", "system.replset")
            .unwrap()
    {
        let config = bson::to_vec(&doc! {"_id": "rs0", "version": 1}).unwrap();
        storage
            .insert_one("local", "system.replset", &config)
            .unwrap();
        storage.checkpoint_now().unwrap();
    }
    (storage, home)
}

/// The kept sizes are the stored ones, for every collection and the oplog.
#[track_caller]
fn check(st: &Storage, what: &str) {
    for db in st.list_databases().unwrap() {
        for coll in st.list_collections(&db).unwrap() {
            if (db.as_str(), coll.as_str()) == ("local", "oplog.rs") {
                continue;
            }
            assert_eq!(
                st.collection_sizes(&db, &coll).unwrap(),
                st.counted_collection_sizes(&db, &coll).unwrap(),
                "{what}: {db}.{coll}"
            );
        }
    }
    // The store trims its oplog as it runs: compare two readings between
    // which it did not.
    let kept = || st.collection_sizes("local", "oplog.rs").unwrap().records;
    let mut held = kept();
    for _ in 0..50 {
        let oplog = st.read_oplog(0, usize::MAX).unwrap().len() as i64;
        let after = kept();
        if held == after {
            assert_eq!(held, oplog, "{what}: the oplog");
            return;
        }
        held = after;
    }
    panic!("{what}: the oplog never stood still");
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// One write, of any kind that moves a size. A user's transaction writes `a`
/// and `b`; what makes, drops or renames goes to the others. The command
/// layer keeps the two apart, as mongod's collection locks do.
fn write(st: &Storage, r: &mut Random) {
    let coll = ["a", "b", "c", "d"][r.below(4) as usize];
    let id = Bson::Int64(r.below(400) as i64);
    let new = |r: &mut Random| {
        let pad = "x".repeat(r.below(900) as usize);
        bson::to_vec(&doc! {"_id": r.below(400) as i64, "k": r.below(20) as i64, "pad": pad})
            .unwrap()
    };
    // What another writer got to first is refused, and moves nothing.
    match r.below(100) {
        0..=39 => drop(st.insert_one("app", coll, &new(r))),
        40..=54 => {
            let many = (0..r.below(30)).map(|_| new(r)).collect();
            drop(st.insert("app", coll, many, false));
        }
        55..=69 => drop(st.delete_by_id("app", coll, &id)),
        70..=84 => drop(st.update_matching(
            "app",
            coll,
            &doc! {"k": r.below(20) as i64},
            &doc! {"$set": {"pad": "y".repeat(r.below(300) as usize)}, "$inc": {"k": 1}},
            true,
            false,
            &[],
            &Vars::new(),
            None,
            None,
            false,
        )),
        85..=94 => {
            let mut txn = st.begin_user_transaction().unwrap();
            let done = st.with_user_transaction(&mut txn, || {
                for other in ["a", "b"] {
                    st.insert_one("app", other, &new(r))?;
                    st.delete_by_id("app", other, &id)?;
                }
                Ok::<_, secantus_storage::StorageError>(())
            });
            if matches!(done, Ok(Ok(()))) && r.below(3) > 0 {
                drop(st.commit_user_transaction(&mut txn));
            } else {
                drop(st.rollback_user_transaction(&mut txn));
            }
        }
        95 | 96 => drop(st.create_index("app", "c", "k_1", &doc! {"k": 1}, &Document::new())),
        97 => drop(st.drop_index("app", "c", "k_1")),
        98 => drop(st.rename_collection("app", "d", "app", "c", true)),
        _ => drop(st.drop_collection("app", ["c", "d"][r.below(2) as usize])),
    }
}

/// Stops the writers however the thread that checks them ends.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn a_copy_taken_at_any_moment_knows_its_sizes() {
    // Set to a number for other writes than the ones a plain run makes.
    let salt = std::env::var("SECANTUS_TEST_SEED").map_or(0, |s| s.parse().unwrap());
    for mode in MODES {
        let files = Memory::default();
        let (st, _home) = open(&files, mode);
        for coll in ["a", "b"] {
            st.create_index("app", coll, "k_1", &doc! {"k": 1}, &Document::new())
                .unwrap();
        }
        // Closed and opened again, so that a clean close has left its counts.
        drop(st);
        let (st, _home) = open(&files, mode);
        check(&st, "after a clean close");
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            for seed in 1..4 {
                let (st, stop) = (&st, &stop);
                s.spawn(move || {
                    let mut r = Random(seed * 0x9e37_79b9 + salt);
                    while !stop.load(Ordering::Relaxed) {
                        write(st, &mut r);
                    }
                });
            }
            let _stop = Stop(&stop);
            for n in 0..8 {
                std::thread::sleep(std::time::Duration::from_millis(400));
                let copy = files.copy();
                let (copied, _home) = open(&copy, mode);
                let what = format!("{mode:?}, copy {n}");
                check(&copied, &what);
                assert_eq!(copied.size_recounts(), 0, "{what} was counted");
                assert_eq!(copied.keeps_oplog_size().unwrap(), !mode.oplog_nonlogged);
                // And what is written on goes on from there.
                let mut r = Random(n + 1);
                for _ in 0..50 {
                    write(&copied, &mut r);
                }
                check(&copied, &what);
                let again = copy.copy();
                drop(copied);
                let (copied, _home) = open(&again, mode);
                check(&copied, &format!("{what}, copied again"));
                assert_eq!(copied.size_recounts(), 0, "{what}, copied again");
            }
        });
        check(&st, "at the end");
    }
}

/// Many small transactions are added up as they come, and the sum is right.
#[test]
fn many_rows_are_added_up() {
    for mode in MODES {
        let files = Memory::default();
        let (st, _home) = open(&files, mode);
        for i in 0..9000 {
            st.insert_one("app", "n", &bson::to_vec(&doc! {"_id": i}).unwrap())
                .unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(700));
        let copy = files.copy();
        let (copied, _home) = open(&copy, mode);
        assert_eq!(copied.collection_sizes("app", "n").unwrap().records, 9000);
        assert!(
            copied.kept_size_rows() < 5000,
            "{}",
            copied.kept_size_rows()
        );
        check(&copied, "added up");
        assert_eq!(copied.size_recounts(), 0);
    }
}

/// The rows are added up at a timestamp and taken away at it. A write with none,
/// as each start makes, does not meet one of their keys at a later open.
#[test]
fn a_store_whose_rows_were_added_up_takes_a_write_with_no_timestamp() {
    for mode in MODES {
        let files = Memory::default();
        let (st, _home) = open(&files, mode);
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            for t in 0..2 {
                let (st, stop) = (&st, &stop);
                s.spawn(move || {
                    let mut n = t;
                    while !stop.load(Ordering::Relaxed) {
                        let doc = bson::to_vec(&doc! {"_id": n}).unwrap();
                        st.insert_one("app", "n", &doc).unwrap();
                        n += 2;
                    }
                });
            }
            let _stop = Stop(&stop);
            for copy in 0..8 {
                std::thread::sleep(std::time::Duration::from_millis(300));
                let (copied, _home) = open(&files.copy(), mode);
                for start in 0..3 {
                    let doc = bson::to_vec(&doc! {"_id": start}).unwrap();
                    copied
                        .insert_one("local", "startup_log", &doc)
                        .unwrap_or_else(|e| panic!("{mode:?}, copy {copy}, start {start}: {e:?}"));
                }
                check(&copied, &format!("{mode:?}, copy {copy}"));
                assert_eq!(copied.size_recounts(), 0);
            }
        });
    }
}

/// A standalone's checkpoint also holds writes made after the position it is
/// replayed from: replaying an older write over a newer one is not refused.
#[test]
fn a_standalone_copied_while_one_document_changes_opens() {
    let mode = MODES[1];
    let files = Memory::default();
    let (st, _home) = open(&files, mode);
    st.create_index("app", "one", "k_1", &doc! {"k": 1}, &Document::new())
        .unwrap();
    st.insert_one(
        "app",
        "one",
        &bson::to_vec(&doc! {"_id": 1, "k": 0}).unwrap(),
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| {
                let mut n = 0;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    let doc = bson::to_vec(&doc! {"_id": 1, "k": n % 3}).unwrap();
                    st.replace_by_id("app", "one", &Bson::Int32(1), &doc)
                        .unwrap();
                }
            });
        }
        let _stop = Stop(&stop);
        for n in 0..12 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            st.checkpoint_now().unwrap();
            let (copied, _home) = open(&files.copy(), mode);
            check(&copied, &format!("copy {n}"));
            assert_eq!(copied.collection_sizes("app", "one").unwrap().records, 1);
        }
    });
}

/// WiredTiger logs a table's creation and its drop as several records each: a
/// kill can leave a table without its file. The store opens, and what is left
/// of the table goes.
#[test]
fn a_store_killed_while_a_table_is_made_or_dropped_opens() {
    for mode in MODES {
        let files = Cut::default();
        let (st, _home) = open_on(Arc::new(files.clone()), mode);
        *files.states.lock().unwrap() = Some(Vec::new());
        let doc = bson::to_vec(&doc! {"_id": 1}).unwrap();
        st.insert_one("app", "c", &doc).unwrap();
        let table = st.collection_table_name("app", "c").unwrap().unwrap();
        st.drop_collection("app", "c").unwrap();
        for _ in 0..200 {
            st.reap_dropped_tables();
            if !st.wt_table_names().unwrap().contains(&table) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!st.wt_table_names().unwrap().contains(&table), "{mode:?}");
        let states = files.states.lock().unwrap().take().unwrap();
        assert!(states.len() > 10, "{mode:?}: {}", states.len());
        for (n, state) in states.iter().enumerate() {
            let (left, _home) = open(state, mode);
            let what = format!("{mode:?}, state {n} of {}", states.len());
            check(&left, &what);
            if left.collection_exists("app", "c").unwrap() {
                let held = left.collection_sizes("app", "c").unwrap().records;
                assert!((0..=1).contains(&held), "{what}: {held}");
            } else {
                assert!(!left.wt_table_names().unwrap().contains(&table), "{what}");
            }
        }
    }
}

/// A crash takes the store back to the last checkpoint's replay position,
/// and the drops and creations after it go together: a collection an index
/// build made again is not left beside the one its drop removed, and an
/// index loaded into a collection that is not there yet counts for nothing.
#[test]
fn collections_made_after_the_replay_position_go_with_it() {
    for mode in MODES {
        let files = Memory::default();
        let (st, _home) = open(&files, mode);
        let key = doc! {"k": 1};
        let new = |n: i32| bson::to_vec(&doc! {"_id": n, "k": n}).unwrap();
        for coll in ["again", "options"] {
            st.insert_one("app", coll, &new(1)).unwrap();
        }
        st.checkpoint_now().unwrap();
        // The entry of an operation that has not ended holds the position.
        let ending = st.op_scope();
        st.insert_one("app", "held", &new(1)).unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                st.drop_collection("app", "again").unwrap();
                st.create_index("app", "again", "k_1", &key, &Document::new())
                    .unwrap();
                st.drop_collection("app", "options").unwrap();
                st.set_collection_options("app", "options", &doc! {"a": 1})
                    .unwrap();
                st.insert("app", "loaded", (0..50).map(new).collect(), true)
                    .unwrap();
                st.create_index("app", "loaded", "k_1", &key, &Document::new())
                    .unwrap();
            });
        });
        st.checkpoint_now().unwrap();
        drop(ending);
        // Everything is in the log now, as far as a member's replay reads it.
        st.flush_journal().unwrap();
        let copy = files.copy();
        let what = format!("{mode:?}");
        let (copied, _home) = open(&copy, mode);
        assert_eq!(copied.size_recounts(), 0, "{what} was counted");
        check(&copied, &what);
        assert_eq!(
            copied.list_collections("app").unwrap(),
            st.list_collections("app").unwrap(),
            "{what}"
        );
        for coll in st.list_collections("app").unwrap() {
            assert_eq!(
                copied.collection_uuid("app", &coll).unwrap(),
                st.collection_uuid("app", &coll).unwrap(),
                "{what}: {coll}"
            );
            assert_eq!(
                copied.scan_collection("app", &coll).unwrap(),
                st.scan_collection("app", &coll).unwrap(),
                "{what}: {coll}"
            );
        }
    }
}

/// A table dropped while the store runs is gone after a crash too, wherever
/// the last checkpoint and its replay position fall about the drop.
#[test]
fn a_store_copied_while_collections_come_and_go_opens() {
    for mode in MODES {
        let files = Memory::default();
        let (st, _home) = open(&files, mode);
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            for t in 0..3 {
                let (st, stop) = (&st, &stop);
                s.spawn(move || {
                    let mut n = 0;
                    while !stop.load(Ordering::Relaxed) {
                        n += 1;
                        let coll = format!("c{t}_{}", n % 3);
                        st.create_index("app", &coll, "k_1", &doc! {"k": 1}, &Document::new())
                            .unwrap();
                        let doc = bson::to_vec(&doc! {"_id": n, "k": n}).unwrap();
                        st.insert_one("app", &coll, &doc).unwrap();
                        if n % 2 == 0 {
                            st.drop_collection("app", &coll).unwrap();
                        }
                    }
                });
            }
            let _stop = Stop(&stop);
            for n in 0..12 {
                std::thread::sleep(std::time::Duration::from_millis(20));
                st.checkpoint_now().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(n * 5));
                let (copied, _home) = open(&files.copy(), mode);
                check(&copied, &format!("copy {n}"));
                for coll in copied.list_collections("app").unwrap() {
                    let all = copied.count_matching("app", &coll, &doc! {}, None);
                    let held = copied.collection_sizes("app", &coll).unwrap().records;
                    assert_eq!(all.unwrap() as i64, held, "{coll} of copy {n}");
                }
            }
        });
    }
}
