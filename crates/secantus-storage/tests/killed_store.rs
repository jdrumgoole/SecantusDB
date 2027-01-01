//! A store whose process is killed at any moment opens again, and holds what
//! was acknowledged.
//!
//! Each round runs this test's own executable as a child, which writes, makes
//! and drops collections and indexes from several threads while another takes
//! checkpoints, and kills it at a moment a seed chooses. The child notes each
//! operation once it is acknowledged, in a file a kill does not lose; the
//! parent opens the store and compares it with the state those operations
//! give. `SECANTUS_TEST_SEED` gives other rounds, and
//! `SECANTUS_KILL_ROUNDS` more of them.
//!
//! A kill between two of the records WiredTiger logs for one table is too
//! rare to wait for: the last test makes each of those states itself.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bson::{doc, Bson, Document};
use secantus_storage::{wt_config, Storage, StorageError, StorageOptions};

/// What a child runs: the home, the mode's number and the seed.
const CHILD: &str = "SECANTUS_KILLED_STORE_CHILD";

const THREADS: u64 = 3;

/// How a store keeps its data tables, and whether it is a set's member.
#[derive(Clone, Copy, Debug)]
struct Mode {
    data_nonlogged: bool,
    member: Option<bool>,
}

const MODES: [Mode; 3] = [
    // The tables are logged: WiredTiger's log is what a crash replays.
    Mode {
        data_nonlogged: false,
        member: None,
    },
    // A standalone that replays its oplog.
    Mode {
        data_nonlogged: true,
        member: None,
    },
    // A set's member, taken back to its stable timestamp first.
    Mode {
        data_nonlogged: true,
        member: Some(true),
    },
];

fn open(home: &Path, mode: Mode) -> Result<Storage, StorageError> {
    Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            durable: Some(true),
            data_nonlogged: Some(mode.data_nonlogged),
            oplog_nonlogged: Some(false),
            replica_set: mode.member,
            checkpoint_seconds: Some(1),
            ..StorageOptions::default()
        },
    )
}

struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        // One step of splitmix64: near seeds give far states, never 0.
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        Self((z ^ (z >> 31)) | 1)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// One operation on the thread's own collection.
#[derive(Clone, Copy, Debug)]
enum Op {
    Index,
    DropIndex,
    Insert { id: i32, k: i32 },
    Replace { id: i32, k: i32 },
    Delete { id: i32 },
    Drop,
}

/// The `n`th operation of a thread, and its collection. `churn` is mostly
/// tables made and dropped; without it, mostly writes.
fn op(r: &mut Random, churn: bool) -> (usize, Op) {
    let coll = r.below(3) as usize;
    let (id, k) = (r.below(20) as i32, r.below(5) as i32);
    let of = if churn { 8 } else { 40 };
    let op = match r.below(of) {
        0 => Op::Index,
        1 => Op::DropIndex,
        2 | 3 => Op::Drop,
        n if n % 4 == 3 => Op::Delete { id },
        n if n % 4 == 2 => Op::Replace { id, k },
        _ => Op::Insert { id, k },
    };
    (coll, op)
}

fn coll_name(thread: u64, coll: usize) -> String {
    format!("t{thread}_{coll}")
}

fn body(id: i32, k: i32) -> Document {
    doc! {"_id": id, "k": k, "pad": "x".repeat(100 * k as usize)}
}

fn apply(st: &Storage, coll: &str, op: Op) {
    match op {
        Op::Index => {
            st.create_index("app", coll, "k_1", &doc! {"k": 1}, &Document::new())
                .unwrap();
        }
        Op::DropIndex => {
            st.drop_index("app", coll, "k_1").unwrap();
        }
        Op::Insert { id, k } => {
            let bytes = bson::to_vec(&body(id, k)).unwrap();
            match st.insert_one("app", coll, &bytes) {
                Ok(_) | Err(StorageError::DuplicateId) => {}
                Err(e) => panic!("{coll} {op:?}: {e}"),
            }
        }
        Op::Replace { id, k } => {
            let bytes = bson::to_vec(&body(id, k)).unwrap();
            st.replace_by_id("app", coll, &Bson::Int32(id), &bytes)
                .unwrap();
        }
        Op::Delete { id } => {
            st.delete_by_id("app", coll, &Bson::Int32(id)).unwrap();
        }
        Op::Drop => {
            st.drop_collection("app", coll).unwrap();
        }
    }
}

/// A thread's three collections, as its operations leave them: each
/// document's `k` by its `_id`.
type Model = [std::collections::BTreeMap<i32, i32>; 3];

fn apply_model(m: &mut Model, coll: usize, op: Op) {
    match op {
        Op::Index | Op::DropIndex => {}
        Op::Insert { id, k } => {
            m[coll].entry(id).or_insert(k);
        }
        Op::Replace { id, k } => {
            m[coll].entry(id).and_modify(|have| *have = k);
        }
        Op::Delete { id } => {
            m[coll].remove(&id);
        }
        Op::Drop => m[coll].clear(),
    }
}

fn acknowledged(home: &Path, thread: u64) -> PathBuf {
    home.with_extension(format!("acknowledged-{thread}"))
}

/// A writer that fails ends the child, which the parent takes as a failure.
struct EndOnPanic;

impl Drop for EndOnPanic {
    fn drop(&mut self) {
        std::process::exit(3);
    }
}

/// What the killed process runs; it ends only by the kill.
fn child(what: &str) -> ! {
    let mut parts = what.splitn(4, ':');
    let mut number = || parts.next().unwrap().parse::<u64>().unwrap();
    let (mode, seed, churn) = (MODES[number() as usize], number(), number() == 1);
    let home = PathBuf::from(parts.next().unwrap());
    let st = open(&home, mode).unwrap();
    st.insert_one("app", "one", &bson::to_vec(&body(1, 0)).unwrap())
        .unwrap();
    st.flush_journal().unwrap();
    println!("ready");
    std::io::stdout().flush().unwrap();
    std::thread::scope(|s| {
        for t in 0..THREADS {
            let (st, home) = (&st, &home);
            s.spawn(move || {
                let _end = EndOnPanic;
                let mut done = std::fs::File::create(acknowledged(home, t)).unwrap();
                let mut r = Random::new(seed * 10 + t);
                loop {
                    let (coll, op) = op(&mut r, churn);
                    apply(st, &coll_name(t, coll), op);
                    // As a client's `j: true` waits, before it is answered.
                    st.flush_journal().unwrap();
                    done.write_all(b".").unwrap();
                    if !churn {
                        // One document every thread writes: a checkpoint
                        // holds a newer state of it than where it is
                        // replayed from.
                        let bytes = bson::to_vec(&body(1, r.below(5) as i32)).unwrap();
                        st.replace_by_id("app", "one", &Bson::Int32(1), &bytes)
                            .unwrap();
                    }
                }
            });
        }
        loop {
            st.checkpoint_now().unwrap();
            st.reap_dropped_tables();
            std::thread::sleep(Duration::from_millis(5));
        }
    })
}

/// Kills the child however the round ends.
struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        // SIGKILL (`TerminateProcess` on Windows): no destructor, no flush.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

static HOMES: AtomicU64 = AtomicU64::new(0);

/// [`open`], which must answer: a recovery that tries one write for ever is a
/// store that does not open.
fn reopen(home: &Path, mode: Mode, what: &str) -> Storage {
    let (tell, told) = std::sync::mpsc::channel();
    let home = home.to_path_buf();
    std::thread::spawn(move || drop(tell.send(open(&home, mode))));
    match told.recv_timeout(Duration::from_secs(120)) {
        Ok(Ok(st)) => st,
        Ok(Err(e)) => panic!("{what}: the store does not open: {e}"),
        Err(e) => panic!("{what}: the store does not open: {e}"),
    }
}

/// One round: run a child, kill it, and check the store it leaves.
fn round(test: &str, mode_at: usize, seed: u64, churn: bool) {
    let mode = MODES[mode_at];
    let what = format!("{mode:?}, seed {seed}");
    let n = HOMES.fetch_add(1, Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!("secantus-killed-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    {
        let mut child = Kill(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--test-threads=1", "--nocapture"])
                .env(
                    CHILD,
                    format!("{mode_at}:{seed}:{}:{}", u8::from(churn), home.display()),
                )
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut out = child.0.stdout.take().unwrap();
        let mut said = Vec::new();
        while !String::from_utf8_lossy(&said).contains("ready") {
            let mut byte = [0; 1];
            assert_eq!(out.read(&mut byte).unwrap(), 1, "{what}: no store");
            said.push(byte[0]);
        }
        let run = Random::new(seed).below(300_000);
        std::thread::sleep(Duration::from_micros(run));
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "{what}: the child ended by itself"
        );
    }
    let st = reopen(&home, mode, &what);
    let counted = |coll: &str| {
        assert_eq!(
            st.collection_sizes("app", coll).unwrap(),
            st.counted_collection_sizes("app", coll).unwrap(),
            "{what}: {coll}"
        );
    };
    let held = |coll: &str| -> std::collections::BTreeMap<i32, i32> {
        st.find_matching("app", coll, &Document::new())
            .unwrap()
            .iter()
            .map(|bytes| {
                let d: Document = bson::from_slice(bytes).unwrap();
                (d.get_i32("_id").unwrap(), d.get_i32("k").unwrap())
            })
            .collect()
    };
    assert_eq!(held("one").len(), 1, "{what}");
    counted("one");
    for t in 0..THREADS {
        let path = acknowledged(&home, t);
        let done = std::fs::metadata(&path).map_or(0, |m| m.len());
        let mut r = Random::new(seed * 10 + t);
        let mut model = Model::default();
        for _ in 0..done {
            let (coll, op) = op(&mut r, churn);
            apply_model(&mut model, coll, op);
            if !churn {
                r.below(5);
            }
        }
        let now: Model = std::array::from_fn(|c| held(&coll_name(t, c)));
        if now != model {
            // The operation the kill cut short may be there too.
            let (coll, op) = op(&mut r, churn);
            apply_model(&mut model, coll, op);
            assert_eq!(now, model, "{what}: thread {t} after {done} and {op:?}");
        }
        for c in 0..3 {
            if st.collection_exists("app", &coll_name(t, c)).unwrap() {
                counted(&coll_name(t, c));
            }
        }
        let _ = std::fs::remove_file(path);
    }
    // It goes on being a store: written, closed and opened again.
    st.insert_one("app", "after", &bson::to_vec(&body(1, 1)).unwrap())
        .unwrap();
    drop(st);
    let st = reopen(&home, mode, &what);
    assert_eq!(
        st.count_matching("app", "after", &Document::new(), None)
            .unwrap(),
        1
    );
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

fn rounds(test: &str, plain: u64, churn: bool) {
    if let Ok(what) = std::env::var(CHILD) {
        child(&what);
    }
    let number = |name: &str| std::env::var(name).ok().map(|s| s.parse::<u64>().unwrap());
    let salt = number("SECANTUS_TEST_SEED").unwrap_or(0) * 1_000_003;
    for n in 0..number("SECANTUS_KILL_ROUNDS").unwrap_or(plain) {
        for mode in 0..MODES.len() {
            round(test, mode, salt + n * 3 + mode as u64, churn);
        }
    }
}

/// A crash goes back to a moment before the last drops: whatever tables a
/// kill leaves, the store opens.
#[test]
fn a_store_killed_while_tables_come_and_go_opens() {
    rounds("a_store_killed_while_tables_come_and_go_opens", 25, true);
}

/// A checkpoint of a standalone also holds writes made after the position a
/// crash replays from: replaying them again gives what was acknowledged.
#[test]
fn a_store_killed_while_it_is_written_holds_what_was_acknowledged() {
    rounds(
        "a_store_killed_while_it_is_written_holds_what_was_acknowledged",
        10,
        false,
    );
}

/// The log of a store at `home`, all its files in order, without the zeros
/// after its last record.
fn log(home: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(home.join("journal"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains("WiredTigerLog."))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let mut bytes = std::fs::read(&p).unwrap();
            let end = bytes.iter().rposition(|b| *b != 0).map_or(0, |at| at + 1);
            bytes.truncate(end);
            (p.strip_prefix(home).unwrap().to_path_buf(), bytes)
        })
        .collect()
}

fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (from, to) = (e.path(), to.join(e.file_name()));
        if from.is_dir() {
            copy(&from, &to)?;
        } else if !from.to_string_lossy().contains("WiredTigerLog.") {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// The store at `files` with its log cut wherever a record can end from
/// `from` on opens, and holds the collection `app.c` whole or not at all.
fn every_cut_opens(files: &Path, log: &(PathBuf, Vec<u8>), from: usize, mode: Mode, table: &str) {
    let (name, bytes) = log;
    // A record starts at a multiple of 128 bytes.
    for cut in from.div_ceil(128)..=bytes.len().div_ceil(128) {
        let cut = (cut * 128).min(bytes.len());
        let what = format!("{mode:?}, {cut} of {} bytes of log", bytes.len());
        let left = files.with_extension(format!("cut-{cut}"));
        copy(files, &left).unwrap();
        std::fs::write(left.join(name), &bytes[..cut]).unwrap();
        let st = reopen(&left, mode, &what);
        if st.collection_exists("app", "c").unwrap() {
            let held = st.collection_sizes("app", "c").unwrap();
            let counted = st.counted_collection_sizes("app", "c").unwrap();
            assert_eq!(held, counted, "{what}");
            assert!((0..=1).contains(&held.records), "{what}: {}", held.records);
        } else {
            assert!(
                !st.wt_table_names().unwrap().contains(&table.to_string()),
                "{what}"
            );
        }
        drop(st);
        std::fs::remove_dir_all(&left).unwrap();
    }
}

/// WiredTiger logs a table's creation and its drop as several records each: a
/// kill can leave a table without its file. The store opens, and what is left
/// of the table goes.
#[test]
fn a_store_whose_log_ends_within_a_table_made_or_dropped_opens() {
    for (at, mode) in MODES.into_iter().enumerate() {
        let root =
            std::env::temp_dir().join(format!("secantus-cut-log-{}-{at}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("store");
        std::fs::create_dir_all(&home).unwrap();
        let st = Storage::open_with_options(
            home.to_str().unwrap(),
            &StorageOptions {
                durable: Some(true),
                data_nonlogged: Some(mode.data_nonlogged),
                oplog_nonlogged: Some(false),
                replica_set: mode.member,
                // None but the ones asked for.
                checkpoint_seconds: Some(3600),
                // Log files that are read and copied in no time.
                wt_config: Some(wt_config("64M", 100, false, "1MB")),
                ..StorageOptions::default()
            },
        )
        .unwrap();
        // The log's one file, and where it ends now.
        let log_now = || {
            st.flush_journal().unwrap();
            let mut files = log(&home);
            assert_eq!(files.len(), 1, "{mode:?}");
            files.remove(0)
        };
        st.checkpoint_now().unwrap();
        let from = log_now().1.len();
        st.insert_one("app", "c", &bson::to_vec(&body(1, 1)).unwrap())
            .unwrap();
        let made = log_now();
        let files = root.join("made");
        copy(&home, &files).unwrap();
        let table = st.collection_table_name("app", "c").unwrap().unwrap();
        every_cut_opens(&files, &made, from, mode, &table);
        // A checkpoint begun after the drop releases the table, which goes a
        // moment later: the files are taken between the two.
        let mut tries = 0;
        let (files, from, table) = loop {
            let table = st.collection_table_name("app", "c").unwrap().unwrap();
            let files = root.join(format!("dropped-{tries}"));
            st.drop_collection("app", "c").unwrap();
            st.checkpoint_now().unwrap();
            let from = log_now().1.len();
            let name = table.trim_start_matches("table:");
            match copy(&home, &files) {
                Ok(()) if files.join(format!("{name}.wt")).exists() => {
                    break (files, from, table);
                }
                Ok(()) => {}
                // It went while the files were being copied.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => panic!("{mode:?}: {e}"),
            }
            tries += 1;
            assert!(tries < 50, "{mode:?}: {table} was always gone at once");
            st.insert_one("app", "c", &bson::to_vec(&body(1, 1)).unwrap())
                .unwrap();
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while st.wt_table_names().unwrap().contains(&table) {
            assert!(
                std::time::Instant::now() < deadline,
                "{mode:?}: {table} stays"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let dropped = log_now();
        assert!(dropped.1.len() > from, "{mode:?}");
        every_cut_opens(&files, &dropped, from, mode, &table);
        drop(st);
        std::fs::remove_dir_all(&root).unwrap();
    }
}

/// A database may have a `.` in its name (`create database "a.b"` on the
/// PostgreSQL server), and then shares a namespace with a collection of
/// another: each is still there after a kill, with what it holds.
#[test]
fn a_killed_store_with_a_dot_in_a_database_name_opens() {
    const TEST: &str = "a_killed_store_with_a_dot_in_a_database_name_opens";
    // Its tables logged, as the PostgreSQL server has them.
    let mode = MODES[0];
    let two = [("a.b", "t", 3), ("a", "b.t", 5)];
    if let Ok(home) = std::env::var(CHILD) {
        let st = open(Path::new(&home), mode).unwrap();
        for (db, coll, rows) in two {
            st.create_index(db, coll, "k_1", &doc! {"k": 1}, &doc! {"sqlOid": 7})
                .unwrap();
            for id in 0..rows {
                st.insert_one(db, coll, &bson::to_vec(&body(id, id)).unwrap())
                    .unwrap();
            }
        }
        st.flush_journal().unwrap();
        println!("ready");
        std::io::stdout().flush().unwrap();
        loop {
            std::thread::park();
        }
    }
    let home = tempfile::tempdir().unwrap();
    let mut child = Kill(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--test-threads=1", "--nocapture"])
            .env(CHILD, home.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut out = child.0.stdout.take().unwrap();
    let mut said = Vec::new();
    while !String::from_utf8_lossy(&said).contains("ready") {
        let mut byte = [0; 1];
        assert_eq!(out.read(&mut byte).unwrap(), 1, "no store");
        said.push(byte[0]);
    }
    drop(child);
    let st = reopen(home.path(), mode, TEST);
    for (db, coll, rows) in two {
        let all = st.find_matching(db, coll, &Document::new()).unwrap();
        assert_eq!(all.len(), rows as usize, "{db} {coll}");
        let by_index = st.find_matching(db, coll, &doc! {"k": 2}).unwrap();
        assert_eq!(by_index.len(), 1, "{db} {coll}");
    }
}
