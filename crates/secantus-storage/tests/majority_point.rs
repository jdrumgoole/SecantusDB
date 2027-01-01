//! The majority-commit point: on a set of one member, what the journal
//! holds. The journal flusher and a journaled write move it; a write that
//! only committed is above it, and a crash may take that write.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bson::{doc, Bson, Document};
use secantus_storage::{Storage, StorageOptions};

const CHILD: &str = "SECANTUS_MAJORITY_CHILD";

fn temp_home() -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("secantus-major-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A store with its data kept by the oplog, and with a replica-set
/// configuration if it is to be a member's: only a member has the point.
fn open(home: &Path, member: bool) -> Storage {
    let st = Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            durable: Some(true),
            data_nonlogged: Some(true),
            oplog_nonlogged: Some(false),
            ..StorageOptions::default()
        },
    )
    .unwrap();
    let configured = doc! {"_id": "rs0"};
    if member
        && st
            .find_matching("local", "system.replset", &configured)
            .unwrap()
            .is_empty()
    {
        let row = bson::to_vec(&configured).unwrap();
        st.insert("local", "system.replset", vec![row], true)
            .unwrap();
        // The journaled wait after it notices the configuration.
        st.flush_journal().unwrap();
    }
    st
}

fn insert(st: &Storage, id: i32) {
    let row = bson::to_vec(&doc! {"_id": id}).unwrap();
    st.insert_one("app", "c", &row).unwrap();
}

fn has(st: &Storage, id: i32) -> bool {
    st.find_by_id("app", "c", &Bson::Int32(id))
        .unwrap()
        .is_some()
}

fn committed_ids(st: &Storage) -> Vec<i32> {
    st.read_majority_oplog(0, 100_000, usize::MAX)
        .unwrap()
        .into_iter()
        .filter_map(|(_, blob)| {
            let e: Document = bson::from_slice(&blob).ok()?;
            if e.get_str("ns") != Ok("app.c") || e.get_str("op") != Ok("i") {
                return None;
            }
            e.get_document("o").ok()?.get_i32("_id").ok()
        })
        .collect()
}

#[test]
fn a_write_is_above_the_point_until_the_journal_holds_it() {
    let home = temp_home();
    let st = open(&home, true);
    insert(&st, 1);
    st.flush_journal().unwrap();
    let before = st.majority_point().unwrap().unwrap();
    assert!(st.read_at(before, || has(&st, 1)).unwrap());

    st.pause_journal_flusher(true);
    // A round that had begun is over.
    std::thread::sleep(Duration::from_millis(300));
    insert(&st, 2);
    let written = st.all_committed_ts();
    let point = st.majority_point().unwrap().unwrap();
    assert!(point < written);
    assert!(has(&st, 2), "a local read sees it");
    assert!(!st.read_at(point, || has(&st, 2)).unwrap());
    assert_eq!(committed_ids(&st), vec![1]);
    let tail = st.majority_tail_seq();
    assert_eq!(st.wait_for_majority_oplog(tail, 50), tail);
    assert!(!st
        .wait_for_majority(written, Duration::from_millis(50))
        .unwrap());

    // The flusher's next round covers it, and wakes who waits.
    let started = Instant::now();
    std::thread::scope(|s| {
        let events = s.spawn(|| {
            let mut at = tail;
            while at == tail && started.elapsed() < Duration::from_secs(20) {
                at = st.wait_for_majority_oplog(tail, 20_000);
            }
            at
        });
        let read = s.spawn(|| st.wait_for_majority(written, Duration::from_secs(20)));
        std::thread::sleep(Duration::from_millis(50));
        st.pause_journal_flusher(false);
        assert!(read.join().unwrap().unwrap());
        assert!(events.join().unwrap() > tail);
    });
    assert!(started.elapsed() < Duration::from_secs(10));
    let point = st.majority_point().unwrap().unwrap();
    assert!(st.read_at(point, || has(&st, 2)).unwrap());
    assert_eq!(committed_ids(&st), vec![1, 2]);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

/// A cluster time handed out with no entry is at the point as soon as every
/// entry is: a client that names it does not wait.
#[test]
fn a_time_of_no_entry_is_not_waited_for() {
    let home = temp_home();
    let st = open(&home, true);
    insert(&st, 1);
    st.flush_journal().unwrap();
    st.pause_journal_flusher(true);
    for _ in 0..3 {
        let now = st.current_cluster_time().unwrap();
        assert!(st.wait_for_majority(now, Duration::ZERO).unwrap());
    }
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

/// A store just made, and one just opened, have a point at once.
#[test]
fn a_store_has_a_point_from_its_first_read() {
    let home = temp_home();
    let st = open(&home, true);
    st.pause_journal_flusher(true);
    let point = st.majority_point().unwrap().unwrap();
    assert!(point.time > 0);
    insert(&st, 1);
    st.pause_journal_flusher(false);
    drop(st);
    let st = open(&home, true);
    st.pause_journal_flusher(true);
    let point = st.majority_point().unwrap().unwrap();
    assert!(st.read_at(point, || has(&st, 1)).unwrap());
    assert_eq!(committed_ids(&st), vec![1]);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

/// A standalone has no such point: its majority reads read the latest data.
#[test]
fn a_standalone_has_no_point() {
    let home = temp_home();
    let st = open(&home, false);
    insert(&st, 1);
    assert_eq!(st.majority_point().unwrap(), None);
    assert_eq!(committed_ids(&st), vec![1]);
    assert!(st
        .wait_for_majority(st.all_committed_ts(), Duration::ZERO)
        .unwrap());
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

/// What a pipeline writes while it reads at the point is written.
#[test]
fn a_write_outside_the_point_stays() {
    let home = temp_home();
    let st = open(&home, true);
    insert(&st, 1);
    st.flush_journal().unwrap();
    let point = st.majority_point().unwrap().unwrap();
    st.read_at(point, || {
        st.outside_read_at(|| {
            insert(&st, 2);
            assert!(has(&st, 2));
        });
        assert!(!has(&st, 2), "the read is still at its point");
    })
    .unwrap();
    assert!(has(&st, 2));
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

/// The child of the kill test: one thread writes, as fast as it can, and
/// waits for no journal; another prints what it reads at the point.
fn child(home: &Path) {
    let st = Arc::new(open(home, true));
    let written = Arc::new(AtomicI32::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (st, written, stop) = (st.clone(), written.clone(), stop.clone());
        std::thread::spawn(move || {
            for id in 1.. {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                insert(&st, id);
                written.store(id, Ordering::SeqCst);
            }
        })
    };
    let mut out = std::io::stdout().lock();
    let mut seen = 0;
    let until = Instant::now() + Duration::from_secs(60);
    while Instant::now() < until {
        let at = st.majority_point().unwrap().unwrap();
        let limit = written.load(Ordering::SeqCst);
        st.read_at(at, || {
            while seen < limit && has(&st, seen + 1) {
                seen += 1;
            }
        })
        .unwrap();
        writeln!(out, "seen {seen}").unwrap();
        out.flush().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
}

/// A process killed while it writes loses nothing that was read at the point.
#[test]
fn a_kill_takes_nothing_read_at_the_point() {
    if let Ok(home) = std::env::var(CHILD) {
        child(Path::new(&home));
        return;
    }
    let mut read = 0;
    for round in 0..6 {
        let home = temp_home();
        let mut killed = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_kill_takes_nothing_read_at_the_point",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, &home)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(killed.stdout.take().unwrap()).lines();
        let mut seen = 0;
        // It has read something, and a moment of its writes later is killed.
        let mut until = None;
        while until.is_none_or(|u| Instant::now() < u) {
            let line = lines
                .next()
                .expect("the child ended by itself")
                .expect("the child's line");
            let Some(n) = line.strip_prefix("seen ") else {
                continue;
            };
            seen = n.parse::<i32>().unwrap();
            if seen > 0 && until.is_none() {
                until = Some(Instant::now() + Duration::from_millis(40 + 37 * round));
            }
        }
        killed.kill().unwrap();
        killed.wait().unwrap();
        // What it had read and said by then counts too.
        for line in lines.map_while(Result::ok) {
            if let Some(n) = line.strip_prefix("seen ").and_then(|n| n.parse().ok()) {
                seen = seen.max(n);
            }
        }
        let st = open(&home, true);
        let missing: Vec<i32> = (1..=seen).filter(|id| !has(&st, *id)).collect();
        assert!(
            missing.is_empty(),
            "round {round}: read at the point and gone: {missing:?}"
        );
        read += seen;
        drop(st);
        std::fs::remove_dir_all(&home).unwrap();
    }
    assert!(read > 0);
}
