//! The reads the MongoDB server's streaming cursors resume: a collection
//! scan after a RecordId, documents fetched by RecordId as they are now, and
//! an index walk after an entry -- each seeing writes made since the last
//! call, as mongod's restored executor does.

use bson::{doc, Bson, Document};
use secantus_core::sortkey::{encode_value, split_compound};
use secantus_storage::{IndexPos, IndexRow, RecordId, Storage};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn with_db(body: impl FnOnce(&Storage)) {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let home: PathBuf =
        std::env::temp_dir().join(format!("secantus-stream-{}-{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let st = Storage::open(home.to_str().unwrap()).unwrap();
    body(&st);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

fn id_of(blob: &[u8]) -> i32 {
    Document::from_reader(&mut std::io::Cursor::new(blob))
        .unwrap()
        .get_i32("_id")
        .unwrap()
}

fn insert(st: &Storage, docs: &[Document]) {
    let blobs = docs.iter().map(|d| bson::to_vec(d).unwrap()).collect();
    st.insert("db", "c", blobs, true).unwrap();
}

#[test]
fn a_collection_scan_resumes_after_its_record_id() {
    with_db(|st| {
        insert(st, &(0..5).map(|i| doc! {"_id": i}).collect::<Vec<_>>());
        let first = st.records_after("db", "c", None, 2, false).unwrap();
        assert_eq!(
            first.iter().map(|(_, b)| id_of(b)).collect::<Vec<_>>(),
            [0, 1]
        );
        let last = first[1].0.clone();
        // A document deleted ahead of the position is not read; one inserted
        // after it is.
        st.delete_matching(
            "db",
            "c",
            &doc! {"_id": 3},
            1,
            &secantus_core::vars::Vars::new(),
            None,
        )
        .unwrap();
        insert(st, &[doc! {"_id": 9}]);
        let rest = st.records_after("db", "c", Some(last), 100, false).unwrap();
        assert_eq!(
            rest.iter().map(|(_, b)| id_of(b)).collect::<Vec<_>>(),
            [2, 4, 9]
        );
        assert!(st
            .records_after("db", "nope", None, 10, false)
            .unwrap()
            .is_empty());
    });
}

#[test]
fn a_fetch_reads_each_document_as_it_is_now() {
    with_db(|st| {
        insert(st, &[doc! {"_id": 1, "v": 1}, doc! {"_id": 2, "v": 1}]);
        let rows = st.records_after("db", "c", None, 10, false).unwrap();
        let rids: Vec<RecordId> = rows.iter().map(|(r, _)| r.clone()).collect();
        st.delete_matching(
            "db",
            "c",
            &doc! {"_id": 2},
            1,
            &secantus_core::vars::Vars::new(),
            None,
        )
        .unwrap();
        let got = st.records_by_id("db", "c", &rids).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(id_of(got[0].as_deref().unwrap()), 1);
        assert!(got[1].is_none());
    });
}

#[test]
fn an_index_walk_resumes_after_its_entry() {
    with_db(|st| {
        insert(
            st,
            &(0..6)
                .map(|i| doc! {"_id": i, "x": i % 3, "y": -99 - i})
                .collect::<Vec<_>>(),
        );
        st.create_index("db", "c", "x_1_y_1", &doc! {"x": 1, "y": 1}, &doc! {})
            .unwrap();
        let all = st
            .index_entries_from("db", "c", "x_1_y_1", IndexPos::Edge, None, 100, false)
            .unwrap();
        assert_eq!(all.len(), 6);
        // In key order, and every key's `raw` splits into its two fields'
        // sort-key encodings (decoded from the entry's KeyString).
        let x0 = encode_value(&Bson::Int32(0), None).unwrap();
        for row in &all {
            let parts = split_compound(&row.raw, 2).expect("a compound key");
            assert!(parts[0].len() > 1 && parts[1].len() > 1);
        }
        assert!(all.windows(2).all(|w| w[0].raw <= w[1].raw));
        assert!(all[0].raw.starts_with(&x0));
        // From the third entry on, exclusive of it.
        let rest = st
            .index_entries_from(
                "db",
                "c",
                "x_1_y_1",
                IndexPos::Resume(&all[2].resume),
                Some(all[2].rid.clone()),
                100,
                false,
            )
            .unwrap();
        assert_eq!(rest, all[3..].to_vec());
        // A seek to a key of the first field alone starts at its first entry.
        let from_one = st
            .index_entries_from(
                "db",
                "c",
                "x_1_y_1",
                IndexPos::Values(&[Bson::Int32(1)]),
                None,
                100,
                false,
            )
            .unwrap();
        assert_eq!(from_one, all[2..].to_vec());
        // An entry inserted after the position is read; a later one only.
        insert(st, &[doc! {"_id": 7, "x": 2, "y": 0}]);
        let after = st
            .index_entries_from(
                "db",
                "c",
                "x_1_y_1",
                IndexPos::Resume(&all[2].resume),
                Some(all[2].rid.clone()),
                100,
                false,
            )
            .unwrap();
        assert_eq!(after.len(), 4);
    });
}

#[test]
fn a_backward_collection_scan_resumes_before_its_record_id() {
    with_db(|st| {
        insert(st, &(0..5).map(|i| doc! {"_id": i}).collect::<Vec<_>>());
        let first = st.records_after("db", "c", None, 2, true).unwrap();
        assert_eq!(
            first.iter().map(|(_, b)| id_of(b)).collect::<Vec<_>>(),
            [4, 3]
        );
        // A document deleted ahead of the position is not read; one inserted
        // since lands behind it, at the end of the collection.
        st.delete_matching(
            "db",
            "c",
            &doc! {"_id": 1},
            1,
            &secantus_core::vars::Vars::new(),
            None,
        )
        .unwrap();
        insert(st, &[doc! {"_id": 9}]);
        let rest = st
            .records_after("db", "c", Some(first[1].0.clone()), 100, true)
            .unwrap();
        assert_eq!(
            rest.iter().map(|(_, b)| id_of(b)).collect::<Vec<_>>(),
            [2, 0]
        );
        assert!(st
            .records_after("db", "nope", None, 10, true)
            .unwrap()
            .is_empty());
    });
}

#[test]
fn a_backward_index_walk_resumes_before_its_entry() {
    with_db(|st| {
        insert(
            st,
            &(0..6)
                .map(|i| doc! {"_id": i, "x": i % 3, "y": -99 - i})
                .collect::<Vec<_>>(),
        );
        st.create_index("db", "c", "x_1_y_1", &doc! {"x": 1, "y": 1}, &doc! {})
            .unwrap();
        let all = st
            .index_entries_from("db", "c", "x_1_y_1", IndexPos::Edge, None, 100, false)
            .unwrap();
        let mut reversed = all.clone();
        reversed.reverse();
        // From the highest key down: every entry, last first.
        let down = st
            .index_entries_from("db", "c", "x_1_y_1", IndexPos::Edge, None, 100, true)
            .unwrap();
        assert_eq!(down, reversed);
        // Before the fourth entry, exclusive of it.
        let rest = st
            .index_entries_from(
                "db",
                "c",
                "x_1_y_1",
                IndexPos::Resume(&all[3].resume),
                Some(all[3].rid.clone()),
                100,
                true,
            )
            .unwrap();
        assert_eq!(rest, reversed[3..].to_vec());
        // A key of the first field alone is below every entry that extends
        // it, so a walk down from it reads only the `x: 0` entries. (A
        // streaming cursor's start names every field.)
        let from_one = st
            .index_entries_from(
                "db",
                "c",
                "x_1_y_1",
                IndexPos::Values(&[Bson::Int32(1)]),
                None,
                100,
                true,
            )
            .unwrap();
        assert_eq!(from_one, reversed[4..].to_vec());
        // With every field named, the walk starts at that entry: `x: 1`
        // and the `y` of the fourth entry (`_id` 1, `y` -100).
        let from_entry = st
            .index_entries_from(
                "db",
                "c",
                "x_1_y_1",
                IndexPos::Values(&[Bson::Int32(1), Bson::Int32(-100)]),
                None,
                100,
                true,
            )
            .unwrap();
        assert_eq!(from_entry.first(), Some(&all[3]));
    });
}

#[test]
fn the_id_index_walks_the_documents_in_id_order() {
    with_db(|st| {
        insert(
            st,
            &[5, 1, 4, 2, 3]
                .iter()
                .map(|i| doc! {"_id": *i})
                .collect::<Vec<_>>(),
        );
        let key = |i: i32| encode_value(&Bson::Int32(i), None).unwrap();
        let three = [Bson::Int32(3)];
        let ids = |rows: &[IndexRow]| -> Vec<i32> {
            let rids: Vec<RecordId> = rows.iter().map(|r| r.rid.clone()).collect();
            st.records_by_id("db", "c", &rids)
                .unwrap()
                .iter()
                .map(|d| id_of(d.as_deref().unwrap()))
                .collect()
        };
        let all = st
            .index_entries_from("db", "c", "_id_", IndexPos::Edge, None, 100, false)
            .unwrap();
        assert_eq!(ids(&all), [1, 2, 3, 4, 5]);
        assert_eq!(all[0].raw, key(1));
        let from_three = st
            .index_entries_from(
                "db",
                "c",
                "_id_",
                IndexPos::Values(&three),
                None,
                100,
                false,
            )
            .unwrap();
        assert_eq!(ids(&from_three), [3, 4, 5]);
        let past_three = st
            .index_entries_from(
                "db",
                "c",
                "_id_",
                IndexPos::Resume(&all[2].resume),
                Some(all[2].rid.clone()),
                100,
                false,
            )
            .unwrap();
        assert_eq!(ids(&past_three), [4, 5]);
        let down_from_three = st
            .index_entries_from("db", "c", "_id_", IndexPos::Values(&three), None, 100, true)
            .unwrap();
        assert_eq!(ids(&down_from_three), [3, 2, 1]);
        let below_three = st
            .index_entries_from(
                "db",
                "c",
                "_id_",
                IndexPos::Resume(&all[2].resume),
                Some(all[2].rid.clone()),
                2,
                true,
            )
            .unwrap();
        assert_eq!(ids(&below_three), [2, 1]);
        assert!(st
            .index_entries_from("db", "nope", "_id_", IndexPos::Edge, None, 10, false)
            .unwrap()
            .is_empty());
    });
}

fn oplog_position(rid: &RecordId) -> i64 {
    rid.as_long().expect("an oplog entry's RecordId is its ts")
}

#[test]
fn the_oplog_is_read_from_a_position_either_way() {
    with_db(|st| {
        for i in 0..6 {
            insert(st, &[doc! { "_id": i }]);
        }
        assert!(st.can_stream("local", "oplog.rs").unwrap());
        let read = |after, max, backward| {
            st.records_after("local", "oplog.rs", after, max, backward)
                .unwrap()
        };
        let all = read(None, 1000, false);
        let at: Vec<i64> = all.iter().map(|(r, _)| oplog_position(r)).collect();
        assert!(at.len() >= 6 && at.is_sorted(), "{at:?}");
        let positions = |rows: Vec<(RecordId, Vec<u8>)>| -> Vec<i64> {
            rows.iter().map(|(r, _)| oplog_position(r)).collect()
        };

        // The newest alone, and the next two back from it.
        let n = at.len();
        assert_eq!(positions(read(None, 1, true)), at[n - 1..]);
        let back = read(Some(RecordId::Long(at[n - 1])), 2, true);
        assert_eq!(positions(back), [at[n - 2], at[n - 3]]);
        // On from an entry, and from a position that holds none.
        let on = read(Some(RecordId::Long(at[2])), 2, false);
        assert_eq!(positions(on), at[3..5]);
        let on = read(Some(RecordId::Long(at[2] - 1)), 1, false);
        assert_eq!(positions(on), at[2..3]);
        assert!(read(Some(RecordId::Long(at[n - 1])), 10, false).is_empty());
        assert!(read(Some(RecordId::Long(at[0])), 10, true).is_empty());
        assert!(read(None, 0, false).is_empty());

        // One entry by its position, `None` where there is none.
        let found = st
            .records_by_id(
                "local",
                "oplog.rs",
                &[RecordId::Long(at[1]), RecordId::Long(at[n - 1] + 1)],
            )
            .unwrap();
        assert_eq!(found, [Some(all[1].1.clone()), None]);
    });
}

#[test]
fn a_whole_read_of_the_oplog_keeps_to_its_ts_bounds_and_filter() {
    with_db(|st| {
        for i in 0..6 {
            insert(st, &[doc! { "_id": i }]);
        }
        let ts_of = |blob: &[u8]| -> bson::Timestamp {
            Document::from_reader(&mut std::io::Cursor::new(blob))
                .unwrap()
                .get_timestamp("ts")
                .unwrap()
        };
        let find = |filter: Document| -> Vec<bson::Timestamp> {
            st.find_matching("local", "oplog.rs", &filter)
                .unwrap()
                .iter()
                .map(|b| ts_of(b))
                .collect()
        };
        let ts = find(doc! {});
        let n = ts.len();
        // `$gt` starts its scan at its value and its filter leaves it out.
        assert_eq!(find(doc! { "ts": { "$gt": ts[n - 3] } }), ts[n - 2..]);
        assert_eq!(
            find(doc! { "ts": { "$gte": ts[1], "$lt": ts[3] } }),
            ts[1..3]
        );
        assert_eq!(find(doc! { "ts": ts[2] }), ts[2..3]);
        assert!(find(doc! { "ts": { "$gte": ts[3], "$lte": ts[1] } }).is_empty());
        let count = |filter: Document| {
            st.count_matching("local", "oplog.rs", &filter, None)
                .unwrap()
        };
        assert_eq!(count(doc! {}), n);
        assert_eq!(count(doc! { "ts": { "$gt": ts[n - 3] } }), 2);
    });
}
