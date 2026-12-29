//! A SQL row's tuple header is kept beside its record, not in it (RP-1074):
//! the PostgreSQL server (`sql_rows`) reads and writes whole rows, and every
//! other reader of the store -- the MongoDB server, mongod -- sees the
//! record alone. Against real WiredTiger.

#[path = "support/self_kill.rs"]
mod self_kill;

use bson::{doc, Bson, Document};
use secantus_storage::{Storage, StorageOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_home() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("secantus-headers-{}-{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The store as the PostgreSQL server (`sql`) or the MongoDB server opens it.
fn open(home: &Path, sql: bool) -> Storage {
    Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            durable: Some(true),
            sql_rows: sql,
            ..StorageOptions::default()
        },
    )
    .unwrap()
}

/// A store whose data tables are not logged, as a replica-set member's are.
fn open_unlogged(home: &Path, sql: bool) -> Storage {
    Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            data_nonlogged: Some(true),
            oplog_nonlogged: Some(false),
            sql_rows: sql,
            ..StorageOptions::default()
        },
    )
    .unwrap()
}

fn enc(d: &Document) -> Vec<u8> {
    bson::to_vec(d).unwrap()
}

fn bare(id: i32, v: i32) -> Document {
    doc! {"_id": id, "v": v}
}

fn row(id: i32, v: i32, xmin: i64, ctid: i64) -> Document {
    let mut d = bare(id, v);
    d.extend(doc! {
        "__sys_xmin": xmin, "__sys_cid": 2_i64, "__sys_xmax": 0_i64, "__sys_ctid": ctid,
    });
    d
}

fn rows(st: &Storage, coll: &str) -> Vec<Document> {
    let mut out: Vec<Document> = st
        .find_matching("pg", coll, &doc! {})
        .unwrap()
        .iter()
        .map(|b| bson::from_slice(b).unwrap())
        .collect();
    out.sort_by_key(|d| d.get_i32("_id").unwrap());
    out
}

fn set(st: &Storage, id: i32, fields: Document) {
    st.update_matching(
        "pg",
        "t",
        &doc! {"_id": id},
        &doc! {"$set": fields},
        true,
        false,
        &[],
        &secantus_core::vars::Vars::new(),
        None,
        None,
        false,
    )
    .unwrap();
}

/// The kept sizes agree with a walk of the records.
#[track_caller]
fn check_sizes(st: &Storage) {
    assert_eq!(
        st.collection_sizes("pg", "t").unwrap(),
        st.counted_collection_sizes("pg", "t").unwrap()
    );
}

/// Every way a row is written and read, then handed to the MongoDB server:
/// it sees the records alone, and the rows it writes lose their headers; a
/// row it leaves alone keeps its own.
#[test]
fn a_header_is_beside_its_record() {
    let home = temp_home();
    {
        let st = open(&home, true);
        st.insert_one("pg", "t", &enc(&row(1, 10, 700, 1))).unwrap();
        st.insert(
            "pg",
            "t",
            (2..=5)
                .map(|i| enc(&row(i, 10 * i, 701, i.into())))
                .collect(),
            true,
        )
        .unwrap();
        set(
            &st,
            2,
            doc! {"v": 21, "__sys_xmin": 702_i64, "__sys_ctid": 6_i64},
        );
        st.replace_by_id("pg", "t", &Bson::Int32(3), &enc(&row(3, 31, 703, 7)))
            .unwrap();
        st.delete_by_id("pg", "t", &Bson::Int32(5)).unwrap();
        // Found by its header, as a TID condition finds it.
        let found = st
            .find_matching("pg", "t", &doc! {"__sys_ctid": {"$gte": 7_i64}})
            .unwrap();
        assert_eq!(found, vec![enc(&row(3, 31, 703, 7))]);
        assert_eq!(
            rows(&st, "t"),
            vec![
                row(1, 10, 700, 1),
                row(2, 21, 702, 6),
                row(3, 31, 703, 7),
                row(4, 40, 701, 4),
            ]
        );
        check_sizes(&st);
    }
    {
        let st = open(&home, false);
        assert_eq!(
            rows(&st, "t"),
            vec![bare(1, 10), bare(2, 21), bare(3, 31), bare(4, 40)]
        );
        check_sizes(&st);
        set(&st, 2, doc! {"v": 22});
        st.delete_by_id("pg", "t", &Bson::Int32(4)).unwrap();
        st.insert_one("pg", "t", &enc(&bare(6, 60))).unwrap();
        // A client's own fields of these names are its own.
        st.insert_one("pg", "mine", &enc(&row(1, 1, 9, 9))).unwrap();
        assert_eq!(rows(&st, "mine"), vec![row(1, 1, 9, 9)]);
        check_sizes(&st);
    }
    {
        let st = open(&home, true);
        assert_eq!(
            rows(&st, "t"),
            vec![
                row(1, 10, 700, 1),
                bare(2, 22),
                row(3, 31, 703, 7),
                bare(6, 60),
            ]
        );
        check_sizes(&st);
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// A header is written in its record's transaction.
#[test]
fn a_rollback_takes_the_header_back() {
    let home = temp_home();
    let st = open(&home, true);
    st.insert_one("pg", "t", &enc(&row(1, 1, 700, 1))).unwrap();
    st.insert_one("pg", "t", &enc(&row(2, 2, 700, 2))).unwrap();
    let mut txn = st.begin_user_transaction().unwrap();
    st.with_user_transaction(&mut txn, || {
        set(
            &st,
            1,
            doc! {"v": 9, "__sys_xmin": 800_i64, "__sys_ctid": 3_i64},
        );
        st.delete_by_id("pg", "t", &Bson::Int32(2)).unwrap();
        st.insert_one("pg", "t", &enc(&row(3, 3, 800, 4))).unwrap();
        assert_eq!(rows(&st, "t"), vec![row(1, 9, 800, 3), row(3, 3, 800, 4)]);
    })
    .unwrap();
    // Another session sees neither the records' change nor the headers'.
    assert_eq!(rows(&st, "t"), vec![row(1, 1, 700, 1), row(2, 2, 700, 2)]);
    st.rollback_user_transaction(&mut txn).unwrap();
    drop(txn);
    assert_eq!(rows(&st, "t"), vec![row(1, 1, 700, 1), row(2, 2, 700, 2)]);
    check_sizes(&st);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

/// A dropped table's headers go with it, at the latest as the store next
/// opens, and a table of the same name starts with none.
#[test]
fn a_drop_takes_the_headers_with_it() {
    let home = temp_home();
    {
        let st = open(&home, true);
        for coll in ["t", "kept"] {
            let docs = (0..500).map(|i| enc(&row(i, i, 700, (i + 1).into())));
            st.insert("pg", coll, docs.collect(), true).unwrap();
        }
        assert_eq!(st.tuple_header_count().unwrap(), 1000);
        st.drop_collection("pg", "t").unwrap();
        st.insert_one("pg", "t", &enc(&bare(1, 1))).unwrap();
        assert_eq!(rows(&st, "t"), vec![bare(1, 1)]);
        // The table goes once a checkpoint no longer holds it.
        st.checkpoint_now().unwrap();
    }
    let st = open(&home, true);
    assert_eq!(st.tuple_header_count().unwrap(), 500);
    assert_eq!(rows(&st, "kept").len(), 500);
    assert_eq!(rows(&st, "kept")[7], row(7, 7, 700, 8));
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

/// A reader never sees one version's record with another's header, in a scan
/// or by `_id`, with no transaction around the read.
#[test]
fn a_read_sees_a_record_with_its_own_header() {
    let home = temp_home();
    let st = open(&home, true);
    let docs = (0..20).map(|i| enc(&row(i, 1000, 1000, (i + 1).into())));
    st.insert("pg", "t", docs.collect(), true).unwrap();
    let done = AtomicBool::new(false);
    let checked = AtomicU32::new(0);
    let check = |d: Document| {
        assert_eq!(
            i64::from(d.get_i32("v").unwrap()),
            d.get_i64("__sys_xmin").unwrap(),
            "{d}"
        );
        checked.fetch_add(1, Ordering::Relaxed);
    };
    std::thread::scope(|s| {
        s.spawn(|| {
            for n in 1001..1400 {
                set(&st, n % 20, doc! {"v": n, "__sys_xmin": i64::from(n)});
            }
            done.store(true, Ordering::Release);
        });
        for _ in 0..2 {
            s.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    rows(&st, "t").into_iter().for_each(check);
                    let one = st.find_by_id("pg", "t", &Bson::Int32(7)).unwrap().unwrap();
                    check(bson::from_slice(&one).unwrap());
                }
            });
        }
    });
    assert!(checked.load(Ordering::Relaxed) > 100);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

/// A store whose data tables are recovered by replaying the oplog: after a
/// SIGKILL every row has its whole header again -- one only updated since
/// the checkpoint, whose entry holds the fields that changed, among them --
/// whichever server's open replays it.
#[test]
fn a_killed_unlogged_store_recovers_its_headers() {
    const CHILD: &str = "SECANTUS_HEADERS_KILL_CHILD";
    if let Ok(home) = std::env::var(CHILD) {
        let st = open_unlogged(Path::new(&home), true);
        for id in 1..=3 {
            st.insert_one("pg", "t", &enc(&row(id, id, 700, id.into())))
                .unwrap();
        }
        st.stable_checkpoint().unwrap();
        set(
            &st,
            1,
            doc! {"v": 11, "__sys_xmin": 701_i64, "__sys_ctid": 4_i64},
        );
        st.delete_by_id("pg", "t", &Bson::Int32(2)).unwrap();
        st.insert_one("pg", "t", &enc(&row(5, 5, 702, 5))).unwrap();
        st.flush_journal().unwrap();
        // SIGKILL: no destructor, no close, no flush.
        self_kill::kill_self();
    }
    for sql_replays in [true, false] {
        let home = temp_home();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_killed_unlogged_store_recovers_its_headers",
                "--test-threads=1",
            ])
            .env(CHILD, home.to_str().unwrap())
            .status()
            .unwrap();
        assert!(self_kill::was_killed(&status), "not killed: {status:?}");
        drop(open_unlogged(&home, sql_replays));
        let st = open_unlogged(&home, true);
        assert_eq!(
            rows(&st, "t"),
            vec![row(1, 11, 701, 4), row(3, 3, 700, 3), row(5, 5, 702, 5)],
            "replayed by the SQL server: {sql_replays}"
        );
        // Written again, a replayed row's header is beside it.
        set(&st, 1, doc! {"__sys_xmin": 703_i64});
        set(&st, 5, doc! {"__sys_xmin": 703_i64});
        drop(st);
        let st = open_unlogged(&home, false);
        assert_eq!(rows(&st, "t"), vec![bare(1, 11), bare(3, 3), bare(5, 5)]);
        drop(st);
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// A row the MongoDB server updated just before it was killed comes back
/// without the header it had lost (RP-2125). The replay rolled the store
/// back, which restored the header, and applied the update to the row with
/// that header merged in. An entry that does not write a row's header is
/// not the PostgreSQL server's, which writes one with every row version, so
/// the row is no longer the version its header describes.
#[test]
fn a_row_the_mongodb_server_updated_before_a_kill_has_no_header() {
    const CHILD: &str = "SECANTUS_HEADERS_MDB_KILL_CHILD";
    if let Ok(home) = std::env::var(CHILD) {
        // The MongoDB server's store: rows are read and written without
        // their headers.
        let st = open_unlogged(Path::new(&home), false);
        st.stable_checkpoint().unwrap();
        // A value that reads like a header field's name is a value (#3850).
        set(&st, 1, doc! {"v": 11, "tag": "__sys_x"});
        st.flush_journal().unwrap();
        // SIGKILL: no destructor, no close, no flush.
        self_kill::kill_self();
    }
    for sql_replays in [true, false] {
        let home = temp_home();
        let st = open_unlogged(&home, true);
        for id in 1..=2 {
            st.insert_one("pg", "t", &enc(&row(id, id, 700, id.into())))
                .unwrap();
        }
        drop(st);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_row_the_mongodb_server_updated_before_a_kill_has_no_header",
                "--test-threads=1",
            ])
            .env(CHILD, home.to_str().unwrap())
            .status()
            .unwrap();
        assert!(self_kill::was_killed(&status), "not killed: {status:?}");
        drop(open_unlogged(&home, sql_replays));
        let st = open_unlogged(&home, true);
        let mut updated = bare(1, 11);
        updated.insert("tag", "__sys_x");
        assert_eq!(
            rows(&st, "t"),
            vec![updated, row(2, 2, 700, 2)],
            "replayed by the SQL server: {sql_replays}"
        );
        drop(st);
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// A row whose insert a crash recovery replayed has its header beside it, as
/// the PostgreSQL server wrote it, whichever server's open replayed it: the
/// MongoDB server reads the record alone, and an update it makes drops the
/// header. The store's only headers are those replayed.
#[test]
fn a_replayed_row_has_its_header_beside_it() {
    const CHILD: &str = "SECANTUS_HEADERS_REPLAYED_CHILD";
    if let Ok(home) = std::env::var(CHILD) {
        let st = open_unlogged(Path::new(&home), true);
        st.stable_checkpoint().unwrap();
        st.insert_one("pg", "__sql_catalog__", &enc(&doc! {"_id": "t"}))
            .unwrap();
        for id in 1..=3 {
            st.insert_one("pg", "t", &enc(&row(id, id, 700, id.into())))
                .unwrap();
        }
        set(&st, 3, doc! {"v": 33, "__sys_xmin": 701_i64});
        st.flush_journal().unwrap();
        // SIGKILL: no destructor, no close, no flush.
        self_kill::kill_self();
    }
    for sql_replays in [true, false] {
        let home = temp_home();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_replayed_row_has_its_header_beside_it",
                "--test-threads=1",
            ])
            .env(CHILD, home.to_str().unwrap())
            .status()
            .unwrap();
        assert!(self_kill::was_killed(&status), "not killed: {status:?}");
        if sql_replays {
            drop(open_unlogged(&home, true));
        }
        let st = open_unlogged(&home, false);
        assert_eq!(rows(&st, "t"), vec![bare(1, 1), bare(2, 2), bare(3, 33)]);
        check_sizes(&st);
        set(&st, 1, doc! {"v": 11});
        drop(st);
        let st = open_unlogged(&home, true);
        assert_eq!(
            rows(&st, "t"),
            vec![bare(1, 11), row(2, 2, 700, 2), row(3, 33, 701, 3)],
            "replayed by the SQL server: {sql_replays}"
        );
        check_sizes(&st);
        drop(st);
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// The same row through every replay of the oplog that rebuilds a store: a
/// restore reads the whole history, the row's insert included, and a crash
/// recovery what follows the last checkpoint. The MongoDB server's update
/// drops the header in each, whatever text it writes, and the PostgreSQL
/// server's keeps its new one (#3849, #3850).
#[test]
fn a_restore_drops_the_header_of_a_row_the_mongodb_server_updated() {
    let home = temp_home();
    {
        let st = open(&home, true);
        st.insert_one("pg", "__sql_catalog__", &enc(&doc! {"_id": "t"}))
            .unwrap();
        for id in 1..=4 {
            st.insert_one("pg", "t", &enc(&row(id, id, 700, id.into())))
                .unwrap();
        }
        set(
            &st,
            3,
            doc! {"v": 33, "__sys_xmin": 701_i64, "__sys_ctid": 5_i64},
        );
    }
    {
        let st = open(&home, false);
        set(&st, 1, doc! {"v": 11});
        set(&st, 2, doc! {"tag": "__sys_x"});
        // A client's own fields of these names stay its own.
        st.insert_one("pg", "mine", &enc(&row(1, 1, 9, 9))).unwrap();
    }
    let expected = {
        let st = open(&home, true);
        rows(&st, "t")
    };
    let mut tagged = bare(2, 2);
    tagged.insert("tag", "__sys_x");
    assert_eq!(
        expected,
        vec![bare(1, 11), tagged, row(3, 33, 701, 5), row(4, 4, 700, 4)]
    );
    let target = temp_home();
    secantus_storage::replay::restore_to_timestamp(
        home.to_str().unwrap(),
        target.to_str().unwrap(),
        None,
        None,
        false,
    )
    .unwrap();
    {
        let st = open(&target, true);
        assert_eq!(rows(&st, "t"), expected);
    }
    let st = open(&target, false);
    assert_eq!(rows(&st, "mine"), vec![row(1, 1, 9, 9)]);
    assert_eq!(rows(&st, "t")[3], bare(4, 4));
    // Updated in the restored store, a row loses its header as in any other.
    set(&st, 4, doc! {"v": 44});
    drop(st);
    let st = open(&target, true);
    assert_eq!(rows(&st, "t")[3], bare(4, 44));
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&target);
}
