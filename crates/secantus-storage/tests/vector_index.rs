//! Vector indexes: that an index and its collection never disagree, whatever
//! the writes, rollbacks, vacuums and kills between them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bson::spec::BinarySubtype;
use bson::{doc, Binary, Bson, Document};
use secantus_core::vars::Vars;
use secantus_storage::vector_index::{with_vector_build, VectorBuild, VectorIndex, VECTOR_OPT};
use secantus_storage::{Storage, StorageError, StorageOptions};
use secantus_vector::hnsw::Metric;

#[path = "support/self_kill.rs"]
mod self_kill;

const DIM: usize = 16;

fn temp_home() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!("secantus-vector-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    home
}

fn open(home: &Path) -> Storage {
    Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            durable: Some(true),
            sql_rows: true,
            ..StorageOptions::default()
        },
    )
    .unwrap()
}

/// Loose clusters, always the same for one `id` and `version`.
fn vector(id: i64, version: i64) -> Vec<f32> {
    let mut x = (id as u64 * 1_000_003 + version as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut unit = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 40) as f32 / (1u64 << 24) as f32
    };
    let centre = (unit() * 8.0) as usize;
    (0..DIM)
        .map(|i| unit() + if i == centre { 1.0 } else { 0.0 })
        .collect()
}

fn bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn bson_of(v: &[f32]) -> Bson {
    let mut b = vec![0x27, 0];
    b.extend(bytes(v));
    Bson::Binary(Binary {
        subtype: BinarySubtype::Vector,
        bytes: b,
    })
}

fn enc(d: &Document) -> Vec<u8> {
    bson::to_vec(d).unwrap()
}

fn index(m: usize, ef_construction: usize) -> VectorIndex {
    VectorIndex {
        field: "v".into(),
        search: false,
        metric: Metric::L2,
        dimensions: DIM,
        m,
        ef_construction,
    }
}

fn create(st: &Storage, extra: Document) {
    let mut options = doc! {VECTOR_OPT: index(8, 64).option()};
    options.extend(extra);
    assert!(st
        .create_index("d", "c", "v_ix", &doc! {"v": "hnsw"}, &options)
        .unwrap());
}

type Rows = BTreeMap<i64, Vec<f32>>;

fn insert(st: &Storage, rows: &mut Rows, ids: std::ops::Range<i64>) {
    let docs = ids
        .map(|i| {
            rows.insert(i, vector(i, 0));
            enc(&doc! {"_id": i, "v": bson_of(&rows[&i])})
        })
        .collect::<Vec<_>>();
    let n = docs.len();
    let (inserted, errors) = st.insert("d", "c", docs, true).unwrap();
    assert_eq!((inserted, errors.len()), (n, 0), "{errors:?}");
}

fn update(st: &Storage, id: i64, v: &[f32]) -> Result<bool, StorageError> {
    st.replace_by_id(
        "d",
        "c",
        &Bson::Int64(id),
        &enc(&doc! {"_id": id, "v": bson_of(v)}),
    )
}

fn read_row(blob: &[u8]) -> (i64, Vec<f32>) {
    let d: Document = bson::from_slice(blob).unwrap();
    let Some(Bson::Binary(b)) = d.get("v") else {
        panic!("{d:?} has no vector");
    };
    let v = b.bytes[2..]
        .chunks(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    (d.get_i64("_id").unwrap(), v)
}

fn found(st: &Storage, q: &[f32], ef: usize) -> Vec<(i64, Vec<f32>)> {
    let mut out = Vec::new();
    st.vector_search("d", "c", "v_ix", &bytes(q), ef, &mut |b| {
        out.push(read_row(&b));
        true
    })
    .unwrap();
    out
}

fn distance(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(a, b)| (a - b) * (a - b)).sum()
}

/// What searches return is what `rows` has, in order and without repeats,
/// and is nearly always the nearest.
fn answers(st: &Storage, rows: &Rows) {
    let (mut hits, mut wanted) = (0, 0);
    for q in 0..40 {
        let q = vector(1_000_000 + q, 7);
        let got = found(st, &q, 80);
        let mut last = 0.0;
        let mut seen = std::collections::HashSet::new();
        for (id, v) in &got {
            assert_eq!(rows.get(id), Some(v), "row {id} is not as it was written");
            assert!(seen.insert(*id), "row {id} came twice");
            let d = distance(&q, v);
            assert!(d >= last - 1e-4, "{d} after {last}");
            last = d;
        }
        let mut exact: Vec<(f32, i64)> = rows.iter().map(|(i, v)| (distance(&q, v), *i)).collect();
        exact.sort_by(|a, b| a.partial_cmp(b).unwrap());
        exact.truncate(10);
        wanted += exact.len();
        hits += exact.iter().filter(|(_, i)| seen.contains(i)).count();
    }
    assert!(hits as f64 >= wanted as f64 * 0.97, "{hits} of {wanted}");
}

/// The index holds an entry for every row, and its graph is whole.
fn agrees(st: &Storage) -> u64 {
    let check = st.check_vector_index("d", "c", "v_ix").unwrap();
    assert!(check.missing.is_empty(), "missing {:?}", check.missing);
    assert!(check.faults.is_empty(), "{:?}", check.faults);
    check.entries
}

fn vacuum(st: &Storage) -> secantus_storage::vector_index::VectorVacuum {
    st.vacuum_vector_index("d", "c", "v_ix", &|| true).unwrap()
}

fn scratch_store() -> (PathBuf, Storage) {
    let home = temp_home();
    let st = open(&home);
    st.insert("d", "c", vec![enc(&doc! {"_id": -1i64})], true)
        .unwrap();
    (home, st)
}

#[test]
fn writes_and_vacuums_keep_the_index_true() {
    let (home, st) = scratch_store();
    let mut rows = Rows::new();
    insert(&st, &mut rows, 0..600);
    create(&st, doc! {});
    assert_eq!(agrees(&st), 600);
    answers(&st, &rows);
    insert(&st, &mut rows, 600..1200);
    for i in (0..1200).step_by(3) {
        rows.insert(i, vector(i, 1));
        assert!(update(&st, i, &rows[&i]).unwrap());
    }
    for i in (1..1200).step_by(3) {
        rows.remove(&i);
        assert!(st.delete_by_id("d", "c", &Bson::Int64(i)).unwrap());
    }
    assert_eq!(agrees(&st), 1600);
    answers(&st, &rows);
    let done = vacuum(&st);
    assert_eq!((done.removed, done.entries), (800, 800));
    assert_eq!(done.dead_kept, 0);
    assert_eq!(st.vector_index_nodes("d", "c", "v_ix").unwrap(), 800);
    assert_eq!(agrees(&st), 800);
    answers(&st, &rows);
    // Nothing is left of it when every row goes, and it fills again.
    let all = st
        .delete_matching("d", "c", &doc! {"_id": {"$gte": 0}}, 0, &Vars::new(), None)
        .unwrap();
    assert_eq!(all, 800);
    rows.clear();
    assert_eq!(vacuum(&st).nodes, 0);
    assert_eq!(st.vector_index_nodes("d", "c", "v_ix").unwrap(), 0);
    assert_eq!(agrees(&st), 0);
    assert!(found(&st, &vector(5, 5), 40).is_empty());
    insert(&st, &mut rows, 0..300);
    assert_eq!(agrees(&st), 300);
    answers(&st, &rows);
    // Nor do ids that will not come back count as nodes: the last ones here.
    let nodes = |st: &Storage| st.vector_index_nodes("d", "c", "v_ix").unwrap();
    assert_eq!(nodes(&st), 300);
    let late = doc! {"_id": {"$gte": 100}};
    st.delete_matching("d", "c", &late, 0, &Vars::new(), None)
        .unwrap();
    rows.retain(|i, _| *i < 100);
    assert_eq!(vacuum(&st).nodes, 100);
    assert_eq!(nodes(&st), 100);
    insert(&st, &mut rows, 300..350);
    assert_eq!(nodes(&st), 150);
    drop(st);
    let st = open(&home);
    assert_eq!(nodes(&st), 150);
    assert_eq!(agrees(&st), 150);
    answers(&st, &rows);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn rows_of_one_vector_share_nodes() {
    let (home, st) = scratch_store();
    create(&st, doc! {});
    let v = vector(1, 1);
    for ids in [0..3i64, 3..4, 4..12, 12..35] {
        let n = ids.end as usize;
        let docs = ids
            .map(|i| enc(&doc! {"_id": i, "v": bson_of(&v)}))
            .collect();
        st.insert("d", "c", docs, true).unwrap();
        // Each search after the first has the nodes of the one before kept.
        assert_eq!(found(&st, &v, 40).len(), n);
        assert_eq!(agrees(&st), n as u64);
    }
    let check = st.check_vector_index("d", "c", "v_ix").unwrap();
    assert_eq!((check.nodes, check.entries), (4, 35));
    assert_eq!(found(&st, &v, 40).len(), 35);
    // A vacuum that removes no node leaves what is kept, but for its rows.
    for i in [2i64, 11, 34] {
        assert!(st.delete_by_id("d", "c", &Bson::Int64(i)).unwrap());
    }
    assert_eq!((vacuum(&st).removed, agrees(&st)), (3, 32));
    assert_eq!(found(&st, &v, 40).len(), 32);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_partial_index_holds_the_rows_of_its_filter() {
    let (home, st) = scratch_store();
    let row = |i: i64| enc(&doc! {"_id": i, "k": i % 2, "v": bson_of(&vector(i, 0))});
    st.insert("d", "c", (0..100).map(row).collect(), true)
        .unwrap();
    create(&st, doc! {"partialFilterExpression": {"k": 1i64}});
    st.insert("d", "c", (100..200).map(row).collect(), true)
        .unwrap();
    assert_eq!(agrees(&st), 100);
    let got = found(&st, &vector(9, 9), 200);
    assert_eq!(got.len(), 100);
    assert!(got.iter().all(|(i, _)| i % 2 == 1));
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_transaction_sees_its_own_rows_and_a_rollback_leaves_none() {
    let (home, st) = scratch_store();
    let mut rows = Rows::new();
    insert(&st, &mut rows, 0..200);
    create(&st, doc! {});
    // A snapshot from before everything below.
    let mut old = st.begin_user_transaction().unwrap();
    st.with_user_transaction(&mut old, || answers(&st, &rows))
        .unwrap();
    let mut txn = st.begin_user_transaction().unwrap();
    let mut inside = rows.clone();
    st.with_user_transaction(&mut txn, || {
        insert(&st, &mut inside, 200..300);
        for i in 0..50 {
            inside.insert(i, vector(i, 3));
            assert!(update(&st, i, &inside[&i]).unwrap());
        }
        for i in 50..80 {
            inside.remove(&i);
            assert!(st.delete_by_id("d", "c", &Bson::Int64(i)).unwrap());
        }
        answers(&st, &inside);
        assert_eq!(st.vector_index_nodes("d", "c", "v_ix").unwrap(), 350);
    })
    .unwrap();
    answers(&st, &rows);
    // Nothing a running transaction wrote is dead yet.
    let kept = vacuum(&st);
    assert_eq!(kept.removed, 0);
    st.with_user_transaction(&mut txn, || answers(&st, &inside))
        .unwrap();
    st.rollback_user_transaction(&mut txn).unwrap();
    answers(&st, &rows);
    assert_eq!(agrees(&st), 350);
    // The old snapshot keeps what is dead now, and a new one does not.
    let kept = vacuum(&st);
    assert_eq!((kept.removed, kept.dead_kept), (0, 150));
    // The same again, committed: it finds the entries it left.
    let mut txn = st.begin_user_transaction().unwrap();
    st.with_user_transaction(&mut txn, || {
        for i in 0..50 {
            assert!(update(&st, i, &inside[&i]).unwrap());
        }
    })
    .unwrap();
    st.commit_user_transaction(&mut txn).unwrap();
    assert_eq!(agrees(&st), 350);
    st.with_user_transaction(&mut old, || answers(&st, &rows))
        .unwrap();
    for i in 0..50 {
        rows.insert(i, inside[&i].clone());
    }
    answers(&st, &rows);
    st.rollback_user_transaction(&mut old).unwrap();
    let done = vacuum(&st);
    assert_eq!((done.removed, done.entries), (150, 200));
    assert_eq!(agrees(&st), 200);
    answers(&st, &rows);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

/// An index is built over the rows its table holds, those the building
/// transaction's snapshot does not see among them, and that transaction does
/// not read through it.
#[test]
fn an_index_built_behind_commits_holds_their_rows() {
    for built_before in [false, true] {
        let (home, st) = scratch_store();
        let mut rows = Rows::new();
        insert(&st, &mut rows, 0..300);
        if built_before {
            create(&st, doc! {});
        }
        let mut txn = st.begin_user_transaction().unwrap();
        st.with_user_transaction(&mut txn, || {
            let seen = st.find_matching("d", "c", &doc! {}).unwrap();
            assert_eq!(seen.len(), 301);
        })
        .unwrap();
        insert(&st, &mut rows, 300..400);
        for i in 0..50 {
            rows.insert(i, vector(i, 1));
            assert!(update(&st, i, &rows[&i]).unwrap());
        }
        for i in 50..60 {
            rows.remove(&i);
            assert!(st.delete_by_id("d", "c", &Bson::Int64(i)).unwrap());
        }
        rows.insert(200, vector(200, 2));
        st.with_user_transaction(&mut txn, || {
            assert!(update(&st, 200, &rows[&200]).unwrap());
            if built_before {
                assert!(st.drop_index("d", "c", "v_ix").unwrap());
            }
            create(&st, doc! {});
            assert!(!st.index_within_snapshot("d", "c", "v_ix"));
        })
        .unwrap();
        st.commit_user_transaction(&mut txn).unwrap();
        assert!(st.index_within_snapshot("d", "c", "v_ix"));
        assert_eq!(agrees(&st), rows.len() as u64);
        answers(&st, &rows);
        drop(st);
        std::fs::remove_dir_all(&home).unwrap();
    }
}

/// `validate`'s check reads a graph's entries, those of rows that are gone
/// not amiss, and nothing takes the graph for a list of entries.
#[test]
fn a_collections_check_reads_a_graph_as_one() {
    let (home, st) = scratch_store();
    let mut rows = Rows::new();
    insert(&st, &mut rows, 0..200);
    create(&st, doc! {});
    for i in 0..20 {
        rows.insert(i, vector(i, 1));
        assert!(update(&st, i, &rows[&i]).unwrap());
    }
    let of_index = |st: &Storage| {
        let check = st.check_collection("d", "c").unwrap();
        let indexes = check.get_array("indexes").unwrap();
        indexes[1].as_document().unwrap().clone()
    };
    let sound = doc! {"name": "v_ix", "keys": 200i64, "missing": 0i64, "extra": 0i64};
    assert_eq!(of_index(&st), sound);
    assert!(st.correct_index("d", "c", "v_ix").is_err());
    assert_eq!(agrees(&st), 220);
    answers(&st, &rows);
    st.rebuild_secondary_indexes("d", "c").unwrap();
    assert_eq!(agrees(&st), 200);
    assert_eq!(of_index(&st), sound);
    answers(&st, &rows);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

/// Whatever a vacuum had done when it was stopped, rows entered after it,
/// also by a store opened since, link to no node on its way out: those the
/// next vacuum removes leave them whole.
#[test]
fn rows_entered_after_a_stopped_vacuum_stay_reachable() {
    let mut stopped = 0;
    for asks in [1, 2, 3, 5, 8, 20, 100, 400, 1000] {
        let (home, st) = scratch_store();
        let mut rows = Rows::new();
        insert(&st, &mut rows, 0..500);
        create(&st, doc! {});
        for i in 0..200 {
            rows.remove(&i);
            assert!(st.delete_by_id("d", "c", &Bson::Int64(i)).unwrap());
        }
        let left = std::sync::atomic::AtomicI64::new(asks);
        let go_on = || left.fetch_sub(1, std::sync::atomic::Ordering::Relaxed) > 0;
        stopped += i32::from(st.vacuum_vector_index("d", "c", "v_ix", &go_on).is_err());
        answers(&st, &rows);
        // Each beside a row that is gone.
        let beside = |st: &Storage, rows: &mut Rows, ids: std::ops::Range<i64>| {
            for i in ids {
                let mut v = vector(i, 0);
                v[0] += 0.001;
                rows.insert(1000 + i, v);
                let row = doc! {"_id": 1000 + i, "v": bson_of(&rows[&(1000 + i)])};
                st.insert_one("d", "c", &enc(&row)).unwrap();
            }
        };
        beside(&st, &mut rows, 0..60);
        answers(&st, &rows);
        drop(st);
        let st = open(&home);
        beside(&st, &mut rows, 60..120);
        answers(&st, &rows);
        assert_eq!(vacuum(&st).entries, 420);
        assert_eq!(agrees(&st), 420);
        answers(&st, &rows);
        drop(st);
        std::fs::remove_dir_all(&home).unwrap();
    }
    assert!(stopped > 5, "{stopped} were stopped");
}

/// A new table for the collection has a new graph, for its rows alone.
#[test]
fn a_new_tables_rows_are_what_its_graph_holds() {
    let (home, st) = scratch_store();
    let mut rows = Rows::new();
    insert(&st, &mut rows, 0..200);
    create(&st, doc! {});
    for commit in [false, true] {
        let mut txn = st.begin_user_transaction().unwrap();
        let mut new = Rows::new();
        st.with_user_transaction(&mut txn, || {
            st.start_new_table("d", "c").unwrap();
            insert(&st, &mut new, 100..250);
            answers(&st, &new);
        })
        .unwrap();
        if commit {
            st.commit_user_transaction(&mut txn).unwrap();
            rows = new;
        } else {
            st.rollback_user_transaction(&mut txn).unwrap();
        }
        assert_eq!(agrees(&st), rows.len() as u64);
        answers(&st, &rows);
    }
    drop(st);
    let st = open(&home);
    assert_eq!(agrees(&st), 150);
    answers(&st, &rows);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

/// Writers of their own rows, half of them rolling back, beside vacuums and
/// searches.
#[test]
fn writers_vacuums_and_searches_run_together() {
    let (home, st) = scratch_store();
    let mut rows = Rows::new();
    insert(&st, &mut rows, 0..400);
    create(&st, doc! {});
    let stop = AtomicBool::new(false);
    let rows = std::thread::scope(|s| {
        let writers: Vec<_> = (0..4i64)
            .map(|w| {
                let (st, mut mine) = (&st, rows.clone());
                mine.retain(|i, _| i % 4 == w);
                s.spawn(move || {
                    for round in 1..40i64 {
                        let mut txn = st.begin_user_transaction().unwrap();
                        let mut next = mine.clone();
                        st.with_user_transaction(&mut txn, || {
                            for k in 0..8 {
                                // Few versions, so that vectors come back.
                                let i = ((round * 31 + k * 7) % 150) * 4 + w;
                                if next.contains_key(&i) && k % 4 == 0 {
                                    next.remove(&i);
                                    assert!(st.delete_by_id("d", "c", &Bson::Int64(i)).unwrap());
                                    continue;
                                }
                                let v = vector(i, (round + k) % 3);
                                if next.insert(i, v.clone()).is_some() {
                                    assert!(update(st, i, &v).unwrap());
                                } else {
                                    let d = enc(&doc! {"_id": i, "v": bson_of(&v)});
                                    let (n, e) = st.insert("d", "c", vec![d], true).unwrap();
                                    assert_eq!(n, 1, "{e:?}");
                                }
                            }
                        })
                        .unwrap();
                        if round % 2 == 0 {
                            st.rollback_user_transaction(&mut txn).unwrap();
                        } else {
                            st.commit_user_transaction(&mut txn).unwrap();
                            mine = next;
                        }
                    }
                    mine
                })
            })
            .collect();
        let vacuums = s.spawn(|| {
            let mut removed = 0;
            while !stop.load(Ordering::Relaxed) {
                removed += vacuum(&st).removed;
            }
            removed
        });
        let searches = s.spawn(|| {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                let q = vector(n, 11);
                let got = found(&st, &q, 40);
                assert!(!got.is_empty());
                let d: Vec<f32> = got.iter().map(|(_, v)| distance(&q, v)).collect();
                assert!(d.windows(2).all(|w| w[0] <= w[1] + 1e-4));
            }
        });
        let mut all = Rows::new();
        let joined: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
        stop.store(true, Ordering::Relaxed);
        for w in joined {
            all.extend(w.unwrap());
        }
        searches.join().unwrap();
        // One search or another is always under way.
        assert!(vacuums.join().unwrap() > 0);
        all
    });
    agrees(&st);
    answers(&st, &rows);
    let done = vacuum(&st);
    assert_eq!(done.entries, rows.len() as u64);
    assert_eq!(agrees(&st), rows.len() as u64);
    answers(&st, &rows);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_search_finds_every_row_committed_before_it() {
    let (home, st) = scratch_store();
    let mut rows = Rows::new();
    insert(&st, &mut rows, 0..400);
    create(&st, doc! {});
    // Moved to `vector(id, version)`, both known once they are committed.
    let (last, stop) = (AtomicU64::new(399), AtomicBool::new(false));
    let find = |n: u64| {
        let (id, version) = ((n % 400) as i64, (n / 400) as i64);
        let got = found(&st, &vector(id, version), 60);
        // It may be on its way to where it goes next.
        if last.load(Ordering::SeqCst) + 1 < n + 400 {
            assert_eq!(got[0], (id, vector(id, version)), "write {n}");
        }
    };
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    find(last.load(Ordering::SeqCst));
                }
            });
        }
        s.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                vacuum(&st);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
        // Whatever fails, the others are told to stop.
        let wrote = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for n in 400..2000u64 {
                let (id, version) = ((n % 400) as i64, (n / 400) as i64);
                assert!(update(&st, id, &vector(id, version)).unwrap());
                last.store(n, Ordering::SeqCst);
                find(n);
            }
        }));
        stop.store(true, Ordering::SeqCst);
        wrote.unwrap();
    });
    for id in 0..400 {
        rows.insert(id, vector(id, 4));
    }
    answers(&st, &rows);
    agrees(&st);
    vacuum(&st);
    answers(&st, &rows);
    let check = st.check_vector_index("d", "c", "v_ix").unwrap();
    assert!(check.kept > 100, "{check:?}");
    assert_eq!(agrees(&st), 400);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_graph_larger_than_its_memory_is_finished_on_disk() {
    let (home, st) = scratch_store();
    let mut rows = Rows::new();
    insert(&st, &mut rows, 0..3000);
    for threads in [1, 3] {
        let outgrown = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = outgrown.clone();
        let asked = std::cell::Cell::new(false);
        let how = VectorBuild {
            memory: 300_000,
            threads,
            outgrown: Box::new(move |n| {
                assert!(!asked.replace(true), "asked twice");
                seen.set(n)
            }),
            go_on: Box::new(|_| true),
        };
        with_vector_build(how, || create(&st, doc! {}));
        assert!((100..2900).contains(&outgrown.get()), "{}", outgrown.get());
        assert_eq!(agrees(&st), 3000);
        answers(&st, &rows);
        assert!(st.drop_index("d", "c", "v_ix").unwrap());
    }
    // One stopped leaves nothing.
    let how = VectorBuild {
        memory: 300_000,
        threads: 2,
        outgrown: Box::new(|_| {}),
        go_on: Box::new(|n| n < 1000),
    };
    let options = doc! {VECTOR_OPT: index(8, 64).option()};
    let stopped = with_vector_build(how, || {
        st.create_index("d", "c", "v_ix", &doc! {"v": "hnsw"}, &options)
    });
    assert!(stopped.is_err());
    assert!(st
        .vector_search("d", "c", "v_ix", &bytes(&vector(0, 0)), 40, &mut |_| true)
        .is_err());
    create(&st, doc! {});
    assert_eq!(agrees(&st), 3000);
    drop(st);
    std::fs::remove_dir_all(&home).unwrap();
}

/// A process killed at any moment after the index was built, and while it
/// writes and vacuums: every committed row has its entry, and every answer
/// is a row as it was committed.
#[test]
fn a_kill_leaves_the_index_and_its_rows_in_step() {
    const CHILD: &str = "SECANTUS_VECTOR_KILL_CHILD";
    if let Ok(arg) = std::env::var(CHILD) {
        let (stop_at, home) = arg.split_once(':').unwrap();
        let stop_at: u64 = stop_at.parse().unwrap();
        let st = open(Path::new(home));
        let mut rows = Rows::new();
        insert(&st, &mut rows, 0..500);
        let mut txn = st.begin_user_transaction().unwrap();
        st.with_user_transaction(&mut txn, || create(&st, doc! {}))
            .unwrap();
        st.commit_user_transaction(&mut txn).unwrap();
        // The commit reaches the journal; nothing else is made to.
        st.flush_journal().unwrap();
        if stop_at == 0 {
            self_kill::kill_self();
        }
        std::thread::scope(|s| {
            s.spawn(|| loop {
                vacuum(&st);
            });
            for w in 0..3i64 {
                let st = &st;
                s.spawn(move || {
                    for n in 0..i64::MAX {
                        let i = (n * 17 % 160) * 3 + w;
                        let mut txn = st.begin_user_transaction().unwrap();
                        st.with_user_transaction(&mut txn, || {
                            update(st, i, &vector(i, n % 5)).unwrap();
                            let d = doc! {"_id": 1000 + n * 3 + w, "v": bson_of(&vector(n, w))};
                            st.insert("d", "c", vec![enc(&d)], true).unwrap();
                        })
                        .unwrap();
                        st.commit_user_transaction(&mut txn).unwrap();
                    }
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(stop_at));
            self_kill::kill_self();
        });
    }
    for stop_at in [0, 150, 400, 900] {
        let home = temp_home();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_kill_leaves_the_index_and_its_rows_in_step",
                "--test-threads=1",
            ])
            .env(CHILD, format!("{stop_at}:{}", home.to_str().unwrap()))
            .status()
            .unwrap();
        assert!(self_kill::was_killed(&status), "{status:?}");
        let st = open(&home);
        let rows: Rows = st
            .find_matching("d", "c", &doc! {})
            .unwrap()
            .iter()
            .map(|b| read_row(b))
            .collect();
        assert!(rows.len() >= 500);
        agrees(&st);
        answers(&st, &rows);
        vacuum(&st);
        assert_eq!(agrees(&st), rows.len() as u64);
        answers(&st, &rows);
        drop(st);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
