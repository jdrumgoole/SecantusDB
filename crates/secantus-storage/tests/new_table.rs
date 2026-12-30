//! A collection given a new table file (`Storage::start_new_table`): what a
//! commit, a rollback and a reopen leave, and what an older snapshot may do.
//! Against real WiredTiger.

use bson::{doc, Document};
use secantus_storage::{Storage, StorageError, StorageOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_home() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("secantus-newtable-{}-{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The store as the PostgreSQL server opens it, whose ALTER TABLE this is.
fn open(home: &Path) -> Storage {
    Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            sql_rows: true,
            ..Default::default()
        },
    )
    .unwrap()
}

fn enc(d: &Document) -> Vec<u8> {
    bson::to_vec(d).unwrap()
}

/// `(_id, x)` of the rows, by the collection scan and by the index on `x`.
fn rows(st: &Storage) -> Vec<(i32, i32)> {
    let read = |filter: Document| {
        let mut out: Vec<(i32, i32)> = st
            .find_matching("app", "c", &filter)
            .unwrap()
            .iter()
            .map(|b| {
                let d: Document = bson::from_slice(b).unwrap();
                (d.get_i32("_id").unwrap(), d.get_i32("x").unwrap())
            })
            .collect();
        out.sort_unstable();
        out
    };
    let all = read(doc! {});
    assert_eq!(all, read(doc! {"x": {"$gt": 0}}), "the index disagrees");
    all
}

fn setup(st: &Storage) {
    for i in 1..=3 {
        st.insert_one("app", "c", &enc(&doc! {"_id": i, "x": i * 10}))
            .unwrap();
    }
    st.create_index("app", "c", "x_1", &doc! {"x": 1}, &Document::new())
        .unwrap();
}

/// Its rows are those of the new file alone, and the file outlives a reopen.
#[test]
fn a_committed_new_table_replaces_the_rows() {
    let home = temp_home();
    {
        let st = open(&home);
        setup(&st);
        let mut txn = st.begin_user_transaction().unwrap();
        st.with_user_transaction(&mut txn, || {
            assert_eq!(rows(&st).len(), 3);
            Ok::<_, StorageError>(())
        })
        .unwrap()
        .unwrap();
        // Committed since the snapshot: the transaction could not delete it.
        st.insert_one("app", "c", &enc(&doc! {"_id": 4, "x": 40}))
            .unwrap();
        st.with_user_transaction(&mut txn, || {
            st.start_new_table("app", "c")?;
            st.insert_one("app", "c", &enc(&doc! {"_id": 4, "x": 41}))
        })
        .unwrap()
        .unwrap();
        assert_eq!(rows(&st).len(), 4, "not visible before the commit");
        st.commit_user_transaction(&mut txn).unwrap();
        assert_eq!(rows(&st), [(4, 41)]);
        st.insert_one("app", "c", &enc(&doc! {"_id": 1, "x": 11}))
            .unwrap();
    }
    let st = open(&home);
    assert_eq!(rows(&st), [(1, 11), (4, 41)]);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_rolled_back_new_table_leaves_the_old_one() {
    let home = temp_home();
    {
        let st = open(&home);
        setup(&st);
        let mut txn = st.begin_user_transaction().unwrap();
        st.with_user_transaction(&mut txn, || {
            st.start_new_table("app", "c")?;
            st.insert_one("app", "c", &enc(&doc! {"_id": 9, "x": 90}))
        })
        .unwrap()
        .unwrap();
        st.rollback_user_transaction(&mut txn).unwrap();
        assert_eq!(rows(&st), [(1, 10), (2, 20), (3, 30)]);
        st.insert_one("app", "c", &enc(&doc! {"_id": 4, "x": 40}))
            .unwrap();
    }
    let st = open(&home);
    assert_eq!(rows(&st), [(1, 10), (2, 20), (3, 30), (4, 40)]);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

/// What an older transaction wrote would go to the old file and be lost.
#[test]
fn an_older_transaction_cannot_write_to_a_replaced_table() {
    let home = temp_home();
    let st = open(&home);
    setup(&st);
    let mut old = st.begin_user_transaction().unwrap();
    st.with_user_transaction(&mut old, || {
        assert_eq!(rows(&st).len(), 3);
        Ok::<_, StorageError>(())
    })
    .unwrap()
    .unwrap();
    let mut txn = st.begin_user_transaction().unwrap();
    st.with_user_transaction(&mut txn, || st.start_new_table("app", "c"))
        .unwrap()
        .unwrap();
    st.commit_user_transaction(&mut txn).unwrap();
    let wrote = st
        .with_user_transaction(&mut old, || {
            assert_eq!(rows(&st).len(), 3, "it still reads the old file");
            st.insert_one("app", "c", &enc(&doc! {"_id": 9, "x": 90}))
        })
        .unwrap();
    assert!(
        matches!(wrote, Err(StorageError::WriteConflict)),
        "{:?}",
        wrote.err()
    );
    st.rollback_user_transaction(&mut old).unwrap();
    assert_eq!(rows(&st), []);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}
