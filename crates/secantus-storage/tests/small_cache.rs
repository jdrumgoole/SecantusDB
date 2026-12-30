//! Large documents in a small cache, against real WiredTiger.
//!
//! A write holds its document dirty in the cache until it commits, and
//! WiredTiger makes a session with no transaction of its own wait while more
//! than 20% of the cache is dirty. A thread that opened such a session inside
//! its own transaction waited for itself: a 15 MB retryable insert never
//! returned with a cache of 128 MB or less (its `config.transactions` row was
//! read on a second session). mongod 8.2.11 takes the same inserts at 64 MB.

use std::sync::mpsc;
use std::time::Duration;

use bson::{doc, Document};
use secantus_storage::{Storage, StorageOptions};

/// A store opened as `secantusd-mdb` opens its own, with a 64 MB cache.
fn open(home: &std::path::Path) -> Storage {
    Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            wt_config: Some(secantus_storage::wt_config("64M", 1000, false, "128MB")),
            replica_set: Some(true),
            oplog_nonlogged: Some(false),
            txn_dirty_budget: Some(false),
            ..Default::default()
        },
    )
    .unwrap()
}

/// `n` bytes no compressor shrinks.
fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn document(id: i64, size: usize) -> Vec<u8> {
    let data = bson::Binary {
        subtype: bson::spec::BinarySubtype::Generic,
        bytes: noise(size, id as u64 + 77),
    };
    bson::to_vec(&doc! {"_id": id, "data": data}).unwrap()
}

/// Run `f` on a thread of its own and fail if it does not return: a wait for
/// the cache that nothing ends has no time limit.
fn returns(what: &str, f: impl FnOnce() + Send + 'static) {
    let (done, ended) = mpsc::channel();
    let run = std::thread::spawn(move || {
        f();
        let _ = done.send(());
    });
    if ended.recv_timeout(Duration::from_secs(60)) == Err(mpsc::RecvTimeoutError::Timeout) {
        // The stuck thread holds the store: nothing can be cleaned up.
        eprintln!("{what} did not return");
        std::process::exit(101);
    }
    run.join().unwrap();
}

fn retryable(txn: i64) -> Option<(Document, i64, Vec<i32>)> {
    Some((doc! {"id": "a session"}, txn, vec![0]))
}

#[test]
fn a_retryable_insert_larger_than_the_dirty_trigger_returns() {
    let home = tempfile::tempdir().unwrap();
    let st = open(home.path());
    returns("a retryable 15 MB insert", move || {
        for id in 0..4 {
            secantus_storage::set_retryable_session(retryable(id));
            secantus_storage::set_insert_positions(Some(vec![0]));
            let (n, errors) = st
                .insert("app", "c", vec![document(id, 15_000_000)], true)
                .unwrap();
            assert_eq!((n, errors.len()), (1, 0));
        }
        secantus_storage::set_retryable_session(None);
        secantus_storage::set_insert_positions(None);
        for id in 0..4 {
            let found = st.find_by_id("app", "c", &bson::Bson::Int64(id)).unwrap();
            assert!(found.unwrap() == document(id, 15_000_000), "{id}");
        }
    });
}

/// The same transaction, seen from inside: a read outside it, and a write of
/// its own that commits, as the PostgreSQL server's `nextval` makes.
#[test]
fn a_session_opened_inside_a_transaction_does_not_wait_for_it() {
    let home = tempfile::tempdir().unwrap();
    let st = open(home.path());
    returns("a second session inside a transaction", move || {
        let small = bson::to_vec(&doc! {"_id": 1i64, "n": 1}).unwrap();
        st.insert("app", "other", vec![small], true).unwrap();
        let mut txn = st.begin_user_transaction().unwrap();
        st.with_user_transaction(&mut txn, || {
            st.insert("app", "c", vec![document(1, 15_000_000)], true)
                .unwrap();
            st.outside_user_transaction(|| {
                let one = bson::Bson::Int64(1);
                assert!(st.find_by_id("app", "other", &one).unwrap().is_some());
                assert!(st.find_by_id("app", "c", &one).unwrap().is_none());
                let two = bson::to_vec(&doc! {"_id": 2i64}).unwrap();
                st.insert("app", "other", vec![two], true).unwrap();
            });
        })
        .unwrap();
        st.commit_user_transaction(&mut txn).unwrap();
        let one = bson::Bson::Int64(1);
        assert!(st.find_by_id("app", "c", &one).unwrap().is_some());
    });
}
