//! A collection given a new table file (`Storage::start_new_table`): what a
//! commit, a rollback and a reopen leave, and what an older snapshot may do.
//! Against real WiredTiger.

use bson::{doc, Document};
use secantus_storage::{active_held_rows, Storage, StorageError, StorageOptions, UndoPause};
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

/// Rolling back to a savepoint lists a dropped collection's own table again,
/// with a row committed since the snapshot; a second drop then takes it away.
#[test]
fn a_dropped_table_comes_back_with_rows_the_snapshot_does_not_see() {
    let home = temp_home();
    let st = open(&home);
    setup(&st);
    let mut txn = st.begin_user_transaction().unwrap();
    st.with_user_transaction(&mut txn, || {
        assert_eq!(rows(&st).len(), 3);
        Ok::<_, StorageError>(())
    })
    .unwrap()
    .unwrap();
    st.insert_one("app", "c", &enc(&doc! {"_id": 4, "x": 40}))
        .unwrap();
    let table = st.collection_table_name("app", "c").unwrap();
    assert!(table.is_some());
    st.with_user_transaction(&mut txn, || {
        let held = active_held_rows().unwrap();
        let frame = 1;
        held.lock().unwrap().undo.open(frame);
        assert!(st.drop_collection("app", "c")?);
        assert!(!st.collection_exists("app", "c")?);
        let undone = held.lock().unwrap().undo.rollback_to(frame).unwrap();
        assert!(undone.rows.is_empty(), "the table has its rows");
        {
            let _paused = UndoPause::new(&held);
            for was in &undone.tables {
                st.restore_table(was)?;
            }
        }
        assert_eq!(rows(&st), [(1, 10), (2, 20), (3, 30)]);
        st.insert_one("app", "c", &enc(&doc! {"_id": 5, "x": 50}))?;
        Ok::<_, StorageError>(())
    })
    .unwrap()
    .unwrap();
    st.commit_user_transaction(&mut txn).unwrap();
    assert_eq!(st.collection_table_name("app", "c").unwrap(), table);
    assert_eq!(rows(&st), [(1, 10), (2, 20), (3, 30), (4, 40), (5, 50)]);
}

/// Rows given in place of the snapshot's are what the transaction reads,
/// and no other session sees them; not once it has written the collection.
#[test]
fn rows_of_a_definition_changed_since_replace_the_snapshots() {
    let home = temp_home();
    let st = open(&home);
    setup(&st);
    let mut txn = st.begin_user_transaction().unwrap();
    st.with_user_transaction(&mut txn, || {
        let given = vec![enc(&doc! {"_id": 2, "x": 7}), enc(&doc! {"_id": 9, "x": 8})];
        assert!(st.note_rows_altered("app", "c", given)?);
        assert_eq!(rows(&st), [(2, 7), (9, 8)]);
        Ok::<_, StorageError>(())
    })
    .unwrap()
    .unwrap();
    assert_eq!(rows(&st), [(1, 10), (2, 20), (3, 30)]);
    st.commit_user_transaction(&mut txn).unwrap();
    assert_eq!(rows(&st), [(1, 10), (2, 20), (3, 30)]);

    let mut txn = st.begin_user_transaction().unwrap();
    st.with_user_transaction(&mut txn, || {
        st.insert_one("app", "c", &enc(&doc! {"_id": 6, "x": 60}))?;
        assert!(!st.note_rows_altered("app", "c", Vec::new())?);
        assert_eq!(rows(&st).len(), 4);
        Ok::<_, StorageError>(())
    })
    .unwrap()
    .unwrap();
    st.rollback_user_transaction(&mut txn).unwrap();
}
