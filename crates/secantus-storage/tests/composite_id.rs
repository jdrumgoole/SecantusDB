//! A composite PRIMARY KEY of the PostgreSQL server is an `_id` document of
//! the key's columns, one member order for the whole table. A filter on its
//! leading members reads one stretch of the `_id` index, not the collection:
//! `where a = 1 and b = 2` on 60,000 rows took 157 ms. `mongod`'s `_id`s
//! share no shape, so its threads still scan. Against real WiredTiger.

use bson::{doc, Bson, Document};
use secantus_core::order::{set_thread_bindata_order, BinDataOrder};
use secantus_storage::{RouterAccess, Storage};

fn seeded() -> (tempfile::TempDir, Storage, Vec<Document>) {
    let home = tempfile::tempdir().unwrap();
    let st = Storage::open(home.path().to_str().unwrap()).unwrap();
    let mut docs = Vec::new();
    // Inserted out of key order, so a read in key order would show.
    for i in 0..600_i64 {
        let n = (i * 7) % 600;
        let b = if n % 5 == 0 {
            Bson::Double((n / 20) as f64)
        } else {
            Bson::Int64(n / 20)
        };
        docs.push(doc! {"_id": {"a": n % 20 - 3, "b": b, "c": format!("k{}", n % 3)}, "x": n % 4});
    }
    let raw = docs.iter().map(|d| bson::to_vec(d).unwrap()).collect();
    st.insert("app", "t", raw, true).unwrap();
    (home, st, docs)
}

fn filters() -> Vec<(Document, bool)> {
    vec![
        (doc! {"_id.a": 1_i64, "_id.b": 2_i64, "_id.c": "k1"}, true),
        // Whatever order the filter names them in, and whatever number type.
        (doc! {"_id.c": "k0", "_id.b": 0.0, "_id.a": 0}, true),
        (doc! {"_id.a": 5_i64, "_id.b": 7_i64}, true),
        (doc! {"_id.a": -3_i64}, true),
        (doc! {"_id.a": 5_i64, "x": 1}, true),
        (doc! {"_id.a": 5_i64, "_id.b": {"$gt": 7_i64}}, true),
        (
            doc! {"_id.a": 5_i64, "_id.b": {"$gte": 7_i64, "$lt": 9.5}},
            true,
        ),
        (doc! {"_id.a": 5_i64, "_id.b": {"$lte": 7_i64}}, true),
        (
            doc! {"_id.a": {"$in": [1_i64, 9_i64, 9_i64, 99_i64]}, "_id.b": 3_i64},
            true,
        ),
        (
            doc! {"_id.a": 1_i64, "_id.b": {"$in": [1_i64, 9_i64]}, "_id.c": "k2"},
            true,
        ),
        (doc! {"_id.a": {"$gt": 13_i64}}, true),
        (doc! {"_id.a": 5_i64, "_id.c": "k1"}, true),
        (
            doc! {"$and": [{"_id.a": 5_i64}, {"_id.b": {"$ne": 7_i64}}]},
            true,
        ),
        (
            doc! {"$or": [{"_id.a": {"$gt": 14_i64}}, {"_id.a": 14_i64, "_id.b": {"$gt": 7_i64}}]},
            true,
        ),
        (doc! {"_id.a": 77_i64, "_id.b": 2_i64}, true),
        // Nothing names a leading member by a value.
        (doc! {"_id.b": 2_i64}, false),
        (doc! {"_id.a": {"$ne": 2_i64}}, false),
        (doc! {"_id.a": Bson::Null}, false),
        (doc! {"_id.a": {"$in": [1_i64, Bson::Null]}}, false),
    ]
}

#[test]
fn a_composite_key_is_read_through_its_index_and_answers_as_a_scan() {
    let (_home, st, docs) = seeded();
    for (f, routed) in filters() {
        set_thread_bindata_order(BinDataOrder::Mongod);
        assert_eq!(
            st.router_access("app", "t", &f).unwrap(),
            RouterAccess::Collection,
            "mongod's documents: {f}"
        );
        let scan = st.find_matching("app", "t", &f).unwrap();
        set_thread_bindata_order(BinDataOrder::Bytes);
        let access = st.router_access("app", "t", &f).unwrap();
        assert_eq!(
            access != RouterAccess::Collection,
            routed,
            "{f}: {access:?}"
        );
        let got = st.find_matching("app", "t", &f).unwrap();
        // The same rows, in the order they were written.
        assert_eq!(got, scan, "{f}");
        assert_eq!(
            st.count_matching("app", "t", &f, None).unwrap() as usize,
            scan.len(),
            "{f}"
        );
        let hits = docs
            .iter()
            .filter(|d| {
                secantus_core::query::matches(d, &f, &secantus_core::vars::Vars::new(), None)
                    .unwrap()
            })
            .count();
        assert_eq!(scan.len(), hits, "{f}");
        set_thread_bindata_order(BinDataOrder::Mongod);
    }
}

#[test]
fn an_id_that_is_no_document_and_an_empty_table_are_left_alone() {
    let home = tempfile::tempdir().unwrap();
    let st = Storage::open(home.path().to_str().unwrap()).unwrap();
    set_thread_bindata_order(BinDataOrder::Bytes);
    let f = doc! {"_id.a": 1};
    assert!(st.find_matching("app", "none", &f).unwrap().is_empty());
    st.insert(
        "app",
        "u",
        vec![bson::to_vec(&doc! {"_id": 1}).unwrap()],
        true,
    )
    .unwrap();
    assert!(st.find_matching("app", "u", &f).unwrap().is_empty());
    assert_eq!(
        st.router_access("app", "u", &f).unwrap(),
        RouterAccess::Collection
    );
    set_thread_bindata_order(BinDataOrder::Mongod);
}
