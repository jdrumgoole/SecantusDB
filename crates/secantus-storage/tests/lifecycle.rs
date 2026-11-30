//! Collection / database lifecycle tests (Phase 4 sub-phase 5b):
//! `create_collection`, `drop_collection`, `drop_database`,
//! `rename_collection`, and `list_databases` in the Rust storage engine —
//! data + index upkeep and the `op: "c"` command oplog entries. Against real
//! WiredTiger.

use bson::{doc, Bson, Document};
use secantus_storage::Storage;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_home() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("secantus-life-{}-{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn with_db(body: impl FnOnce(&Storage)) {
    let home = temp_home();
    let st = Storage::open(home.to_str().unwrap()).unwrap();
    body(&st);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

fn enc(d: &Document) -> Vec<u8> {
    bson::to_vec(d).unwrap()
}

fn decode(b: &[u8]) -> Document {
    Document::from_reader(&mut std::io::Cursor::new(b)).unwrap()
}

/// All command (`op: "c"`) oplog entries emitted since `floor`, as decoded docs.
fn cmd_entries(st: &Storage, floor: i64) -> Vec<Document> {
    // Async lane: DDL emits self-drain through the background drainer; wait
    // them out so the read is deterministic (no-op in sync mode).
    st.flush_oplog();
    st.read_oplog(floor + 1, 1000)
        .unwrap()
        .into_iter()
        .map(|(_seq, blob)| decode(&blob))
        .filter(|e| e.get_str("op").ok() == Some("c"))
        .collect()
}

#[test]
fn create_collection_idempotent() {
    with_db(|st| {
        assert!(st.create_collection("app", "c").unwrap());
        assert!(st.collection_exists("app", "c").unwrap());
        // Second create is a no-op.
        assert!(!st.create_collection("app", "c").unwrap());
    });
}

#[test]
fn create_collection_emits_create_oplog() {
    with_db(|st| {
        let floor = st.oplog_tail_seq();
        st.create_collection("app", "c").unwrap();
        let cmds = cmd_entries(st, floor);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].get_str("ns").unwrap(), "app.$cmd");
        let o = cmds[0].get_document("o").unwrap();
        assert_eq!(o.get_str("create").unwrap(), "c");
        assert_eq!(
            o.get_document("idIndex").unwrap().get_str("name").unwrap(),
            "_id_"
        );
        assert!(matches!(cmds[0].get("ui"), Some(Bson::Binary(_))));
    });
}

#[test]
fn drop_collection_removes_data_and_indexes() {
    with_db(|st| {
        st.create_index("app", "c", "x_1", &doc! {"x": 1}, &doc! {})
            .unwrap();
        st.insert_one("app", "c", &enc(&doc! {"_id": 1, "x": 5}))
            .unwrap();
        assert!(st.drop_collection("app", "c").unwrap());
        assert!(!st.collection_exists("app", "c").unwrap());
        // Data, index registry, and index entries are all gone.
        assert_eq!(st.scan_collection("app", "c").unwrap().len(), 0);
        assert_eq!(st.list_indexes("app", "c").unwrap().len(), 0);
        assert_eq!(st.index_entries("app", "c", "x_1").unwrap().len(), 0);
        // Dropping a missing collection returns false.
        assert!(!st.drop_collection("app", "c").unwrap());
    });
}

#[test]
fn drop_collection_emits_drop_oplog() {
    with_db(|st| {
        st.insert_one("app", "c", &enc(&doc! {"_id": 1})).unwrap();
        let floor = st.oplog_tail_seq();
        st.drop_collection("app", "c").unwrap();
        let cmds = cmd_entries(st, floor);
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0].get_document("o").unwrap().get_str("drop").unwrap(),
            "c"
        );
    });
}

#[test]
fn drop_database_removes_all_collections() {
    with_db(|st| {
        st.insert_one("app", "a", &enc(&doc! {"_id": 1})).unwrap();
        st.insert_one("app", "b", &enc(&doc! {"_id": 1})).unwrap();
        st.insert_one("other", "c", &enc(&doc! {"_id": 1})).unwrap();
        let floor = st.oplog_tail_seq();
        st.drop_database("app").unwrap();
        assert_eq!(st.list_collections("app").unwrap().len(), 0);
        // The other database is untouched.
        assert_eq!(st.scan_collection("other", "c").unwrap().len(), 1);
        // One `drop` per collection + a final `dropDatabase`.
        let cmds = cmd_entries(st, floor);
        let drops = cmds
            .iter()
            .filter(|e| e.get_document("o").unwrap().contains_key("drop"))
            .count();
        assert_eq!(drops, 2);
        assert!(cmds
            .iter()
            .any(|e| e.get_document("o").unwrap().contains_key("dropDatabase")));
    });
}

#[test]
fn rename_collection_moves_data_and_indexes() {
    with_db(|st| {
        st.create_index("app", "src", "x_1", &doc! {"x": 1}, &doc! {})
            .unwrap();
        st.insert_one("app", "src", &enc(&doc! {"_id": 1, "x": 7}))
            .unwrap();
        st.insert_one("app", "src", &enc(&doc! {"_id": 2, "x": 8}))
            .unwrap();
        let (ok, msg) = st
            .rename_collection("app", "src", "app", "dst", false)
            .unwrap();
        assert!(ok);
        assert!(msg.is_none());
        // Source is gone; destination has the data and a working index.
        assert!(!st.collection_exists("app", "src").unwrap());
        assert_eq!(st.scan_collection("app", "dst").unwrap().len(), 2);
        assert_eq!(
            st.find_matching("app", "dst", &doc! {"x": 7})
                .unwrap()
                .len(),
            1
        );
    });
}

#[test]
fn rename_missing_source_fails() {
    with_db(|st| {
        let (ok, msg) = st
            .rename_collection("app", "nope", "app", "dst", false)
            .unwrap();
        assert!(!ok);
        assert!(msg.unwrap().contains("source namespace does not exist"));
    });
}

#[test]
fn rename_target_exists_requires_drop_target() {
    with_db(|st| {
        st.insert_one("app", "src", &enc(&doc! {"_id": 1, "v": "src"}))
            .unwrap();
        st.insert_one("app", "dst", &enc(&doc! {"_id": 9, "v": "dst"}))
            .unwrap();
        // Without drop_target: refused.
        let (ok, msg) = st
            .rename_collection("app", "src", "app", "dst", false)
            .unwrap();
        assert!(!ok);
        assert!(msg.unwrap().contains("target namespace exists"));
        // With drop_target: the old dst is replaced by src's data.
        let (ok, _) = st
            .rename_collection("app", "src", "app", "dst", true)
            .unwrap();
        assert!(ok);
        let docs = st.scan_collection("app", "dst").unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(decode(&docs[0]).get_str("v").unwrap(), "src");
    });
}

#[test]
fn rename_same_namespace_is_noop() {
    with_db(|st| {
        st.insert_one("app", "c", &enc(&doc! {"_id": 1})).unwrap();
        let (ok, msg) = st.rename_collection("app", "c", "app", "c", false).unwrap();
        assert!(ok);
        assert!(msg.is_none());
        assert_eq!(st.scan_collection("app", "c").unwrap().len(), 1);
    });
}

#[test]
fn list_databases_includes_local_with_oplog() {
    with_db(|st| {
        st.insert_one("alpha", "c", &enc(&doc! {"_id": 1})).unwrap();
        st.insert_one("beta", "c", &enc(&doc! {"_id": 1})).unwrap();
        let dbs = st.list_databases().unwrap();
        assert!(dbs.contains(&"alpha".to_string()));
        assert!(dbs.contains(&"beta".to_string()));
        // Oplog is on by default — mongod always exposes `local`.
        assert!(dbs.contains(&"local".to_string()));
        // Sorted.
        let mut sorted = dbs.clone();
        sorted.sort();
        assert_eq!(dbs, sorted);
    });
}

/// A renamed collection's secondary indexes must still find every document
/// THROUGH THE INDEX. Regression guard for RecordId step 2: rename re-mints
/// every doc's RecordId in the destination, and index entries carry the
/// RecordId — so copying the source's entry rows verbatim (as pre-step-2 code
/// did) would leave every entry pointing at a RecordId that does not exist in
/// the destination, and an indexed query would silently return nothing while a
/// collection scan still saw the docs. `rename_collection` must REBUILD the
/// entries against the new RecordIds.
///
/// The check forces an IXSCAN (hint) and compares it against a collection scan:
/// a broken rename passes the scan and fails the index, so comparing the two is
/// what catches it (comparing an index to itself would not).
#[test]
fn rename_keeps_secondary_index_reachable_through_the_index() {
    use secantus_storage::{ExplainPlan, Hint};
    with_db(|st| {
        let n = 60;
        let docs: Vec<Vec<u8>> = (0..n).map(|k| enc(&doc! {"_id": k, "x": k % 6})).collect();
        st.insert("app", "src", docs, false).unwrap();
        st.create_index("app", "src", "x_1", &doc! {"x": 1}, &Document::new())
            .unwrap();

        let (renamed, _) = st
            .rename_collection("app", "src", "app", "dst", false)
            .unwrap();
        assert!(renamed);

        // The index must have moved with the collection and be an IXSCAN target.
        assert!(
            st.list_indexes("app", "dst")
                .unwrap()
                .iter()
                .any(|ix| ix.get_str("name").unwrap_or("") == "x_1"),
            "x_1 index did not survive the rename"
        );
        match st.explain_plan("app", "dst", &doc! {"x": 3}).unwrap() {
            ExplainPlan::IxScan { index_name, .. } => assert_eq!(index_name, "x_1"),
            other => panic!("expected IXSCAN on the renamed index, got {other:?}"),
        }

        // For every bucket: the IXSCAN result must equal the collection scan.
        let hint = Hint::Name("x_1".to_string());
        for bucket in 0..6 {
            let via_index: Vec<i32> = st
                .find_matching_with(
                    "app",
                    "dst",
                    &doc! {"x": bucket},
                    None,
                    Some(&hint),
                    None,
                    &secantus_core::vars::Vars::new(),
                )
                .unwrap()
                .iter()
                .map(|b| decode(b).get_i32("_id").unwrap())
                .collect();
            let via_scan: Vec<i32> = st
                .find_matching("app", "dst", &Document::new())
                .unwrap()
                .iter()
                .map(|b| decode(b))
                .filter(|d| d.get_i32("x").unwrap() == bucket)
                .map(|d| d.get_i32("_id").unwrap())
                .collect();
            let (mut a, mut b) = (via_index.clone(), via_scan.clone());
            a.sort_unstable();
            b.sort_unstable();
            assert_eq!(a, b, "bucket {bucket}: index != scan after rename");
            assert_eq!(a.len(), 10, "bucket {bucket}: expected 10 docs");
        }
        // The source is gone.
        assert!(!st.collection_exists("app", "src").unwrap());
    });
}

/// The stable checkpoint's position is WiredTiger's own recovery timestamp, the
/// stable timestamp the checkpoint stored with itself: a store that is opened
/// again reads it back from WiredTiger, with no row of ours to keep in step
/// with the checkpoint. (The crash/replay path itself is exercised by the
/// hard-kill harnesses.)
#[test]
fn the_stable_checkpoint_position_is_the_recovery_timestamp() {
    let home = temp_home();
    let options = secantus_storage::StorageOptions {
        data_nonlogged: Some(true),
        oplog_nonlogged: Some(false),
        ..secantus_storage::StorageOptions::default()
    };
    let anchored;
    {
        let st = Storage::open_with_options(home.to_str().unwrap(), &options).unwrap();
        // A replica-set member's clean close keeps its stable checkpoint; a
        // standalone's does not (RM-797, the tests below).
        st.insert(
            "local",
            "system.replset",
            vec![enc(&bson::doc! {"_id": "rs0"})],
            true,
        )
        .unwrap();
        st.insert_one("app", "c", &enc(&bson::doc! {"_id": 1}))
            .unwrap();
        st.stable_checkpoint().unwrap();
        anchored = st.stable_checkpoint_seq();
        assert!(anchored >= st.oplog_tail_seq(), "{anchored}");
        st.insert_one("app", "c", &enc(&bson::doc! {"_id": 2}))
            .unwrap();
        assert!(st.oplog_tail_seq() > anchored);
    }
    {
        // The close took one more, past the second insert.
        let st = Storage::open_with_options(home.to_str().unwrap(), &options).unwrap();
        assert_eq!(
            st.stable_checkpoint_seq(),
            st.open_record().recovery_timestamp as i64
        );
        assert!(st.stable_checkpoint_seq() >= st.oplog_tail_seq());
    } // close BEFORE deleting the home — a live connection's close checkpoint
      // over a removed directory is a guaranteed WT panic.
    let _ = std::fs::remove_dir_all(&home);
}

/// RM-797: a standalone's clean close (a store with no replica-set
/// configuration) takes its checkpoint of every update and records no stable
/// timestamp, as mongod's standalone shutdown does, so a store opened by
/// mongod finds no stable timestamp ahead of its own first write (its
/// `replSetInitiate` commits at the wall clock's second, which a stable
/// timestamp at the newest oplog entry can be ahead of). The data and the
/// oplog survive, and are not replayed from the oplog's first entry.
#[test]
fn a_standalone_close_records_no_stable_timestamp() {
    let home = temp_home();
    let options = secantus_storage::StorageOptions {
        data_nonlogged: Some(true),
        oplog_nonlogged: Some(false),
        ..secantus_storage::StorageOptions::default()
    };
    let tail;
    {
        let st = Storage::open_with_options(home.to_str().unwrap(), &options).unwrap();
        for i in 0..5 {
            st.insert_one("app", "c", &enc(&bson::doc! {"_id": i}))
                .unwrap();
        }
        st.delete_by_id("app", "c", &Bson::Int32(0)).unwrap();
        tail = st.oplog_tail_seq();
    }
    for _ in 0..2 {
        let st = Storage::open_with_options(home.to_str().unwrap(), &options).unwrap();
        assert_eq!(st.open_record().recovery_timestamp, 0);
        assert_eq!(st.stable_checkpoint_seq(), tail, "replayed from the marker");
        assert_eq!(
            st.collection_count_at_most("app", "c", 100).unwrap(),
            Some(4)
        );
        assert_eq!(st.oplog_tail_seq(), tail);
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// RM-805: a standalone's periodic (stable) checkpoint records where a crash
/// replays from and no stable timestamp, so a hand-off to mongod finds none
/// ahead of its first write. Only a replica-set member's checkpoint keeps one.
#[test]
fn a_standalone_checkpoint_anchors_a_replay_position_not_a_stable_timestamp() {
    let options = secantus_storage::StorageOptions {
        data_nonlogged: Some(true),
        oplog_nonlogged: Some(false),
        ..secantus_storage::StorageOptions::default()
    };
    let standalone = temp_home();
    let member = temp_home();
    let st = Storage::open_with_options(standalone.to_str().unwrap(), &options).unwrap();
    let ms = Storage::open_with_options(member.to_str().unwrap(), &options).unwrap();
    ms.insert(
        "local",
        "system.replset",
        vec![enc(&bson::doc! {"_id": "rs0"})],
        true,
    )
    .unwrap();
    for store in [&st, &ms] {
        for i in 0..5 {
            store
                .insert_one("app", "c", &enc(&bson::doc! {"_id": i}))
                .unwrap();
        }
        store.stable_checkpoint().unwrap();
        assert_eq!(store.stable_checkpoint_seq(), store.oplog_tail_seq());
    }
    // The standalone holds no stable timestamp for mongod to find; the
    // member's holds the newest entry's.
    assert_eq!(st.stable_timestamp_hex().unwrap(), "0");
    assert_ne!(ms.stable_timestamp_hex().unwrap(), "0");
    drop((st, ms));
    let _ = std::fs::remove_dir_all(&standalone);
    let _ = std::fs::remove_dir_all(&member);
}

/// RM-808: the mode a store is opened in sets its tables' logging as mongod's
/// `setTableLogging` does: a member's unlogged (and timestamped), a
/// standalone's logged, whichever mode the store was made in. Nothing is lost
/// in either direction.
#[test]
fn the_tables_follow_the_mode_the_store_is_opened_in() {
    let home = temp_home();
    let options = |member: bool| secantus_storage::StorageOptions {
        replica_set: Some(member),
        oplog_nonlogged: Some(false),
        ..secantus_storage::StorageOptions::default()
    };
    let mut expect = 0;
    for member in [true, false, false, true, false, true] {
        let st = Storage::open_with_options(home.to_str().unwrap(), &options(member)).unwrap();
        assert_eq!(
            st.is_timestamped(),
            member,
            "the tables are unlogged only for a member"
        );
        assert_eq!(
            st.collection_count_at_most("app", "c", 1000).unwrap(),
            Some(expect)
        );
        for _ in 0..5 {
            st.insert_one("app", "c", &enc(&bson::doc! {"_id": expect as i32}))
                .unwrap();
            expect += 1;
        }
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// RM-797: a replica-set member's clean close keeps its stable checkpoint:
/// mongod opens the store as that set's member and resumes its clock from
/// the oplog.
#[test]
fn a_replica_set_members_close_keeps_its_stable_timestamp() {
    let home = temp_home();
    let options = secantus_storage::StorageOptions {
        data_nonlogged: Some(true),
        oplog_nonlogged: Some(false),
        ..secantus_storage::StorageOptions::default()
    };
    {
        let st = Storage::open_with_options(home.to_str().unwrap(), &options).unwrap();
        st.insert(
            "local",
            "system.replset",
            vec![enc(&bson::doc! {"_id": "rs0"})],
            true,
        )
        .unwrap();
        st.insert_one("app", "c", &enc(&bson::doc! {"_id": 1}))
            .unwrap();
    }
    {
        let st = Storage::open_with_options(home.to_str().unwrap(), &options).unwrap();
        assert_ne!(st.open_record().recovery_timestamp, 0);
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// RM-110: a `collMod` of `cappedSize` / `cappedMax` is recorded as the
/// command named it, and a replay of that entry sets `size` / `max`.
#[test]
fn capped_coll_mod_replays_from_the_names_it_records() {
    with_db(|src| {
        src.create_collection_with_options(
            "d",
            "c",
            &doc! { "capped": true, "size": 4096_i32, "max": 10_i32 },
        )
        .unwrap();
        src.flush_oplog();
        let floor = src
            .read_oplog(0, 100_000)
            .unwrap()
            .last()
            .map_or(0, |(s, _)| *s);
        src.coll_mod_recording(
            "d",
            "c",
            &doc! { "size": 8192_i32, "max": 2147483647_i32 },
            &doc! { "cappedSize": 8192_i64, "cappedMax": 0_i64 },
        )
        .unwrap();
        let entry = cmd_entries(src, floor)
            .into_iter()
            .find(|e| e.get_document("o").is_ok_and(|o| o.contains_key("collMod")))
            .unwrap();
        let o = entry.get_document("o").unwrap();
        assert_eq!(
            o.keys().collect::<Vec<_>>(),
            ["collMod", "cappedSize", "cappedMax"]
        );
        with_db(|dst| {
            dst.create_collection_with_options(
                "d",
                "c",
                &doc! { "capped": true, "size": 4096_i32, "max": 10_i32 },
            )
            .unwrap();
            secantus_storage::replay::apply_entry(dst, &entry).unwrap();
            let opts = dst.get_collection_options("d", "c").unwrap();
            assert_eq!(opts.get("size"), Some(&Bson::Int32(8192)));
            assert_eq!(opts.get("max"), Some(&Bson::Int32(2147483647)));
        });
    });
}

/// RM-740: a time-series collection's create is logged as mongod 8.2.11
/// logs it -- the buckets' `create` (with the collection's `timeseries`),
/// the buckets' `createIndexes`, then `system.views`' own `create` and the
/// view document's insert, nothing naming the collection -- and a replay of
/// those entries rebuilds the collection, its index and its view document.
#[test]
fn a_time_series_create_replays_from_mongods_entries() {
    with_db(|src| {
        let ts = doc! {"timeseries": {"timeField": "t", "metaField": "m",
        "granularity": "seconds", "bucketMaxSpanSeconds": 3600_i32}};
        src.create_collection_with_options("d", "ts", &ts).unwrap();
        src.create_collection_with_options(
            "d",
            "system.buckets.ts",
            &doc! {"clusteredIndex": true},
        )
        .unwrap();
        let key = doc! {"m": 1_i32, "t": 1_i32};
        src.create_index("d", "ts", "m_1_t_1", &key, &doc! {})
            .unwrap();
        let on_buckets = doc! {"meta": 1_i32, "control.min.t": 1_i32, "control.max.t": 1_i32};
        src.create_index("d", "system.buckets.ts", "m_1_t_1", &on_buckets, &doc! {})
            .unwrap();
        src.finish_time_series_create("d", "ts").unwrap();
        src.flush_oplog();
        let entries: Vec<Document> = src
            .read_oplog(0, 100_000)
            .unwrap()
            .into_iter()
            .map(|(_, b)| decode(&b))
            .filter(|e| e.get_str("ns").is_ok_and(|ns| ns.starts_with("d.")))
            .collect();
        let shape: Vec<(String, String)> = entries
            .iter()
            .map(|e| {
                let o = e.get_document("o").unwrap();
                let op = e.get_str("op").unwrap();
                match op {
                    "c" => {
                        let (k, v) = o.iter().next().unwrap();
                        (k.clone(), v.as_str().unwrap_or("").to_string())
                    }
                    _ => (op.to_string(), e.get_str("ns").unwrap().to_string()),
                }
            })
            .collect();
        let s = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            shape,
            [
                s("create", "system.buckets.ts"),
                s("createIndexes", "system.buckets.ts"),
                s("create", "system.views"),
                s("i", "d.system.views"),
            ]
        );
        with_db(|dst| {
            // As `replay` reads them: mongod's flat `createIndexes` as
            // the engine's.
            for e in &entries {
                for op in secantus_storage::oplog_entry::unwind(e) {
                    secantus_storage::replay::apply_entry(dst, &op).unwrap();
                }
            }
            let own = dst.get_collection_options("d", "ts").unwrap();
            assert_eq!(own.get("timeseries"), ts.get("timeseries"));
            let buckets = dst
                .get_collection_options("d", "system.buckets.ts")
                .unwrap();
            assert!(!buckets.contains_key("timeseries"), "{buckets:?}");
            let names = |coll: &str| -> Vec<(String, Document)> {
                dst.list_indexes("d", coll)
                    .unwrap()
                    .iter()
                    .map(|ix| {
                        (
                            ix.get_str("name").unwrap().to_string(),
                            ix.get_document("key").unwrap().clone(),
                        )
                    })
                    .collect()
            };
            assert!(names("ts").contains(&("m_1_t_1".to_string(), key.clone())));
            assert!(
                names("system.buckets.ts").contains(&("m_1_t_1".to_string(), on_buckets.clone()))
            );
            let views = dst.find_matching("d", "system.views", &doc! {}).unwrap();
            assert_eq!(views.len(), 1);
            assert_eq!(decode(&views[0]).get_str("_id").unwrap(), "d.ts");
            // The view document is not a plain view's: it adds nothing to
            // the collection's own options.
            assert!(!own.contains_key("viewOn"), "{own:?}");
        });
    });
}

/// RM-740: a time-series collection's `collMod` is logged on its buckets
/// as the command gave it (a changed span after the view document's
/// replacement), its drop as the view document's delete and the buckets'
/// drop, as on mongod 8.2.11; each prefix of those entries replays to the
/// collection as it then was.
#[test]
fn a_time_series_collmod_and_drop_replay_from_mongods_entries() {
    with_db(|src| {
        let ts = doc! {"timeseries": {"timeField": "t", "metaField": "m",
        "granularity": "seconds", "bucketMaxSpanSeconds": 3600_i32}};
        let minutes = doc! {"timeField": "t", "metaField": "m",
        "granularity": "minutes", "bucketMaxSpanSeconds": 86400_i32};
        let buckets = "system.buckets.ts";
        src.create_collection_with_options("d", "ts", &ts).unwrap();
        src.create_collection_with_options("d", buckets, &doc! {"clusteredIndex": true})
            .unwrap();
        src.create_index("d", "ts", "m_1", &doc! {"m": 1_i32}, &doc! {})
            .unwrap();
        src.create_index("d", buckets, "m_1", &doc! {"meta": 1_i32}, &doc! {})
            .unwrap();
        src.finish_time_series_create("d", "ts").unwrap();
        src.coll_mod("d", "ts", &doc! {"expireAfterSeconds": 100_i64})
            .unwrap();
        src.coll_mod_recording(
            "d",
            "ts",
            &doc! {"expireAfterSeconds": bson::Bson::Null},
            &doc! {"expireAfterSeconds": "off"},
        )
        .unwrap();
        src.coll_mod_recording(
            "d",
            "ts",
            &doc! {"timeseries": minutes.clone()},
            &doc! {"timeseries": {"granularity": "minutes"}},
        )
        .unwrap();
        src.coll_mod_recording(
            "d",
            "ts",
            &doc! {},
            &doc! {"index": {"name": "m_1", "hidden": true},
            "indexOptions_old": {"hidden": false}},
        )
        .unwrap();
        assert!(src.drop_collection("d", "ts").unwrap());
        assert!(src.list_collections("d").unwrap() == ["system.views"]);
        src.flush_oplog();
        let entries: Vec<Document> = src
            .read_oplog(0, 100_000)
            .unwrap()
            .into_iter()
            .map(|(_, b)| decode(&b))
            .filter(|e| e.get_str("ns").is_ok_and(|ns| ns.starts_with("d.")))
            .collect();
        let tail: Vec<(&str, &str)> = entries[4..]
            .iter()
            .map(|e| match e.get_str("op").unwrap() {
                "c" => {
                    let (k, v) = e.get_document("o").unwrap().iter().next().unwrap();
                    (k.as_str(), v.as_str().unwrap())
                }
                op => (op, e.get_str("ns").unwrap()),
            })
            .collect();
        assert_eq!(
            tail,
            [
                ("collMod", buckets),
                ("collMod", buckets),
                ("u", "d.system.views"),
                ("collMod", buckets),
                ("collMod", buckets),
                ("d", "d.system.views"),
                ("drop", buckets),
            ]
        );
        with_db(|dst| {
            let apply = |range: std::ops::Range<usize>| {
                for e in &entries[range] {
                    for op in secantus_storage::oplog_entry::unwind(e) {
                        secantus_storage::replay::apply_entry(dst, &op).unwrap();
                    }
                }
            };
            let own = || dst.get_collection_options("d", "ts").unwrap();
            apply(0..5);
            assert_eq!(own().get_i64("expireAfterSeconds"), Ok(100));
            apply(5..6);
            assert_eq!(own().get("expireAfterSeconds"), Some(&bson::Bson::Null));
            apply(6..8);
            assert_eq!(own().get_document("timeseries"), Ok(&minutes));
            assert!(!own().contains_key("viewOn"));
            apply(8..9);
            for coll in ["ts", buckets] {
                let ixs = dst.list_indexes("d", coll).unwrap();
                let ix = ixs.iter().find(|i| i.get_str("name") == Ok("m_1")).unwrap();
                assert_eq!(ix.get_bool("hidden"), Ok(true), "{coll}");
            }
            let views = dst.find_matching("d", "system.views", &doc! {}).unwrap();
            let unpack = decode(&views[0]);
            assert!(format!("{unpack:?}").contains("86400"), "{unpack:?}");
            apply(9..11);
            assert_eq!(dst.list_collections("d").unwrap(), ["system.views"]);
            assert!(dst
                .find_matching("d", "system.views", &doc! {})
                .unwrap()
                .is_empty());
        });
    });
}
