//! Text indexes against real WiredTiger: the entries they hold through a
//! build and every kind of write, and what a search of them finds. The scores
//! are mongod 8.2.11's (measured 2026-12-29).

use bson::{doc, Document};
use secantus_storage::vars::Vars;
use secantus_storage::{Storage, StorageError, TextAsk, TextRows};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_home() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("secantus-text-{}-{}", std::process::id(), n));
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

fn put(st: &Storage, d: Document) {
    st.insert_one("app", "c", &bson::to_vec(&d).unwrap())
        .unwrap();
}

/// The key and options the catalog keeps for a text index over `a`, which
/// the command layer hands the store.
fn over_a(version: i32) -> (Document, Document) {
    (
        doc! {"_fts": "text", "_ftsx": 1},
        doc! {"weights": {"a": 1}, "default_language": "english",
        "language_override": "language", "textIndexVersion": version},
    )
}

fn text_index(st: &Storage) {
    let (key, options) = over_a(3);
    st.create_index("app", "c", "t", &key, &options).unwrap();
}

fn entries(st: &Storage) -> usize {
    st.index_entries("app", "c", "t").unwrap().len()
}

fn search(st: &Storage, terms: &[&str], max: Option<usize>) -> TextRows {
    let terms: Vec<String> = terms.iter().map(|t| t.to_string()).collect();
    let ask = TextAsk {
        index: "t",
        prefix: &[],
        terms: &terms,
        filter: &Document::new(),
        vars: &Vars::new(),
        collation: None,
        max,
    };
    st.text_rows("app", "c", &ask).unwrap().unwrap()
}

/// `(_id, score)` of what a search for `terms` finds, by `_id`.
fn found(st: &Storage, terms: &[&str]) -> Vec<(i32, f64)> {
    let mut out: Vec<(i32, f64)> = search(st, terms, None)
        .rows
        .iter()
        .map(|r| {
            let d: Document = bson::from_slice(&r.blob).unwrap();
            (d.get_i32("_id").unwrap(), r.score)
        })
        .collect();
    out.sort_by_key(|(id, _)| *id);
    out
}

fn assert_consistent(st: &Storage) {
    let check = st.check_collection("app", "c").unwrap();
    for ix in check.get_array("indexes").unwrap() {
        let ix = ix.as_document().unwrap();
        assert_eq!(ix.get_i64("missing").unwrap(), 0, "{check:?}");
        assert_eq!(ix.get_i64("extra").unwrap(), 0, "{check:?}");
    }
}

#[test]
fn an_index_over_documents_holds_what_one_kept_by_writes_does() {
    let docs = || {
        [
            doc! {"_id": 1, "a": "Coffee and the coffee shop"},
            doc! {"_id": 2, "a": ["tea", "coffee"]},
            doc! {"_id": 3, "a": 7},
            doc! {"_id": 4, "a": "the and of"},
        ]
    };
    let keys = |before: bool| {
        let mut out = Vec::new();
        with_db(|st| {
            if before {
                text_index(st);
            }
            docs().into_iter().for_each(|d| put(st, d));
            if !before {
                text_index(st);
            }
            assert_consistent(st);
            out = st.index_entries("app", "c", "t").unwrap();
        });
        out
    };
    let built = keys(false);
    assert_eq!(built.len(), 4, "coffe, shop; coffe, tea");
    assert_eq!(built, keys(true));
}

#[test]
fn updates_and_deletes_move_the_entries() {
    with_db(|st| {
        text_index(st);
        put(st, doc! {"_id": 1, "a": "coffee shop"});
        put(st, doc! {"_id": 2, "a": "tea shop"});
        assert_eq!(entries(st), 4);
        st.update_matching(
            "app",
            "c",
            &doc! {"_id": 1},
            &doc! {"$set": {"a": "milk"}},
            false,
            false,
            &[],
            &Vars::new(),
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(entries(st), 3);
        assert_eq!(found(st, &["coffe"]), vec![]);
        assert_eq!(found(st, &["shop"]), vec![(2, 0.75)]);
        assert_eq!(found(st, &["milk"]), vec![(1, 1.1)]);
        assert_consistent(st);
        st.delete_matching("app", "c", &doc! {"_id": 2}, 0, &Vars::new(), None)
            .unwrap();
        assert_eq!(entries(st), 1);
        assert_consistent(st);
    });
}

#[test]
fn a_search_adds_the_scores_of_its_terms() {
    with_db(|st| {
        text_index(st);
        put(st, doc! {"_id": 1, "a": "coffee shop"});
        put(st, doc! {"_id": 2, "a": "tea shop"});
        put(st, doc! {"_id": 3, "a": "milk"});
        assert_eq!(found(st, &["coffe", "shop"]), vec![(1, 1.5), (2, 0.75)]);
        let read = search(st, &["coffe", "shop"], None);
        assert_eq!((read.keys, read.docs), (3, 2));
    });
}

#[test]
fn a_search_reads_the_running_transactions_writes() {
    with_db(|st| {
        text_index(st);
        put(st, doc! {"_id": 1, "a": "coffee"});
        let mut txn = st.begin_user_transaction().unwrap();
        st.with_user_transaction(&mut txn, || {
            put(st, doc! {"_id": 2, "a": "coffee"});
            assert_eq!(found(st, &["coffe"]), vec![(1, 1.0), (2, 1.0)]);
        })
        .unwrap();
        st.rollback_user_transaction(&mut txn).unwrap();
        assert_eq!(found(st, &["coffe"]), vec![(1, 1.0)]);
        assert_consistent(st);
    });
}

#[test]
fn a_text_index_is_kept_across_a_restart_and_dropped_with_its_entries() {
    let home = temp_home();
    let st = Storage::open(home.to_str().unwrap()).unwrap();
    let key = doc! {"n": 1, "_fts": "text", "_ftsx": 1, "m": -1};
    st.create_index("app", "c", "t", &key, &over_a(3).1)
        .unwrap();
    put(&st, doc! {"_id": 1, "a": "coffee", "n": 1, "m": 2});
    drop(st);
    let st = Storage::open(home.to_str().unwrap()).unwrap();
    assert_eq!(entries(&st), 1);
    put(&st, doc! {"_id": 2, "a": "coffee", "n": 2});
    assert_eq!(entries(&st), 2);
    assert_consistent(&st);
    st.drop_index("app", "c", "t").unwrap();
    assert_eq!(entries(&st), 0);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn versions_1_and_2_are_refused_by_name() {
    with_db(|st| {
        for version in [1, 2] {
            let (key, options) = over_a(version);
            let refused = st
                .create_index("app", "c", "t", &key, &options)
                .unwrap_err();
            assert!(
                matches!(&refused, StorageError::CreateIndexUnsupported(m)
                    if m.contains(&format!("version {version}"))),
                "{refused:?}"
            );
        }
    });
}
