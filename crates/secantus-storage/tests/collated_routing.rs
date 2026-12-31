//! A query under a collation reads an index keyed by that same collation
//! (RM-094), as mongod's planner does, and no other: an index of plain value
//! keys, or one keyed by another collation, cannot bound its strings. Every
//! answer here is checked against the scan's, since a read narrower than the
//! collation's equality is silent data loss.

use bson::{doc, Document};
use secantus_core::collation::{self, Collation};
use secantus_storage::vars::Vars;
use secantus_storage::{RouterAccess, Storage};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_home() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("secantus-collroute-{}-{}", std::process::id(), n));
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

fn en(strength: i32) -> Collation {
    collation::parse(&doc! {"locale": "en", "strength": strength}).unwrap()
}

fn seed(st: &Storage) {
    let names = [
        "abc", "ABC", "Abd", "abd", "b", "B", "ä", "a", "A", "zz", "Zz", "",
    ];
    for (i, n) in names.iter().enumerate() {
        let d = doc! {"_id": i as i32, "name": *n, "n": i as i32};
        st.insert_one("app", "c", &bson::to_vec(&d).unwrap())
            .unwrap();
    }
    st.insert_one(
        "app",
        "c",
        &bson::to_vec(&doc! {"_id": 100, "name": 5, "n": 100}).unwrap(),
    )
    .unwrap();
}

fn ids(
    st: &Storage,
    filter: &Document,
    sort: Option<&Document>,
    c: Option<&Collation>,
) -> Vec<i32> {
    let out = st
        .find_matching_with("app", "c", filter, sort, None, c, &Vars::new())
        .unwrap();
    let mut ids: Vec<i32> = out
        .iter()
        .map(|b| {
            bson::from_slice::<Document>(b)
                .unwrap()
                .get_i32("_id")
                .unwrap()
        })
        .collect();
    if sort.is_none() {
        ids.sort();
    }
    ids
}

/// The ids a full scan matches, under the collation, in natural order.
fn scanned(st: &Storage, filter: &Document, c: &Collation) -> Vec<i32> {
    let all = st
        .find_matching_with("app", "c", &doc! {}, None, None, None, &Vars::new())
        .unwrap();
    let mut out = Vec::new();
    for b in all {
        let d: Document = bson::from_slice(&b).unwrap();
        if secantus_core::query::matches(&d, filter, &Vars::new(), Some(c)).unwrap() {
            out.push(d.get_i32("_id").unwrap());
        }
    }
    out.sort();
    out
}

#[test]
fn a_collated_query_reads_the_index_with_its_collation() {
    with_db(|st| {
        st.create_index(
            "app",
            "c",
            "name_1",
            &doc! {"name": 1},
            &doc! {"collation": {"locale": "en", "strength": 2}},
        )
        .unwrap();
        seed(st);
        let c = en(2);
        let f = doc! {"name": "abc"};
        assert_eq!(
            st.router_access_collated("app", "c", &f, Some(&c)).unwrap(),
            RouterAccess::Index {
                name: "name_1".into(),
                in_order: true
            }
        );
        assert_eq!(ids(st, &f, None, Some(&c)), vec![0, 1]);
        // With no collation, or another one, the index's keys bound nothing.
        assert_eq!(
            st.router_access("app", "c", &f).unwrap(),
            RouterAccess::Collection
        );
        assert_eq!(
            st.router_access_collated("app", "c", &f, Some(&en(1)))
                .unwrap(),
            RouterAccess::Collection
        );
        assert_eq!(ids(st, &f, None, None), vec![0]);
    });
}

#[test]
fn a_plain_index_is_not_read_under_a_collation() {
    with_db(|st| {
        st.create_index("app", "c", "name_1", &doc! {"name": 1}, &doc! {})
            .unwrap();
        seed(st);
        let c = en(2);
        let f = doc! {"name": "abc"};
        assert_eq!(
            st.router_access_collated("app", "c", &f, Some(&c)).unwrap(),
            RouterAccess::Collection
        );
        assert_eq!(ids(st, &f, None, Some(&c)), vec![0, 1]);
    });
}

#[test]
fn collated_reads_find_what_the_scan_finds() {
    with_db(|st| {
        st.create_index(
            "app",
            "c",
            "name_1",
            &doc! {"name": 1},
            &doc! {"collation": {"locale": "en", "strength": 2}},
        )
        .unwrap();
        seed(st);
        let c = en(2);
        let filters = [
            doc! {"name": "ABD"},
            doc! {"name": {"$in": ["b", "ZZ", "q"]}},
            // Plain order puts "B" before "a"; the collation does not.
            doc! {"name": {"$gt": "a", "$lt": "B"}},
            doc! {"name": {"$gte": "A", "$lte": "abd"}},
            doc! {"name": {"$lt": "b"}},
            doc! {"name": {"$gt": "Z"}},
            doc! {"name": {"$ne": "abc"}},
            doc! {"name": {"$regex": "^ab"}},
            doc! {"name": {"$regex": "^AB", "$options": "i"}},
            doc! {"name": 5},
            doc! {"name": {"$gte": 0}},
            doc! {"name": ""},
            doc! {"_id": 1, "name": "ABC"},
            doc! {"$or": [{"name": "b"}, {"name": "zZ"}]},
        ];
        for f in &filters {
            assert_eq!(ids(st, f, None, Some(&c)), scanned(st, f, &c), "{f}");
        }
    });
}

#[test]
fn an_id_equality_under_a_collation_matches_by_the_collation() {
    with_db(|st| {
        for (i, s) in ["k", "K"].iter().enumerate() {
            st.insert_one(
                "app",
                "c",
                &bson::to_vec(&doc! {"_id": *s, "n": i as i32}).unwrap(),
            )
            .unwrap();
        }
        let c = en(2);
        let out = st
            .find_matching_with(
                "app",
                "c",
                &doc! {"_id": "k"},
                None,
                None,
                Some(&c),
                &Vars::new(),
            )
            .unwrap();
        assert_eq!(out.len(), 2);
    });
}

#[test]
fn a_collated_sort_walks_the_collated_index_in_its_order() {
    with_db(|st| {
        st.create_index(
            "app",
            "c",
            "name_1",
            &doc! {"name": 1},
            &doc! {"collation": {"locale": "en", "strength": 3}},
        )
        .unwrap();
        seed(st);
        let c = en(3);
        for dir in [1, -1] {
            let sort = doc! {"name": dir};
            let f = doc! {"name": {"$type": "string"}};
            let got = ids(st, &f, Some(&sort), Some(&c));
            let mut want: Vec<(Vec<u8>, i32)> = scanned(st, &f, &c)
                .into_iter()
                .map(|id| {
                    let all = st
                        .find_matching_with(
                            "app",
                            "c",
                            &doc! {"_id": id},
                            None,
                            None,
                            None,
                            &Vars::new(),
                        )
                        .unwrap();
                    let d: Document = bson::from_slice(&all[0]).unwrap();
                    (collation::sort_key(d.get_str("name").unwrap(), &c), id)
                })
                .collect();
            want.sort();
            if dir == -1 {
                want.reverse();
            }
            let want_names: Vec<Vec<u8>> = want.iter().map(|(k, _)| k.clone()).collect();
            let got_names: Vec<Vec<u8>> = got
                .iter()
                .map(|id| want.iter().find(|(_, i)| i == id).unwrap().0.clone())
                .collect();
            assert_eq!(got_names, want_names, "sort {dir}");
        }
    });
}

#[test]
fn a_compound_collated_index_finds_what_the_scan_finds() {
    with_db(|st| {
        st.create_index(
            "app",
            "c",
            "name_1_n_-1",
            &doc! {"name": 1, "n": -1},
            &doc! {"collation": {"locale": "en", "strength": 1}},
        )
        .unwrap();
        seed(st);
        let c = en(1);
        let filters = [
            doc! {"name": "abc", "n": {"$gte": 1}},
            doc! {"name": {"$in": ["a", "ABD"]}, "n": {"$lt": 8}},
            doc! {"name": "a"},
            doc! {"name": {"$gt": "a", "$lte": "b"}},
            doc! {"$and": [{"name": "zz"}, {"n": {"$ne": 9}}]},
        ];
        for f in &filters {
            assert_eq!(ids(st, f, None, Some(&c)), scanned(st, f, &c), "{f}");
        }
        assert!(matches!(
            st.router_access_collated("app", "c", &filters[0], Some(&c))
                .unwrap(),
            RouterAccess::Index { .. }
        ));
    });
}

#[test]
fn a_numeric_ordering_index_is_read_in_numeric_order() {
    with_db(|st| {
        let spec = doc! {"locale": "en", "numericOrdering": true};
        st.create_index(
            "app",
            "c",
            "v_1",
            &doc! {"v": 1},
            &doc! {"collation": spec.clone()},
        )
        .unwrap();
        for (i, v) in ["10", "9", "100", "2", "a10", "a9", "-5", "010"]
            .iter()
            .enumerate()
        {
            st.insert_one(
                "app",
                "c",
                &bson::to_vec(&doc! {"_id": i as i32, "v": *v}).unwrap(),
            )
            .unwrap();
        }
        let c = collation::parse(&spec).unwrap();
        let f = doc! {"v": {"$gt": "9", "$lte": "100"}};
        assert_eq!(
            st.router_access_collated("app", "c", &f, Some(&c)).unwrap(),
            RouterAccess::Index {
                name: "v_1".into(),
                in_order: true
            }
        );
        let got = st
            .find_matching_with("app", "c", &f, None, None, Some(&c), &Vars::new())
            .unwrap();
        let mut vs: Vec<String> = got
            .iter()
            .map(|b| {
                bson::from_slice::<Document>(b)
                    .unwrap()
                    .get_str("v")
                    .unwrap()
                    .to_string()
            })
            .collect();
        vs.sort();
        assert_eq!(vs, ["010", "10", "100"]);
        // mongod 8.2.11's order, measured (`find().sort({v: 1})` and `-1`
        // under the collation): "10" before "010", and the descending sort
        // is its exact reverse.
        let asc = ["-5", "2", "9", "10", "010", "100", "a9", "a10"];
        for dir in [1, -1] {
            let sorted = st
                .find_matching_with(
                    "app",
                    "c",
                    &doc! {"v": {"$type": "string"}},
                    Some(&doc! {"v": dir}),
                    None,
                    Some(&c),
                    &Vars::new(),
                )
                .unwrap();
            let order: Vec<String> = sorted
                .iter()
                .map(|b| {
                    bson::from_slice::<Document>(b)
                        .unwrap()
                        .get_str("v")
                        .unwrap()
                        .to_string()
                })
                .collect();
            let mut want: Vec<&str> = asc.to_vec();
            if dir == -1 {
                want.reverse();
            }
            assert_eq!(order, want, "sort {dir}");
        }
    });
}

#[test]
fn counts_updates_and_deletes_under_a_collation_reach_every_match() {
    with_db(|st| {
        st.create_index(
            "app",
            "c",
            "name_1",
            &doc! {"name": 1},
            &doc! {"collation": {"locale": "en", "strength": 2}},
        )
        .unwrap();
        seed(st);
        let c = en(2);
        let f = doc! {"name": {"$in": ["abc", "abd"]}};
        let want = scanned(st, &f, &c);
        assert_eq!(want.len(), 4);
        assert_eq!(st.count_matching("app", "c", &f, Some(&c)).unwrap(), 4);
        // Moving each key to a later one (multi) changes every match once.
        let out = st
            .update_matching(
                "app",
                "c",
                &f,
                &doc! {"$set": {"name": "zzz"}},
                true,
                false,
                &[],
                &Vars::new(),
                Some(&c),
                None,
                false,
            )
            .unwrap();
        assert_eq!((out.matched, out.modified), (4, 4));
        let g = doc! {"name": "ZZZ"};
        assert_eq!(scanned(st, &g, &c).len(), 4);
        assert_eq!(
            st.delete_matching("app", "c", &g, 0, &Vars::new(), Some(&c))
                .unwrap(),
            4
        );
        assert_eq!(st.count_matching("app", "c", &g, Some(&c)).unwrap(), 0);
    });
}

#[test]
fn a_hashed_collated_index_hashes_the_collation_key() {
    with_db(|st| {
        st.create_index(
            "app",
            "c",
            "name_hashed",
            &doc! {"name": "hashed"},
            &doc! {"collation": {"locale": "en", "strength": 2}},
        )
        .unwrap();
        seed(st);
        let c = en(2);
        for f in [
            doc! {"name": "abc"},
            doc! {"name": {"$in": ["ABD", "zZ"]}},
            doc! {"name": {"$eq": "B"}},
        ] {
            assert_eq!(ids(st, &f, None, Some(&c)), scanned(st, &f, &c), "{f}");
        }
    });
}

#[test]
fn an_in_under_a_collation_walks_its_values_in_collation_order() {
    with_db(|st| {
        st.create_index(
            "app",
            "c",
            "name_-1",
            &doc! {"name": -1},
            &doc! {"collation": {"locale": "en", "strength": 2}},
        )
        .unwrap();
        seed(st);
        let c = en(2);
        // Plain order is "B" < "a" < "abc"; the collation's is a < abc < b.
        let f = doc! {"name": {"$in": ["B", "a", "ABC"]}};
        let got = st
            .find_matching_with(
                "app",
                "c",
                &f,
                Some(&doc! {"name": -1}),
                None,
                Some(&c),
                &Vars::new(),
            )
            .unwrap();
        assert_eq!(got.len(), scanned(st, &f, &c).len());
        let keys: Vec<Vec<u8>> = got
            .iter()
            .map(|b| {
                collation::sort_key(
                    bson::from_slice::<Document>(b)
                        .unwrap()
                        .get_str("name")
                        .unwrap(),
                    &c,
                )
            })
            .collect();
        let mut sorted = keys.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(keys, sorted);
    });
}

/// The ids `find_matching_with` returns for a hinted read, as it orders them.
fn hinted(st: &Storage, index: &str, sort: Option<&Document>, c: Option<&Collation>) -> Vec<i32> {
    st.find_matching_with(
        "app",
        "c",
        &doc! {},
        sort,
        Some(&secantus_storage::Hint::Name(index.into())),
        c,
        &Vars::new(),
    )
    .unwrap()
    .iter()
    .map(|b| {
        bson::from_slice::<Document>(b)
            .unwrap()
            .get_i32("_id")
            .unwrap()
    })
    .collect()
}

#[test]
fn a_hinted_index_is_walked_whatever_collation_either_has() {
    for (keys, asked) in [(true, true), (true, false), (false, true), (false, false)] {
        with_db(|st| {
            let options = if keys {
                doc! {"sparse": true, "collation": {"locale": "en", "strength": 2}}
            } else {
                doc! {"sparse": true}
            };
            st.create_index("app", "c", "name_1", &doc! {"name": 1}, &options)
                .unwrap();
            for (i, name) in ["b", "C", "B", "a"].iter().enumerate() {
                let d = doc! {"_id": i as i32, "name": *name};
                st.insert_one("app", "c", &bson::to_vec(&d).unwrap())
                    .unwrap();
            }
            st.insert_one("app", "c", &bson::to_vec(&doc! {"_id": 9}).unwrap())
                .unwrap();
            let en = en(2);
            let c = asked.then_some(&en);
            // The index's own order, without the document it does not hold.
            let walked = if keys {
                vec![3, 0, 2, 1]
            } else {
                vec![2, 1, 3, 0]
            };
            assert_eq!(hinted(st, "name_1", None, c), walked, "{keys} {asked}");
            // A sort is the query's collation's, whichever index is read.
            // Names it calls equal stay in the order the index gave them.
            let sorted = match (keys, asked) {
                (true, true) => vec![3, 0, 2, 1],
                (false, true) => vec![3, 2, 0, 1],
                (_, false) => vec![2, 1, 3, 0],
            };
            assert_eq!(
                hinted(st, "name_1", Some(&doc! {"name": 1}), c),
                sorted,
                "{keys} {asked}"
            );
        });
    }
}

#[test]
fn a_descending_collated_index_is_walked_in_its_collations_order() {
    with_db(|st| {
        st.create_index(
            "app",
            "c",
            "name_-1",
            &doc! {"name": -1},
            &doc! {"collation": {"locale": "en", "strength": 2}},
        )
        .unwrap();
        for (i, name) in ["b", "Ba", "B", "a", "C"].iter().enumerate() {
            let d = doc! {"_id": i as i32, "name": *name};
            st.insert_one("app", "c", &bson::to_vec(&d).unwrap())
                .unwrap();
        }
        assert_eq!(hinted(st, "name_-1", None, None), vec![4, 1, 0, 2, 3]);
    });
}
