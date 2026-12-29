//! The first rows in an indexed field's order are read off the index and are
//! the ones a sort of the whole collection gives (`Storage::first_by_index`):
//! `order by ts desc limit 5` over 60,000 rows took 190 ms. Against real
//! WiredTiger.

use bson::{doc, Bson, Document};
use secantus_core::order::{set_thread_bindata_order, BinDataOrder};
use secantus_storage::first_rows::{FirstRows, KeyClass, NullKeys};
use secantus_storage::Storage;

const N: i64 = 900;

fn rows(nulls: bool) -> Vec<Document> {
    (0..N)
        .map(|i| {
            let n = (i * 7) % N;
            let v = |b: Bson| if nulls && n % 9 == 0 { Bson::Null } else { b };
            doc! {
                "_id": n,
                "n": v(Bson::Int64(n / 3)),
                "s": v(Bson::String(format!("k{:04}", n / 2))),
                "t": v(Bson::DateTime(bson::DateTime::from_millis(n * 500 - 9000))),
                "x": n % 4,
            }
        })
        .collect()
}

fn store(nulls: bool, dir: i32) -> (tempfile::TempDir, Storage, Vec<Document>) {
    let home = tempfile::tempdir().unwrap();
    let st = Storage::open(home.path().to_str().unwrap()).unwrap();
    let docs = rows(nulls);
    let raw = docs.iter().map(|d| bson::to_vec(d).unwrap()).collect();
    st.insert("app", "t", raw, true).unwrap();
    for f in ["n", "s"] {
        st.create_index("app", "t", &format!("i{f}"), &doc! {f: dir}, &doc! {})
            .unwrap();
    }
    st.create_index("app", "t", "it", &doc! {"t": dir, "x": -dir}, &doc! {})
        .unwrap();
    (home, st, docs)
}

fn values(rows: &[Vec<u8>], field: &str) -> Vec<Bson> {
    rows.iter()
        .map(|b| {
            let d: Document = bson::from_slice(b).unwrap();
            d.get(field).cloned().unwrap()
        })
        .collect()
}

fn first(st: &Storage, ask: FirstRows<'_>) -> Option<Vec<Vec<u8>>> {
    Some(st.first_by_index("app", "t", ask).unwrap()?.1)
}

/// The rows a sort gives: `want` of them and every tie of the last.
fn sorted(docs: &[Document], ask: &FirstRows<'_>) -> Vec<Bson> {
    let mut kept: Vec<Bson> = docs
        .iter()
        .filter(|d| {
            secantus_core::query::matches(d, ask.filter, &secantus_core::vars::Vars::new(), None)
                .unwrap()
        })
        .map(|d| d.get(ask.field).cloned().unwrap_or(Bson::Null))
        .filter(|v| ask.nulls != NullKeys::None || *v != Bson::Null)
        .collect();
    let key = |v: &Bson| match v {
        Bson::Null => String::new(),
        Bson::Int64(n) => format!("{:020}", n + 1_000_000),
        Bson::DateTime(t) => format!("{:020}", t.timestamp_millis() + 1_000_000),
        v => v.to_string(),
    };
    let null_rank = |v: &Bson| match (v, ask.nulls) {
        (Bson::Null, NullKeys::First) => 0,
        (Bson::Null, _) => 2,
        _ => 1,
    };
    kept.sort_by(|a, b| {
        null_rank(a).cmp(&null_rank(b)).then(if ask.descending {
            key(b).cmp(&key(a))
        } else {
            key(a).cmp(&key(b))
        })
    });
    let mut end = ask.want.min(kept.len());
    while ask.ties && end > 0 && end < kept.len() && kept[end] == kept[end - 1] {
        end += 1;
    }
    kept.truncate(end);
    kept
}

#[test]
fn the_first_rows_off_an_index_are_a_sorts() {
    set_thread_bindata_order(BinDataOrder::Bytes);
    let mut read = 0;
    for nulls in [false, true] {
        for dir in [1, -1] {
            let (_home, st, docs) = store(nulls, dir);
            for (field, class) in [
                ("n", KeyClass::Number),
                ("s", KeyClass::Text),
                ("t", KeyClass::Instant),
                ("_id", KeyClass::Number),
            ] {
                for descending in [false, true] {
                    for null_keys in [NullKeys::None, NullKeys::First, NullKeys::Last] {
                        for filter in [doc! {}, doc! {"x": 2}, doc! {"x": 9}] {
                            for want in [1, 5, 850, 5000] {
                                let ask = FirstRows {
                                    field,
                                    class,
                                    descending,
                                    nulls: null_keys,
                                    want,
                                    ties: true,
                                    filter: &filter,
                                    budget: 100_000,
                                };
                                let got = first(&st, ask);
                                let got = got.unwrap_or_else(|| panic!("a sort: {ask:?}"));
                                read += 1;
                                assert_eq!(
                                    values(&got, field),
                                    sorted(&docs, &ask),
                                    "dir {dir} {ask:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(read, 2 * 2 * 4 * 2 * 3 * 3 * 4);
}

#[test]
fn a_bound_starts_the_walk_and_the_budget_ends_it() {
    set_thread_bindata_order(BinDataOrder::Bytes);
    for dir in [1, -1] {
        let (_home, st, docs) = store(true, dir);
        for (filter, within) in [
            (doc! {"n": {"$lt": 200_i64}}, true),
            (doc! {"n": {"$gte": 200_i64}}, true),
            (
                doc! {"$or": [{"n": {"$gt": 100_i64}}, {"n": "infinity"}], "n": {"$lte": 102_i64}},
                true,
            ),
            (
                doc! {"$or": [{"n": {"$gt": 290_i64}}, {"n": Bson::Null}]},
                true,
            ),
            (doc! {"n": {"$gte": 100_i64}, "x": 9}, false),
        ] {
            for descending in [false, true] {
                for nulls in [NullKeys::None, NullKeys::First, NullKeys::Last] {
                    let ask = FirstRows {
                        field: "n",
                        class: KeyClass::Number,
                        descending,
                        nulls,
                        want: 7,
                        ties: false,
                        filter: &filter,
                        budget: 20,
                    };
                    let got = first(&st, ask);
                    assert_eq!(got.is_some(), within, "{ask:?}");
                    if let Some(got) = got {
                        assert_eq!(values(&got, "n"), sorted(&docs, &ask), "{ask:?}");
                    }
                }
            }
        }
    }
    set_thread_bindata_order(BinDataOrder::Mongod);
}

#[test]
fn a_value_before_the_field_is_the_stretch_it_is_read_in() {
    set_thread_bindata_order(BinDataOrder::Bytes);
    let home = tempfile::tempdir().unwrap();
    let st = Storage::open(home.path().to_str().unwrap()).unwrap();
    let docs: Vec<Document> = (0..800_i64)
        .map(|i| {
            let n = (i * 7) % 800;
            let at = if n % 11 == 0 {
                Bson::Null
            } else {
                Bson::Int64(n / 5)
            };
            doc! {"_id": {"a": n % 4, "b": n}, "u": n % 4, "at": at}
        })
        .collect();
    let raw = docs.iter().map(|d| bson::to_vec(d).unwrap()).collect();
    st.insert("app", "t", raw, true).unwrap();
    st.create_index("app", "t", "i", &doc! {"u": 1, "at": -1}, &doc! {})
        .unwrap();
    // A UNIQUE constraint's: no row with a NULL in either.
    let some = |f: &str| doc! {f: {"$ne": Bson::Null}};
    st.create_index(
        "app",
        "t",
        "p",
        &doc! {"at": 1, "u": 1},
        &doc! {"partialFilterExpression": {"$and": [some("at"), some("u")]}},
    )
    .unwrap();
    let flat = |field: &str| -> Vec<Document> {
        docs.iter()
            .map(|d| {
                let id = d.get_document("_id").unwrap();
                let mut d = d.clone();
                d.insert("_id.a", id.get("a").unwrap().clone());
                d.insert("_id.b", id.get("b").unwrap().clone());
                let v = d.get(field).unwrap().clone();
                d.insert(field, v);
                d
            })
            .collect()
    };
    for (field, filter, read) in [
        ("at", doc! {"u": 3_i64}, true),
        ("_id.b", doc! {"_id.a": 2_i64}, true),
        ("_id.a", doc! {}, true),
        ("_id.b", doc! {}, false),
        ("_id.b", doc! {"_id.a": {"$gt": 1_i64}}, false),
        ("at", doc! {}, false),
    ] {
        for descending in [false, true] {
            for nulls in [NullKeys::First, NullKeys::Last] {
                let ask = FirstRows {
                    field,
                    class: KeyClass::Number,
                    descending,
                    nulls,
                    want: 6,
                    ties: true,
                    filter: &filter,
                    budget: 220,
                };
                let got = first(&st, ask);
                assert_eq!(got.is_some(), read, "{ask:?}");
                let Some(got) = got else { continue };
                let got: Vec<Bson> = got
                    .iter()
                    .map(|b| {
                        let d: Document = bson::from_slice(b).unwrap();
                        match field.strip_prefix("_id.") {
                            Some(m) => d.get_document("_id").unwrap().get(m).cloned().unwrap(),
                            None => d.get(field).cloned().unwrap(),
                        }
                    })
                    .collect();
                assert_eq!(got, sorted(&flat(field), &ask), "{ask:?}");
            }
        }
    }
    // Without the NULLs the partial index holds every row.
    let ask = FirstRows {
        field: "at",
        class: KeyClass::Number,
        descending: true,
        nulls: NullKeys::None,
        want: 6,
        ties: true,
        filter: &doc! {},
        budget: 220,
    };
    assert!(first(&st, ask).is_none(), "u may be NULL");
    set_thread_bindata_order(BinDataOrder::Mongod);
}

#[test]
fn a_value_out_of_its_class_is_left_to_a_sort() {
    set_thread_bindata_order(BinDataOrder::Bytes);
    let (_home, st, _) = store(false, 1);
    let ask = FirstRows {
        field: "t",
        class: KeyClass::Instant,
        descending: true,
        nulls: NullKeys::Last,
        want: 3,
        ties: true,
        filter: &doc! {},
        budget: 1000,
    };
    assert_eq!(first(&st, ask).unwrap().len(), 3);
    // `infinity` is stored as text, which BSON sorts below every date.
    st.insert(
        "app",
        "t",
        vec![bson::to_vec(&doc! {"_id": 5000, "t": "infinity"}).unwrap()],
        true,
    )
    .unwrap();
    assert_eq!(first(&st, ask), None);
    let ask = FirstRows {
        field: "x",
        class: KeyClass::Number,
        ..ask
    };
    assert_eq!(first(&st, ask), None);
}
