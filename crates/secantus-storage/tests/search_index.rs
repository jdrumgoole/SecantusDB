//! Search indexes: that their graphs hold every document however they came
//! to be built, that nothing else sees them, and that they go where their
//! collection goes.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use bson::spec::BinarySubtype;
use bson::{doc, Binary, Bson, Document};
use secantus_storage::search_index::{NewSearchIndex, SearchIndex};
use secantus_storage::vector_index::VectorIndex;
use secantus_storage::{Storage, StorageOptions};
use secantus_vector::hnsw::Metric;

#[path = "support/self_kill.rs"]
mod self_kill;

const DIM: usize = 16;

fn temp_home() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!("secantus-search-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    home
}

fn open(home: &Path) -> Storage {
    Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            durable: Some(true),
            ..StorageOptions::default()
        },
    )
    .unwrap()
}

fn vector(id: i64, version: i64) -> Vec<f32> {
    let seed = id * 1_000_003 + version + 5_000_000;
    let mut x = (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (0..DIM)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 40) as f32 / (1u64 << 24) as f32
        })
        .collect()
}

fn array(v: &[f32]) -> Bson {
    Bson::Array(v.iter().map(|x| Bson::Double(f64::from(*x))).collect())
}

fn binary(kind: u8, v: &[u8]) -> Bson {
    let mut bytes = vec![kind, 0];
    bytes.extend_from_slice(v);
    Bson::Binary(Binary {
        subtype: BinarySubtype::Vector,
        bytes,
    })
}

fn row(id: i64, version: i64) -> Vec<u8> {
    bson::to_vec(&doc! {"_id": id, "a": {"v": array(&vector(id, version))}}).unwrap()
}

fn insert(st: &Storage, ids: std::ops::Range<i64>) {
    let n = ids.clone().count();
    let (done, errors) = st
        .insert("d", "c", ids.map(|i| row(i, 0)).collect(), true)
        .unwrap();
    assert_eq!((done, errors.len()), (n, 0), "{errors:?}");
}

fn graph(field: &str, metric: Metric) -> VectorIndex {
    VectorIndex {
        field: field.into(),
        search: true,
        metric,
        dimensions: DIM,
        m: 16,
        ef_construction: 100,
    }
}

fn new_index(name: &str, graphs: Vec<VectorIndex>) -> NewSearchIndex {
    NewSearchIndex {
        id: format!("id-{name}"),
        name: name.into(),
        kind: "vectorSearch".into(),
        definition: doc! {"fields": []},
        graphs,
    }
}

fn create(st: &Storage, name: &str) {
    let new = new_index(name, vec![graph("a.v", Metric::L2)]);
    assert_eq!(st.create_search_indexes("d", "c", &[new]).unwrap(), None);
}

fn build(st: &Storage) {
    st.build_search_graphs(None, &Arc::default()).unwrap();
}

fn only(st: &Storage, coll: &str) -> SearchIndex {
    let mut all = st.search_indexes("d", coll).unwrap();
    assert_eq!(all.len(), 1, "{all:?}");
    all.remove(0)
}

fn graph_name(st: &Storage, coll: &str) -> String {
    let ix = only(st, coll);
    ix.serving().expect("a built definition").graphs[0]
        .name
        .clone()
}

/// The ids nearest to `q`.
fn nearest(st: &Storage, coll: &str, q: &[f32], ef: usize) -> Vec<i64> {
    let q: Vec<u8> = q.iter().flat_map(|x| x.to_le_bytes()).collect();
    let mut out = Vec::new();
    st.vector_search("d", coll, &graph_name(st, coll), &q, ef, &mut |b| {
        let d: Document = bson::from_slice(b).unwrap();
        out.push(d.get_i64("_id").unwrap());
        true
    })
    .unwrap();
    out
}

/// Every document has its entry, the graph is whole, and each document is
/// what is nearest to its own vector.
fn agrees(st: &Storage, coll: &str, version: impl Fn(i64) -> i64, ids: std::ops::Range<i64>) {
    let check = st
        .check_vector_index("d", coll, &graph_name(st, coll))
        .unwrap();
    assert!(check.missing.is_empty(), "missing {:?}", check.missing);
    assert!(check.faults.is_empty(), "{:?}", check.faults);
    for id in ids.step_by(37) {
        let got = nearest(st, coll, &vector(id, version(id)), 40);
        assert_eq!(got.first(), Some(&id));
    }
}

#[test]
fn nothing_but_a_search_sees_a_search_index() {
    let home = temp_home();
    let st = open(&home);
    insert(&st, 0..300);
    create(&st, "one");
    // The name is taken, and nothing of the pair is made.
    let again = [new_index("two", vec![]), new_index("one", vec![])];
    let taken = st.create_search_indexes("d", "c", &again).unwrap();
    assert_eq!(taken.as_deref(), Some("one"));
    let ix = only(&st, "c");
    assert!(ix.serving().is_none());
    assert_eq!(ix.latest().unwrap().number, 0);
    build(&st);
    agrees(&st, "c", |_| 0, 0..300);

    st.create_index("d", "c", "k_1", &doc! {"k": 1}, &doc! {})
        .unwrap();
    let names = |st: &Storage| -> Vec<String> {
        let listed = st.list_indexes("d", "c").unwrap();
        listed
            .iter()
            .map(|d| d.get_str("name").unwrap().to_string())
            .collect()
    };
    assert_eq!(names(&st), ["_id_", "k_1"]);
    assert!(!format!("{:?}", st.catalog_entries().unwrap()).contains("search"));
    let check = st.check_collection("d", "c").unwrap();
    assert_eq!(check.get_array("indexes").unwrap().len(), 2, "{check}");
    assert_eq!(st.drop_all_indexes("d", "c").unwrap(), 1);
    agrees(&st, "c", |_| 0, 0..300);

    st.rename_collection("d", "c", "d", "e", false).unwrap();
    assert!(st.search_indexes("d", "c").unwrap().is_empty());
    agrees(&st, "e", |_| 0, 0..300);
    drop(st);
    let st = open(&home);
    assert!(!st.search_graphs_wait());
    agrees(&st, "e", |_| 0, 0..300);
    st.drop_collection("d", "e").unwrap();
    st.insert("d", "e", vec![row(1, 0)], true).unwrap();
    assert!(st.search_indexes("d", "e").unwrap().is_empty());
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_graph_holds_what_is_written_while_it_is_built() {
    let home = temp_home();
    let st = open(&home);
    insert(&st, 0..1500);
    create(&st, "one");
    // Open from before the build until after it.
    let mut open_txn = st.begin_user_transaction().unwrap();
    st.with_user_transaction(&mut open_txn, || {
        st.insert("d", "c", vec![row(9_000, 0)], true).unwrap();
    })
    .unwrap();
    let (built, at) = (AtomicBool::new(false), AtomicU64::new(0));
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut i = 1500i64;
            while !built.load(Ordering::SeqCst) || i < 1700 {
                insert(&st, i..i + 1);
                // An older document gets another vector, and one goes.
                let old = i - 1500;
                if old < 700 {
                    st.replace_by_id("d", "c", &Bson::Int64(old), &row(old, 1))
                        .unwrap();
                    st.delete_by_id("d", "c", &Bson::Int64(700 + old)).unwrap();
                }
                i += 1;
            }
            at.store(i as u64, Ordering::SeqCst);
        });
        build(&st);
        built.store(true, Ordering::SeqCst);
    });
    st.commit_user_transaction(&mut open_txn).unwrap();
    let end = at.load(Ordering::SeqCst) as i64;
    let changed = (end - 1500).min(700);
    agrees(&st, "c", |i| i64::from(i < changed), 0..700);
    agrees(&st, "c", |_| 0, 1500..end);
    assert_eq!(nearest(&st, "c", &vector(9_000, 0), 40)[0], 9_000);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn an_update_serves_the_old_definition_until_the_new_one_is_built() {
    let home = temp_home();
    let st = open(&home);
    insert(&st, 0..200);
    create(&st, "one");
    build(&st);
    let first = graph_name(&st, "c");
    let change = |metric| {
        let graphs = [graph("a.v", metric)];
        let definition = doc! {"fields": [{"metric": metric.name()}]};
        assert!(st
            .update_search_index("d", "c", "id-one", &definition, &graphs)
            .unwrap());
    };
    change(Metric::Cosine);
    // Another before the first is built replaces it.
    change(Metric::InnerProduct);
    let ix = only(&st, "c");
    assert_eq!(ix.versions.len(), 2);
    assert_eq!(ix.serving().unwrap().graphs[0].name, first);
    assert_eq!(ix.latest().unwrap().number, 2);
    agrees(&st, "c", |_| 0, 0..200);
    build(&st);
    let ix = only(&st, "c");
    assert_eq!(ix.versions.len(), 1);
    assert_eq!(ix.versions[0].graphs[0].index.metric, Metric::InnerProduct);
    // One with no graph has nothing to wait for.
    assert!(st
        .update_search_index("d", "c", "id-one", &doc! {}, &[])
        .unwrap());
    assert_eq!(only(&st, "c").versions.len(), 1);
    assert!(!st
        .update_search_index("d", "c", "none", &doc! {}, &[])
        .unwrap());
    assert!(st.drop_search_index("d", "c", "id-one").unwrap());
    assert!(!st.drop_search_index("d", "c", "id-one").unwrap());
    assert!(st.search_indexes("d", "c").unwrap().is_empty());
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_document_is_in_the_graph_of_its_kind_of_vector() {
    let home = temp_home();
    let st = open(&home);
    let whole = |v: &[f32]| {
        v.iter()
            .map(|x| (x * 100.0) as i8 as u8)
            .collect::<Vec<u8>>()
    };
    let bits = |i: i64| (i as u16).to_le_bytes();
    let of = |i: i64| -> Bson {
        let v = vector(i, 0);
        let packed: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
        match i % 8 {
            0 => array(&v),
            1 => binary(0x27, &packed),
            2 => binary(0x03, &whole(&v)),
            3 => binary(0x10, &bits(i)),
            4 => array(&v[1..]),
            5 => Bson::Array(vec!["x".into(); DIM]),
            6 => binary(0x27, &packed[4..]),
            _ => Bson::Null,
        }
    };
    let docs = (0..400i64)
        .map(|i| bson::to_vec(&doc! {"_id": i, "v": of(i)}).unwrap())
        .collect();
    let graphs = [Metric::L2, Metric::L2Int8, Metric::Hamming].map(|m| graph("v", m));
    st.insert("d", "c", vec![row(-1, 0)], true).unwrap();
    let new = new_index("kinds", graphs.to_vec());
    st.create_search_indexes("d", "c", &[new]).unwrap();
    build(&st);
    st.insert("d", "c", docs, true).unwrap();
    let graphs = only(&st, "c").versions.remove(0).graphs;
    let queries = [
        vector(8, 0).iter().flat_map(|x| x.to_le_bytes()).collect(),
        whole(&vector(10, 0)),
        bits(11).to_vec(),
    ];
    for ((g, q), (want, first)) in graphs
        .iter()
        .zip(&queries)
        .zip([(100, 8), (50, 10), (50, 11)])
    {
        let mut got = Vec::new();
        st.vector_search("d", "c", &g.name, q, 400, &mut |b| {
            let d: Document = bson::from_slice(b).unwrap();
            got.push(d.get_i64("_id").unwrap());
            true
        })
        .unwrap();
        assert_eq!((got.len(), got[0]), (want, first), "{:?}", g.index.metric);
    }
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn dead_entries_are_vacuumed_when_there_are_enough() {
    let home = temp_home();
    let st = open(&home);
    insert(&st, 0..400);
    create(&st, "one");
    build(&st);
    let name = graph_name(&st, "c");
    let entries = |st: &Storage| st.check_vector_index("d", "c", &name).unwrap().entries;
    let go = Arc::new(AtomicBool::new(false));
    let kill = |st: &Storage, ids: std::ops::Range<i64>| {
        for i in ids {
            assert!(st.delete_by_id("d", "c", &Bson::Int64(i)).unwrap());
        }
    };
    kill(&st, 0..100);
    st.vacuum_search_graphs(true, &go).unwrap();
    assert_eq!(entries(&st), 400);
    kill(&st, 100..140);
    st.vacuum_search_graphs(false, &go).unwrap();
    assert_eq!(entries(&st), 260);
    // What was dead when the store closed is found by counting.
    kill(&st, 140..260);
    drop(st);
    let st = open(&home);
    st.vacuum_search_graphs(false, &go).unwrap();
    assert_eq!(entries(&st), 260);
    st.vacuum_search_graphs(true, &go).unwrap();
    assert_eq!(entries(&st), 140);
    agrees(&st, "c", |_| 0, 260..400);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

/// The parent runs this test again as a child that kills itself with one
/// graph built and one not, and writes after both.
#[test]
fn a_kill_leaves_an_unbuilt_graph_to_be_built_again() {
    const HOME: &str = "SECANTUS_SEARCH_KILL_HOME";
    if let Ok(home) = std::env::var(HOME) {
        let st = open(Path::new(&home));
        insert(&st, 0..300);
        create(&st, "one");
        build(&st);
        st.create_search_indexes(
            "d",
            "c",
            &[new_index("two", vec![graph("a.v", Metric::Cosine)])],
        )
        .unwrap();
        insert(&st, 300..500);
        self_kill::kill_self();
    }
    let home = temp_home();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_kill_leaves_an_unbuilt_graph_to_be_built_again",
        ])
        .env(HOME, &home)
        .status()
        .unwrap();
    assert!(self_kill::was_killed(&status), "{status}");
    let st = open(&home);
    let kept = st.find_matching("d", "c", &doc! {}).unwrap().len() as i64;
    let built = |st: &Storage| -> Vec<bool> {
        let all = st.search_indexes("d", "c").unwrap();
        all.iter().map(|i| i.serving().is_some()).collect()
    };
    assert_eq!(built(&st), [true, false]);
    assert!(st.search_graphs_wait());
    insert(&st, 1000..1100);
    build(&st);
    assert_eq!(built(&st), [true, true]);
    for ix in st.search_indexes("d", "c").unwrap() {
        let check = st
            .check_vector_index("d", "c", &ix.versions[0].graphs[0].name)
            .unwrap();
        assert!(check.missing.is_empty(), "{:?}", check.missing);
        assert!(check.faults.is_empty(), "{:?}", check.faults);
        assert!(check.nodes >= 100 + kept as u64);
    }
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}
