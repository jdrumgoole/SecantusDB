//! An oversized multi-document transaction (mongod's
//! TransactionTooLargeForCache): a transaction's writes are unevictable
//! until commit. Where the store keeps the dirty budget (the PostgreSQL
//! server's, and the default) the budget trips first, sized off the cache;
//! without it (the MongoDB server's) WiredTiger rolls back the oldest
//! transaction under a stuck cache, as mongod's does. Against real
//! WiredTiger with a deliberately small cache.

use bson::{doc, Bson, Document};
use secantus_storage::{Storage, StorageError, StorageOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_home() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("secantus-txnbudget-{}-{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn enc(d: &Document) -> Vec<u8> {
    bson::to_vec(d).unwrap()
}

#[test]
fn transaction_dirty_budget_guard() {
    let home = temp_home();
    let cfg = secantus_storage::wt_config("128M", 1000, false, "10MB");
    let st = Storage::open_with_config(home.to_str().unwrap(), &cfg).unwrap();
    let filler = "x".repeat(1024 * 1024);
    // 128M cache -> budget = 128M * 0.75 * 10% (WiredTiger's updates trigger)
    // = ~10M; a document takes 1.25 times its size, so it trips at the eighth.
    let mut txn = st.begin_user_transaction().unwrap();
    let mut tripped = false;
    for i in 0..32i64 {
        let doc_bytes = enc(&doc! {"_id": i, "pad": filler.clone()});
        // The budget can trip at EITHER level, and both are correct:
        //
        //   * the OUTER Err is our own post-statement guard, sized from the
        //     cache;
        //   * the INNER Err is WiredTiger hitting its dirty limit DURING the
        //     statement and rolling back, which the rollback-reason check maps
        //     to the same error.
        //
        // Accepting only the outer one made this test fail on a loaded runner
        // whenever the engine got there first — the flake the rollback-reason
        // classification was written for. It cannot be reproduced on a fast
        // machine (80 runs under 8-way concurrency did not), so CI is where
        // this branch actually gets exercised.
        match st.with_user_transaction(&mut txn, || st.insert("app", "c", vec![doc_bytes], true)) {
            Ok(Ok(_)) => {}
            Ok(Err(StorageError::TransactionTooLargeForCache))
            | Err(StorageError::TransactionTooLargeForCache) => {
                tripped = true;
                break;
            }
            Ok(Err(inner)) => panic!("unexpected error from the statement: {inner}"),
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert!(
        tripped,
        "an oversized transaction must trip the dirty budget"
    );
    st.rollback_user_transaction(&mut txn).unwrap();
    // Nothing from the aborted transaction is visible.
    assert!(st
        .find_by_id("app", "c", &Bson::Int64(0))
        .unwrap()
        .is_none());
    // The same volume outside a transaction is fine (chunked statements).
    let docs: Vec<Vec<u8>> = (0..32i64)
        .map(|i| enc(&doc! {"_id": i, "pad": filler.clone()}))
        .collect();
    let (inserted, errors) = st.insert("app", "c", docs, true).unwrap();
    assert_eq!(inserted, 32);
    assert!(errors.is_empty());
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn async_transaction_dirty_budget_bounds_pending_async() {
    // #750: in async-oplog mode a transaction's statements buffer their oplog
    // entries in `UserTransactionHandle::pending_async` for the whole
    // transaction lifetime. Those bytes are charged to the same dirty budget as
    // the sync path (the accounting runs BEFORE the async buffering branch), so
    // an oversized async transaction trips `TransactionTooLargeForCache` rather
    // than growing the buffer without bound.
    let home = temp_home();
    let st = Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            wt_config: Some(secantus_storage::wt_config("128M", 1000, false, "10MB")),
            data_nonlogged: Some(true),
            // Unlogged data is recovered from a logged oplog (RM-731), whatever
            // the non-logged-oplog CI lane asks.
            oplog_nonlogged: Some(false),
            ..StorageOptions::default()
        },
    )
    .unwrap();
    let filler = "x".repeat(1024 * 1024);
    let mut txn = st.begin_user_transaction().unwrap();
    let mut tripped = false;
    for i in 0..32i64 {
        let doc_bytes = enc(&doc! {"_id": i, "pad": filler.clone()});
        match st.with_user_transaction(&mut txn, || st.insert("app", "c", vec![doc_bytes], true)) {
            Ok(inner) => {
                inner.unwrap();
            }
            Err(StorageError::TransactionTooLargeForCache) => {
                tripped = true;
                break;
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert!(
        tripped,
        "an oversized async transaction must trip the dirty budget, not buffer unbounded"
    );
    st.rollback_user_transaction(&mut txn).unwrap();
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

/// Without the budget (the MongoDB server's store, `txn_dirty_budget:
/// Some(false)`), an oversized transaction ends as mongod's does: WiredTiger
/// rolls back the oldest transaction under a stuck cache, wherever the
/// transaction next calls into it -- a statement, or the catalog checks a
/// statement makes first (`with_user_transaction_checks`). Those checks read
/// on a pooled session until 2026-12-09, which WiredTiger never rolls back:
/// the check waited in eviction for as long as the transaction lived.
#[test]
fn without_the_budget_wiredtiger_rolls_the_transaction_back() {
    // A hang is the failure this guards against: fail it, rather than let the
    // run stop part-way.
    let (done, watch) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if watch
            .recv_timeout(std::time::Duration::from_secs(120))
            .is_err_and(|e| e == std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            eprintln!("an oversized transaction was still running after 120 s");
            std::process::exit(1);
        }
    });
    let home = temp_home();
    let st = Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            // 512 MB, not the 128 of this file's other stores. Which answer
            // the rollback gives is mongod's rule: `TransactionTooLargeForCache`
            // when the transaction holds more than 0.75 of the cache's dirty
            // leaf bytes. A page being evicted counts twice while it is
            // rebuilt, and each of these documents is a page of 1 MB, so in
            // 128 MB, where the rollback comes at 14 to 18 of them, the four
            // eviction threads made 17 the transaction's of 21 dirty, 0.749,
            // and the answer a WriteConflict (CI, 2026-12-20 and 12-24;
            // reproduced 2026-12-29).
            wt_config: Some(secantus_storage::wt_config("512M", 1000, false, "10MB")),
            txn_dirty_budget: Some(false),
            ..StorageOptions::default()
        },
    )
    .unwrap();
    let filler = "x".repeat(1024 * 1024);
    let mut txn = st.begin_user_transaction().unwrap();
    let mut ended = None;
    for i in 0..1024i64 {
        let checked =
            st.with_user_transaction_checks(&mut txn, || st.collection_exists("app", "c"));
        match checked {
            Ok(_) => {}
            Err(e) => {
                ended = Some(("checks", i, e));
                break;
            }
        }
        let doc_bytes = enc(&doc! {"_id": i, "pad": filler.clone()});
        match st.with_user_transaction(&mut txn, || st.insert("app", "c", vec![doc_bytes], true)) {
            Ok(Ok(_)) => {}
            Ok(Err(e)) | Err(e) => {
                ended = Some(("insert", i, e));
                break;
            }
        }
    }
    let (at, documents, err) = ended.expect("WiredTiger never ended a 1 GB transaction");
    assert!(
        matches!(err, StorageError::TransactionTooLargeForCache),
        "ended in the {at} after {documents} MB with {err:?}"
    );
    // Rolled back by WiredTiger, the transaction runs nothing more.
    assert!(matches!(
        st.with_user_transaction(&mut txn, || ()),
        Err(StorageError::TransactionTooLargeForCache)
    ));
    st.rollback_user_transaction(&mut txn).unwrap();
    assert!(st
        .find_by_id("app", "c", &Bson::Int64(0))
        .unwrap()
        .is_none());
    let _ = done.send(());
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

/// The catalog checks of a statement meet the rollback themselves when the
/// cache went stuck between statements: answered at once, as the statement
/// would answer it, where the checks once waited the transaction's lifetime.
/// 14 MB in a 128 MB cache is over WiredTiger's updates trigger and short of
/// where a statement meets the rollback (18-19 MB, measured 2026-12-09); the
/// pause lets eviction give up (its aggressive score reaches its maximum in
/// about 2 s without progress). A pooled-session read at that point was still
/// waiting 5 s later.
#[test]
fn without_the_budget_the_checks_meet_the_rollback() {
    let (done, watch) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if watch
            .recv_timeout(std::time::Duration::from_secs(120))
            .is_err_and(|e| e == std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            eprintln!("the checks were still waiting after 120 s");
            std::process::exit(1);
        }
    });
    let home = temp_home();
    let st = Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            wt_config: Some(secantus_storage::wt_config("128M", 1000, false, "10MB")),
            txn_dirty_budget: Some(false),
            ..StorageOptions::default()
        },
    )
    .unwrap();
    let filler = "x".repeat(1024 * 1024);
    let mut txn = st.begin_user_transaction().unwrap();
    for i in 0..14i64 {
        let doc_bytes = enc(&doc! {"_id": i, "pad": filler.clone()});
        st.with_user_transaction(&mut txn, || st.insert("app", "c", vec![doc_bytes], true))
            .unwrap()
            .unwrap();
    }
    std::thread::sleep(std::time::Duration::from_secs(3));
    let started = std::time::Instant::now();
    let checked = st.with_user_transaction_checks(&mut txn, || st.collection_exists("app", "c"));
    let took = started.elapsed();
    // Which of mongod's two answers to a cache-pressure rollback this is
    // turns on the transaction's share of the cache's dirty leaf bytes as
    // eviction left them over the pause (mongod's
    // `cacheIsInsufficientForTransaction`): 388 here, a WriteConflict on
    // CI's Linux runner (2026-12-09). Either is the rollback met, not waited
    // for; only cache-pressure rollbacks end the transaction this way.
    let answer = match checked {
        Err(e @ (StorageError::TransactionTooLargeForCache | StorageError::WriteConflict)) => e,
        other => panic!("the checks did not meet the rollback: {other:?}"),
    };
    assert!(took < std::time::Duration::from_secs(10), "{took:?}");
    // The next statement does not run, and answers the same.
    let next = st.with_user_transaction(&mut txn, || ());
    assert_eq!(
        format!("{next:?}"),
        format!("{:?}", Err::<(), _>(answer)),
        "the next statement"
    );
    let _ = done.send(());
    st.rollback_user_transaction(&mut txn).unwrap();
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

/// With `transaction_memory`, the cache grows for a transaction that does not fit it
/// and is given back when it ends, committed or not; past `transaction_memory` it is
/// refused as before.
#[test]
fn the_cache_grows_for_a_large_transaction_and_is_given_back() {
    let home = temp_home();
    let config = secantus_storage::wt_config("64M", 1000, false, "10MB").replace(
        "statistics=(fast)",
        "statistics=(fast),eviction_dirty_trigger=50,eviction_updates_trigger=50",
    );
    let st = Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            wt_config: Some(config),
            transaction_memory: Some(512 << 20),
            ..StorageOptions::default()
        },
    )
    .unwrap();
    let filler = "x".repeat(1024 * 1024);
    st.create_collection("app", "c").unwrap();
    let size = || st.cache_size_now().unwrap();
    let write = |txn: &mut _, from: i64, n: i64| {
        (from..from + n).try_for_each(|i| {
            let doc = enc(&doc! {"_id": i, "pad": filler.clone()});
            st.with_user_transaction(txn, || st.insert("app", "c", vec![doc], true))?
                .map(|_| ())
        })
    };
    assert_eq!(size(), 64 << 20);
    // 64 MB takes 19 such documents as it was opened.
    let mut one = st.begin_user_transaction().unwrap();
    let mut two = st.begin_user_transaction().unwrap();
    write(&mut one, 0, 60).unwrap();
    write(&mut two, 100, 30).unwrap();
    let grown = size();
    assert!(grown > 160 << 20 && grown < 260 << 20, "{grown}");
    st.commit_user_transaction(&mut one).unwrap();
    assert_eq!(size(), grown, "the other still needs it");
    st.rollback_user_transaction(&mut two).unwrap();
    assert_eq!(size(), 64 << 20);
    for (id, found) in [(0, true), (59, true), (100, false)] {
        let row = st.find_by_id("app", "c", &Bson::Int64(id)).unwrap();
        assert_eq!(row.is_some(), found, "{id}");
    }
    // One dropped, neither committed nor rolled back.
    let mut left = st.begin_user_transaction().unwrap();
    write(&mut left, 200, 30).unwrap();
    assert!(size() > 64 << 20);
    drop(left);
    assert_eq!(size(), 64 << 20);
    // One that fits a cache of this size does not make it larger.
    let mut small = st.begin_user_transaction().unwrap();
    write(&mut small, 250, 22).unwrap();
    assert_eq!(size(), 64 << 20);
    st.commit_user_transaction(&mut small).unwrap();
    let mut large = st.begin_user_transaction().unwrap();
    assert!(matches!(
        write(&mut large, 300, 140),
        Err(StorageError::TransactionTooLargeForCache)
    ));
    st.rollback_user_transaction(&mut large).unwrap();
    assert_eq!(size(), 64 << 20);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}
