use super::*;
use bson::oid::ObjectId;
use bson::{doc, Binary, Decimal128, JavaScriptCodeWithScope, Regex, Timestamp};

fn d(old: Document, new: Document) -> Document {
    describe(&old, &new, &Plain)
}

fn bytes_of(value: &Bson) -> Vec<u8> {
    crate::bsondoc::to_vec(&doc! { "": value.clone() }).unwrap()
}

/// `depth` containers inside one another around `inside`.
fn nest(depth: usize, arrays: bool, inside: Bson) -> Bson {
    (0..depth).fold(inside, |value, _| {
        if arrays {
            Bson::Array(vec![value])
        } else {
            Bson::Document(doc! { "k": value })
        }
    })
}

mod the_walk {
    use super::*;

    #[test]
    fn moved_fields_are_added_again() {
        let old = doc! { "a": 1, "b": 2, "c": 3 };
        let to = |new| d(old.clone(), new);
        assert_eq!(to(doc! {"b": 2, "c": 3, "a": 1}), doc! {"i": {"a": 1}});
        assert_eq!(
            to(doc! {"c": 3, "a": 1, "b": 2}),
            doc! {"i": {"a": 1, "b": 2}}
        );
        assert_eq!(
            to(doc! {"a": 1, "n": 7, "b": 2, "c": 3}),
            doc! {"i": {"n": 7, "b": 2, "c": 3}}
        );
    }

    #[test]
    fn dropped_late_come_first_then_dropped_early_by_bytes() {
        let old = doc! { "g": 1, "f": 1, "i": 1, "e": 1, "h": 1, "j": 1 };
        let expected = doc! { "d": { "h": false, "j": false, "g": false, "i": false } };
        let got = d(old, doc! { "f": 1, "e": 1 });
        assert_eq!(bytes_of(&got.into()), bytes_of(&expected.into()));
        let got = d(doc! { "é": 1, "z": 1, "": 1, "k": 1 }, doc! { "k": 1 });
        let names: Vec<_> = got.get_document("d").unwrap().keys().cloned().collect();
        assert_eq!(names, ["", "z", "é"]);
    }

    #[test]
    fn the_engine_says_how_names_sort() {
        struct Reversed;
        impl Values for Reversed {
            fn name_bytes<'a>(&self, name: &'a str) -> Cow<'a, [u8]> {
                Cow::Owned(name.bytes().map(|b| !b).collect())
            }
        }
        let got = describe(
            &doc! { "a": 1, "b": 1, "k": 1 },
            &doc! { "k": 1 },
            &Reversed,
        );
        let names: Vec<_> = got.get_document("d").unwrap().keys().cloned().collect();
        assert_eq!(names, ["b", "a"]);
    }

    #[test]
    fn arrays_go_by_position() {
        let long = "x".repeat(50);
        let old = doc! { "k": [&long, 1, 2, 3] };
        assert_eq!(
            d(old.clone(), doc! { "k": [&long, 5] }),
            doc! { "sk": { "a": true, "l": 2, "u1": 5 } }
        );
        assert_eq!(
            d(old, doc! { "k": [&long, 1, 2, 3, {"n": 1}] }),
            doc! { "sk": { "a": true, "u4": {"n": 1} } }
        );
    }
}

mod sameness {
    use super::*;

    fn differ(a: impl Into<Bson>, b: impl Into<Bson>) {
        let (a, b) = (a.into(), b.into());
        for (a, b) in [(&a, &b), (&b, &a)] {
            assert!(!same_bytes(a, b), "{a:?} {b:?}");
            assert!(same_bytes(a, a), "{a:?}");
            // Also one and two levels down.
            let hold = |v: &Bson| doc! { "k": [v.clone()] };
            assert!(!d(hold(a), hold(b)).is_empty());
            assert!(d(hold(a), hold(a)).is_empty());
        }
    }

    #[test]
    fn is_that_of_the_bytes() {
        differ(1, 1_i64);
        differ(1, 1.0);
        differ(0.0, -0.0);
        differ(f64::NAN, -f64::NAN);
        differ(
            f64::from_bits(0x7ff8 << 48),
            f64::from_bits((0x7ff8 << 48) + 1),
        );
        let decimal = |text: &str| text.parse::<Decimal128>().unwrap();
        differ(decimal("1.0"), decimal("1.00"));
        differ("a", Bson::Symbol("a".into()));
        differ(doc! { "q": 1, "r": 1 }, doc! { "r": 1, "q": 1 });
        differ(doc! {}, Bson::Array(vec![]));
        let code = |n: f64| JavaScriptCodeWithScope {
            code: "f".into(),
            scope: doc! { "n": n },
        };
        differ(code(0.0), code(-0.0));
        assert!(same_bytes(&code(f64::NAN).into(), &code(f64::NAN).into()));
    }
}

mod sizes {
    use super::*;

    fn one_of_each() -> Vec<Bson> {
        let json = serde_json::json!({
            "$dbPointer": { "$ref": "db.cöll", "$id": { "$oid": "010101010101010101010101" } }
        });
        let binary = |subtype| Binary {
            subtype,
            bytes: vec![1, 2, 3],
        };
        vec![
            Bson::try_from(json).unwrap(),
            1.5.into(),
            "héllo".into(),
            Bson::Array(vec![1.into(); 101]),
            doc! { "": {}, "é": [], "n": { "m": [[1], "x"] } }.into(),
            true.into(),
            Bson::Null,
            Regex {
                pattern: "a+".into(),
                options: "im".into(),
            }
            .into(),
            Bson::JavaScriptCode("f()".into()),
            JavaScriptCodeWithScope {
                code: "f()".into(),
                scope: doc! { "x": [1] },
            }
            .into(),
            1.into(),
            1_i64.into(),
            Timestamp {
                time: 1,
                increment: 2,
            }
            .into(),
            binary(BinarySubtype::Generic).into(),
            binary(BinarySubtype::BinaryOld).into(),
            binary(BinarySubtype::UserDefined(200)).into(),
            ObjectId::from_bytes([1; 12]).into(),
            bson::DateTime::from_millis(5).into(),
            Bson::Symbol("s".into()),
            "1.0".parse::<Decimal128>().unwrap().into(),
            Bson::Undefined,
            Bson::MaxKey,
            Bson::MinKey,
        ]
    }

    #[test]
    fn are_those_of_the_encoder() {
        for value in one_of_each() {
            assert_eq!(
                size_of(&value, &Plain) + 7,
                bytes_of(&value).len(),
                "{value:?}"
            );
        }
    }

    #[test]
    fn are_carried_up_correctly() {
        let mut old = doc! { "gone": 1, "also": 1, "keep": "x".repeat(400) };
        let mut new = doc! { "keep": "x".repeat(400) };
        for (n, value) in one_of_each().into_iter().enumerate() {
            old.insert(
                format!("k{n}"),
                doc! { "in": ["y".repeat(900), n as i64, 1] },
            );
            new.insert(
                format!("k{n}"),
                doc! { "in": ["y".repeat(900), value.clone()] },
            );
            old.insert(format!("d{n}"), 1);
            new.insert(format!("d{n}"), value.clone());
        }
        new.insert("more", doc! { "a": 1 });
        let (difference, new_size) = compare_documents(&old, &new, 1, &Plain);
        let difference = difference.unwrap();
        let size = difference.size;
        let written = difference.into_document();
        assert_eq!(size, crate::bsondoc::to_vec(&written).unwrap().len());
        assert_eq!(new_size, crate::bsondoc::to_vec(&new).unwrap().len());
        assert!(written.contains_key("sk0"));
    }

    #[test]
    fn a_saving_of_16_bytes_is_needed() {
        let pair = |n| {
            let pad = "f".repeat(n);
            (doc! { "f": &pad, "a": 1 }, doc! { "f": &pad, "a": 2 })
        };
        // The description has 20 bytes, the new document 20 + n.
        let (old, new) = pair(15);
        assert_eq!(how_logged(&old, &new, &Plain), Logged::Whole);
        let (old, new) = pair(16);
        let expected = Logged::Description(doc! { "u": { "a": 2 } });
        assert_eq!(how_logged(&old, &new, &Plain), expected);
    }

    #[test]
    fn a_nested_description_has_to_be_smaller() {
        let change = |n| {
            let pad = "f".repeat(n);
            let (old, new) = (doc! { "f": &pad, "a": 1 }, doc! { "f": &pad, "a": 2 });
            d(doc! { "k": old }, doc! { "k": new })
        };
        assert!(change(0).contains_key("u"));
        assert!(change(1).contains_key("sk"));
    }
}

mod nothing_to_log {
    use super::*;

    #[test]
    fn when_the_stored_bytes_stay() {
        let one = doc! { "_id": 1, "a": { "b": [f64::NAN] } };
        assert_eq!(how_logged(&one, &one, &Plain), Logged::Nothing);
        let emptied = how_logged(&doc! { "_id": 1 }, &doc! {}, &Plain);
        assert_eq!(emptied, Logged::Nothing);
        assert_eq!(how_logged(&doc! {}, &doc! {}, &Plain), Logged::Nothing);
        let without_id = how_logged(&one, &doc! { "a": 1 }, &Plain);
        assert_ne!(without_id, Logged::Nothing);
    }
}

mod engine_values {
    use super::*;

    /// Documents with `$raw` stand for a payload of that many bytes.
    struct Raw;
    impl Values for Raw {
        fn payload_len(&self, v: &Bson) -> Option<usize> {
            let len = v.as_document()?.get_i32("$raw").ok()?;
            usize::try_from(len).ok()
        }
    }

    #[test]
    fn are_never_taken_apart() {
        let pad = "p".repeat(200);
        let old = doc! { "k": { "$raw": 3, "pad": &pad, "x": 1 } };
        let new = doc! { "k": { "$raw": 3, "pad": &pad, "x": 2 } };
        assert_eq!(describe(&old, &new, &Raw), doc! { "u": new.clone() });
        assert!(describe(&old, &old, &Raw).is_empty());
        assert!(describe(&old, &new, &Plain).contains_key("sk"));
    }

    #[test]
    fn count_with_their_real_size() {
        let change = |raw: i32| {
            let new = doc! { "k": { "$raw": raw }, "a": 2 };
            how_logged(&doc! { "k": { "$raw": raw }, "a": 1 }, &new, &Raw)
        };
        // The new document has 15 bytes and the payload, the description 20.
        assert_eq!(change(20), Logged::Whole);
        assert_ne!(change(21), Logged::Whole);
    }
}

mod deep {
    use super::*;

    #[test]
    fn values_are_handled_on_a_small_stack() {
        let small = std::thread::Builder::new().stack_size(2 << 20);
        let run = || {
            for arrays in [false, true] {
                for depth in [1, 100, 178, 248, 249, 250, 251, 400] {
                    let value = |x: &str| {
                        let inside = doc! { "pad": "p".repeat(4000), "x": x };
                        doc! { "k": nest(depth, arrays, inside.into()) }
                    };
                    let (old, new) = (value("1"), value("2"));
                    assert!(describe(&old, &old, &Plain).is_empty());
                    let got = describe(&old, &new, &Plain);
                    // Past the limit the innermost part is written with its padding.
                    // (The crate's encoder would need more stack than this module.)
                    let event = event_fields(&got).unwrap();
                    let size = size_of(&got.into(), &Plain);
                    assert_eq!(size < 4000, depth <= 248, "{depth} {size}");
                    assert_eq!(event.get_document("updatedFields").unwrap().len(), 1);
                }
            }
        };
        small.spawn(run).unwrap().join().unwrap();
    }

    #[test]
    fn descriptions_past_the_limit_are_refused() {
        let nested = |depth| {
            let inside = doc! { "u": { "a": 1 } };
            (0..depth).fold(inside, |d, _| doc! { "sk": d })
        };
        assert!(event_fields(&nested(249)).is_some());
        assert!(event_fields(&nested(250)).is_none());
    }
}

mod events {
    use super::*;

    #[test]
    fn name_every_path() {
        let got = event_fields(&doc! {
            "d": { "gone": false },
            "u": { "1": 1 },
            "i": { "x.y": 2 },
            "sk": { "s0": { "a": true, "l": 2, "u1": 3 } },
            "s": { "u": { "01": 4 } },
        });
        let expected = doc! {
            "updatedFields": { "1": 1, "x.y": 2, "k.0.1": 3, ".01": 4 },
            "removedFields": ["gone"],
            "truncatedArrays": [{ "field": "k.0", "newSize": 2 }],
            "disambiguatedPaths": {
                "x.y": ["x.y"], "k.0": ["k", "0"], "k.0.1": ["k", "0", 1],
            },
        };
        assert_eq!(got, Some(expected));
    }

    #[test]
    fn keep_the_last_of_two_values_for_one_text() {
        let got = event_fields(&doc! { "u": { "a.b": 1, "c": 2 }, "sa": { "u": { "b": 3 } } });
        let updated = got.unwrap().get_document("updatedFields").unwrap().clone();
        assert_eq!(updated, doc! { "a.b": 3, "c": 2 });
        let got = event_fields(&doc! { "d": { "a.b": false }, "sa": { "d": { "b": false } } });
        let removed = got.unwrap().get_array("removedFields").unwrap().clone();
        assert_eq!(removed, ["a.b".into(), "a.b".into()]);
    }

    #[test]
    fn need_a_description() {
        for not_one in [
            doc! { "u": 1 },
            doc! { "x": {} },
            doc! { "": {} },
            doc! { "a": true, "u0": 1 },
            doc! { "i": {}, "u": {} },
            doc! { "sk": { "u": {} }, "d": {} },
            doc! { "sk": {} },
            doc! { "sk": { "a": 1 } },
            doc! { "sk": { "a": true, "l": 1_i64 } },
            doc! { "sk": { "a": true, "u0": 1, "l": 1 } },
            doc! { "sk": { "a": true, "u+1": 1 } },
            doc! { "sk": { "a": true, "u": 1 } },
            doc! { "sk": { "a": true, "é1": 1 } },
            doc! { "sk": { "a": true, "u99999999999": 1 } },
            doc! { "sk": { "a": true, "s0": 1 } },
        ] {
            assert_eq!(event_fields(&not_one), None, "{not_one}");
        }
        assert!(event_fields(&doc! {}).is_some());
    }
}
