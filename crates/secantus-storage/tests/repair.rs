//! `secantusd-mdb --repair` (RM-192): every table verified and a damaged one
//! salvaged, then the indexes of the collections it touched rebuilt from
//! their documents, as mongod's `--repair` does.

use bson::{doc, spec::BinarySubtype, Binary, Bson, Document};
use secantus_storage::repair::repair;
use secantus_storage::search_index::NewSearchIndex;
use secantus_storage::vars::Vars;

use secantus_storage::vector_index::{VectorIndex, VECTOR_OPT};
use secantus_storage::{Storage, StorageOptions, TextAsk};
use secantus_vector::hnsw::Metric;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_home() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("secantus-repair-{}-{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn options(server_like: bool) -> StorageOptions {
    StorageOptions {
        wt_config: Some(secantus_storage::wt_config("256M", 1000, false, "10MB")),
        data_nonlogged: Some(server_like),
        // Unlogged data is recovered from a logged oplog: a non-logged one is
        // refused there (RM-731), whatever the async CI lane's env asks.
        oplog_nonlogged: server_like.then_some(false),
        durable: Some(true),
        ..Default::default()
    }
}

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn document(i: i64) -> Document {
    doc! {
        "_id": i,
        "k": i % 97,
        "p": Bson::Binary(Binary { subtype: BinarySubtype::Generic, bytes: noise(i as u64, 1000) }),
    }
}

/// A store with `app.c` (5,000 documents, an index on `k`), closed.
fn seeded(home: &Path, server_like: bool) {
    let st = Storage::open_with_options(home.to_str().unwrap(), &options(server_like)).unwrap();
    st.create_index("app", "c", "k_1", &doc! {"k": 1}, &doc! {})
        .unwrap();
    for start in (0..5_000).step_by(500) {
        let docs: Vec<Vec<u8>> = (start..start + 500)
            .map(|i| bson::to_vec(&document(i)).unwrap())
            .collect();
        st.insert("app", "c", docs, true).unwrap();
    }
    st.close().unwrap();
}

/// Overwrite 16 KB stripes of a table's file until WiredTiger's `verify`
/// (the check `repair` runs) sees the damage. One stripe at a fixed offset
/// is not enough: where it lands may be free space after a checkpoint,
/// which `verify` rightly never reads, and the file's layout differs
/// between platforms (a Linux CI run found nothing to salvage where macOS
/// always did).
fn damage(home: &Path, table: &str) {
    let path = home.join(format!("{}.wt", table.trim_start_matches("table:")));
    let len = std::fs::metadata(&path).unwrap().len();
    assert!(len > 64 * 1024, "{table} is only {len} bytes");
    const STRIPE: u64 = 16 * 1024;
    for (num, den) in [(1, 2), (1, 3), (2, 3), (1, 4), (3, 4), (1, 5), (4, 5)] {
        let at = (len * num / den) / 4096 * 4096;
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(at)).unwrap();
        f.write_all(&[0xde; STRIPE as usize]).unwrap();
        f.sync_all().unwrap();
        drop(f);
        if !verifies(home, table) {
            return;
        }
    }
    panic!("WiredTiger's verify passed {table} after seven damaged stripes");
}

/// Whether `table` passes WiredTiger's `verify` on a bare connection.
fn verifies(home: &Path, table: &str) -> bool {
    let config = options(false).wt_config.unwrap();
    let conn = secantus_wt::Connection::open(home.to_str().unwrap(), &config).unwrap();
    let session = conn.open_session().unwrap();
    let ok = session.verify(table, None).is_ok();
    drop(session);
    drop(conn);
    ok
}

/// The WiredTiger table holding `db.coll`'s documents (its own, named by
/// its ident), read by opening the store and closing it again.
fn table_of(home: &Path, db: &str, coll: &str, server_like: bool) -> String {
    let st = Storage::open_with_options(home.to_str().unwrap(), &options(server_like)).unwrap();
    let table = st.collection_table_name(db, coll).unwrap().unwrap();
    st.close().unwrap();
    table
}

/// The collection's indexes agree with its documents; answers how many
/// documents it has.
fn consistent(st: &Storage, db: &str, coll: &str) -> i64 {
    let check = st.check_collection(db, coll).unwrap();
    assert_eq!(check.get_i64("undecodable").unwrap(), 0, "{check:?}");
    for ix in check.get_array("indexes").unwrap() {
        let ix = ix.as_document().unwrap();
        assert_eq!(ix.get_i64("missing").unwrap_or(0), 0, "{check:?}");
        assert_eq!(ix.get_i64("extra").unwrap_or(0), 0, "{check:?}");
    }
    check.get_i64("records").unwrap()
}

#[test]
fn repair_of_a_healthy_store_changes_nothing() {
    let home = temp_home();
    seeded(&home, false);
    let mut lines = Vec::new();
    let report = repair(home.to_str().unwrap(), &options(false), &mut |l| {
        lines.push(l.to_string())
    })
    .unwrap();
    assert!(report.salvaged.is_empty(), "{report:?}");
    assert!(report.rebuilt.is_empty(), "{report:?}");
    assert!(report
        .verified
        .contains(&table_of(&home, "app", "c", false)));
    assert!(
        lines.iter().any(|l| l == "Repairing collection app.c"),
        "{lines:?}"
    );
    assert!(lines
        .iter()
        .any(|l| l == "Validate did not make any repairs: app.c"));
    let st = Storage::open_with_options(home.to_str().unwrap(), &options(false)).unwrap();
    assert_eq!(consistent(&st, "app", "c"), 5_000);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

fn salvages_a_damaged_collection_table(server_like: bool) {
    let home = temp_home();
    seeded(&home, server_like);
    let table = table_of(&home, "app", "c", server_like);
    damage(&home, &table);
    let mut lines = Vec::new();
    let report = repair(home.to_str().unwrap(), &options(server_like), &mut |l| {
        lines.push(l.to_string())
    })
    .unwrap();
    assert_eq!(report.salvaged, vec![table.clone()], "{lines:?}");
    assert_eq!(report.rebuilt, vec!["app.c".to_string()]);
    assert!(lines
        .iter()
        .any(|l| l.starts_with("Verify failed") && l.ends_with(&table)));

    let st = Storage::open_with_options(home.to_str().unwrap(), &options(server_like)).unwrap();
    let kept = consistent(&st, "app", "c");
    assert!(kept > 4_000 && kept < 5_000, "kept {kept}");
    // Every document that survived reads back whole, by `_id` and by `k`.
    let mut by_id = 0;
    for i in 0..5_000i64 {
        if let Some(blob) = st.find_by_id("app", "c", &Bson::Int64(i)).unwrap() {
            assert_eq!(blob, bson::to_vec(&document(i)).unwrap());
            by_id += 1;
        }
    }
    assert_eq!(by_id, kept);
    // The repaired store takes writes again.
    st.insert(
        "app",
        "c",
        vec![bson::to_vec(&document(9_999)).unwrap()],
        true,
    )
    .unwrap();
    assert_eq!(consistent(&st, "app", "c"), kept + 1);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn repair_salvages_a_damaged_collection_table_and_rebuilds_its_indexes() {
    salvages_a_damaged_collection_table(false);
}

#[test]
fn repair_salvages_a_store_opened_as_the_server_opens_it() {
    salvages_a_damaged_collection_table(true);
}

#[test]
fn repair_rebuilds_the_indexes_from_a_damaged_index_table() {
    let home = temp_home();
    seeded(&home, false);
    // An index with big keys, in a table of its own (`index-<UUID>`) large
    // enough to damage.
    let table = {
        let st = Storage::open_with_options(home.to_str().unwrap(), &options(false)).unwrap();
        st.create_index("app", "c", "p_1", &doc! {"p": 1}, &doc! {})
            .unwrap();
        let table = st.index_table_name("app", "c", "p_1").unwrap().unwrap();
        st.close().unwrap();
        table
    };
    assert!(table.starts_with("table:index-"), "{table}");
    damage(&home, &table);
    let report = repair(home.to_str().unwrap(), &options(false), &mut |_| {}).unwrap();
    assert_eq!(report.salvaged, vec![table.clone()]);
    assert_eq!(report.rebuilt, vec!["app.c".to_string()]);
    let st = Storage::open_with_options(home.to_str().unwrap(), &options(false)).unwrap();
    // No document was in the damaged table: all of them are there, and the
    // index has every entry again, in a table made anew.
    assert_eq!(consistent(&st, "app", "c"), 5_000);
    assert_eq!(st.index_entries("app", "c", "k_1").unwrap().len(), 5_000);
    assert_eq!(st.index_entries("app", "c", "p_1").unwrap().len(), 5_000);
    assert_ne!(
        st.index_table_name("app", "c", "p_1").unwrap().unwrap(),
        table
    );
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn repair_of_a_missing_directory_is_an_error() {
    let home = temp_home().join("absent");
    let err = repair(home.to_str().unwrap(), &options(false), &mut |_| {}).unwrap_err();
    assert!(format!("{err}").contains("not found"), "{err}");
}

/// A document a salvage brought back beside the one that replaced it (same
/// `_id`, a later RecordId) is moved to `local.lost_and_found.<uuid>`, as
/// mongod's repair moves a record whose keys conflict
/// (`moveRecordToLostAndFound`, RM-318); the earlier one stays.
#[test]
fn repair_moves_a_resurrected_duplicate_to_lost_and_found() {
    let home = temp_home();
    seeded(&home, false);
    let table = table_of(&home, "app", "c", false);
    let uuid = {
        let st = Storage::open_with_options(home.to_str().unwrap(), &options(false)).unwrap();
        let u = st.collection_uuid("app", "c").unwrap();
        st.close().unwrap();
        u
    };
    {
        let config = options(false).wt_config.unwrap();
        let conn = secantus_wt::Connection::open(home.to_str().unwrap(), &config).unwrap();
        let session = conn.open_session().unwrap();
        let cur = session.open_cursor(&table, None).unwrap();
        cur.set_key_q(1_000_000);
        let back = doc! {"_id": 3_i64, "k": 3_i64, "resurrected": true};
        cur.set_value_u(&bson::to_vec(&back).unwrap());
        cur.insert().unwrap();
        drop(cur);
        drop(session);
        drop(conn);
    }
    let mut lines = Vec::new();
    let report = repair(home.to_str().unwrap(), &options(false), &mut |l| {
        lines.push(l.to_string())
    })
    .unwrap();
    let hex: String = uuid.iter().map(|b| format!("{b:02x}")).collect();
    let lost = format!(
        "lost_and_found.{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    );
    assert_eq!(report.duplicate_ids, 1, "{lines:?}");
    assert_eq!(report.lost_and_found, vec![format!("local.{lost}")]);
    assert_eq!(report.rebuilt, vec!["app.c".to_string()], "{lines:?}");

    let st = Storage::open_with_options(home.to_str().unwrap(), &options(false)).unwrap();
    assert_eq!(consistent(&st, "app", "c"), 5_000);
    let kept = st.find_matching("app", "c", &doc! {"_id": 3_i64}).unwrap();
    assert_eq!(kept.len(), 1);
    let kept: Document = bson::from_slice(&kept[0]).unwrap();
    assert_eq!(kept, document(3));
    let moved = st.find_matching("local", &lost, &doc! {}).unwrap();
    assert_eq!(moved.len(), 1);
    let moved: Document = bson::from_slice(&moved[0]).unwrap();
    assert_eq!(moved, doc! {"_id": 3_i64, "k": 3_i64, "resurrected": true});
    assert_eq!(consistent(&st, "local", &lost), 1);
    // The moved document is in no index of its collection any more.
    let by_k = st.find_matching("app", "c", &doc! {"k": 3_i64}).unwrap();
    assert!(by_k.iter().all(|b| {
        !bson::from_slice::<Document>(b)
            .unwrap()
            .contains_key("resurrected")
    }));
    st.close().unwrap();
    // The connection closes as the store drops: before its files go.
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

/// A vector index, a search index's graph and a text index over the
/// documents of a damaged table hold those that survive, and every one after
/// a `reIndex`; a sound store's are left as they are.
#[test]
fn vector_and_text_indexes_are_right_after_a_repair() {
    const N: i64 = 3_000;
    let home = temp_home();
    let vector = |i: i64| -> Vec<u8> {
        let of = |b: u8| (f32::from(b) / 256.0).to_le_bytes();
        noise(i as u64 + 1, 8).into_iter().flat_map(of).collect()
    };
    let document = |i: i64| {
        let mut held = vec![0x27, 0];
        held.extend(vector(i));
        doc! {
            "_id": i,
            "v": Bson::Binary(Binary { subtype: BinarySubtype::Vector, bytes: held }),
            "t": format!("word{} common", i % 10),
            "p": Bson::Binary(Binary {
                subtype: BinarySubtype::Generic,
                bytes: noise(i as u64, 1000),
            }),
        }
    };
    let graph = |search| VectorIndex {
        field: "v".into(),
        search,
        metric: Metric::L2,
        dimensions: 8,
        m: 8,
        ef_construction: 64,
    };
    let open = || Storage::open_with_options(home.to_str().unwrap(), &options(false)).unwrap();
    let searched = |st: &Storage| {
        let all = st.search_indexes("app", "c").unwrap();
        all[0].serving().unwrap().graphs[0].name.clone()
    };
    let right = |st: &Storage| {
        let held = consistent(st, "app", "c");
        st.build_search_graphs(None, &Default::default()).unwrap();
        for name in ["v_ix", &searched(st)] {
            let check = st.check_vector_index("app", "c", name).unwrap();
            assert_eq!((&check.missing[..], &check.faults[..]), (&[][..], &[][..]));
            assert_eq!(check.entries as i64, held, "{name}");
            let (mut found, mut asked) = (0, 0);
            for i in (0..N).step_by(101) {
                if st
                    .find_by_id("app", "c", &Bson::Int64(i))
                    .unwrap()
                    .is_none()
                {
                    continue;
                }
                let mut first = None;
                st.vector_search("app", "c", name, &vector(i), 60, &mut |blob| {
                    let d: Document = bson::from_slice(&blob).unwrap();
                    first = Some(d.get_i64("_id").unwrap());
                    false
                })
                .unwrap();
                asked += 1;
                found += i32::from(first == Some(i));
            }
            assert!(found >= asked - 1, "{name}: {found} of {asked}");
        }
        for (term, share) in [("common", 1), ("word3", 10)] {
            let ask = TextAsk {
                index: "t_text",
                prefix: &[],
                terms: &[term.to_string()],
                filter: &Document::new(),
                vars: &Vars::new(),
                collation: None,
                max: None,
            };
            let found = st.text_rows("app", "c", &ask).unwrap().unwrap().rows.len();
            let exact = st.find_matching("app", "c", &doc! {"t": {"$regex": term}});
            assert_eq!(found, exact.unwrap().len());
            assert!(found as i64 * share > held / 2, "{term}: {found}");
        }
        held
    };
    {
        let st = open();
        st.create_index(
            "app",
            "c",
            "v_ix",
            &doc! {"v": "hnsw"},
            &doc! {
                VECTOR_OPT: graph(false).option(),
            },
        )
        .unwrap();
        let text = doc! {"weights": {"t": 1}, "default_language": "english",
        "language_override": "language", "textIndexVersion": 3};
        st.create_index(
            "app",
            "c",
            "t_text",
            &doc! {"_fts": "text", "_ftsx": 1},
            &text,
        )
        .unwrap();
        for start in (0..N).step_by(500) {
            let docs = (start..start + 500).map(|i| bson::to_vec(&document(i)).unwrap());
            st.insert("app", "c", docs.collect(), true).unwrap();
        }
        let new = NewSearchIndex {
            id: "s".into(),
            name: "s".into(),
            kind: "vectorSearch".into(),
            definition: doc! {"fields": []},
            graphs: vec![graph(true)],
        };
        assert_eq!(st.create_search_indexes("app", "c", &[new]).unwrap(), None);
        assert_eq!(right(&st), N);
        st.close().unwrap();
    }
    let report = repair(home.to_str().unwrap(), &options(false), &mut |_| {}).unwrap();
    assert!(report.rebuilt.is_empty(), "{report:?}");
    damage(&home, &table_of(&home, "app", "c", false));
    let report = repair(home.to_str().unwrap(), &options(false), &mut |_| {}).unwrap();
    assert_eq!(report.rebuilt, ["app.c"]);
    let st = open();
    let kept = right(&st);
    assert!(kept > N / 2 && kept < N, "kept {kept}");
    st.insert("app", "c", vec![bson::to_vec(&document(N)).unwrap()], true)
        .unwrap();
    assert_eq!(right(&st), kept + 1);
    st.rebuild_secondary_indexes("app", "c").unwrap();
    assert_eq!(right(&st), kept + 1);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}
