//! Tests by topic. The recorded keys are in `tests/recorded.rs`.

use super::*;
use bson::spec::BinarySubtype;
use bson::{bson, doc, Binary, DateTime, Decimal128, JavaScriptCodeWithScope, Regex, Timestamp};
use std::cmp::Ordering;

const UP: Directions = Directions::ASCENDING;

fn dec(s: &str) -> Bson {
    Bson::Decimal128(s.parse().unwrap())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn write(values: &[Bson], version: KeyVersion, dirs: Directions) -> (Vec<u8>, Vec<u8>) {
    let mut w = KeyWriter::new(version, dirs);
    values.iter().for_each(|v| w.field(v, &Plain).unwrap());
    w.finish(Edge::Exact)
}

/// Fields and note of one ascending version 2 value.
fn code(v: Bson) -> (String, String) {
    let mut w = KeyWriter::new(KeyVersion::Two, UP);
    w.field(&v, &Plain).unwrap();
    let fields = hex(w.fields());
    (fields, hex(&w.finish(Edge::Exact).1))
}

fn read(key: &[u8], note: &[u8]) -> Result<Vec<Bson>, KeyError> {
    read_fields(key, KeyVersion::Two, UP, note, &Plain)
}

/// Pseudo-random numbers of 31 bits, the same in every run.
fn random_numbers() -> impl FnMut() -> u64 {
    let mut seed = 1u64;
    move || {
        seed = seed.wrapping_mul(6364136223846793005);
        seed = seed.wrapping_add(1442695040888963407);
        seed >> 33
    }
}

/// Write and read back, in both directions, comparing the exact decimals and doubles too.
fn round_trip(v: Bson) {
    for dirs in [UP, Directions::new(&[-1])] {
        let (key, note) = write(std::slice::from_ref(&v), KeyVersion::Two, dirs);
        let back = read_fields(&key, KeyVersion::Two, dirs, &note, &Plain).unwrap();
        assert_eq!(format!("{back:?}"), format!("{:?}", [&v]), "{}", hex(&key));
        assert_eq!(fields_len(&key, KeyVersion::Two, dirs), Ok(key.len()));
    }
}

#[test]
fn numbers_of_the_spec() {
    for (v, key, note) in [
        (bson!(1), "2b02", ""),
        (bson!(1i64), "2b02", "02"),
        (bson!(-1), "27fd", ""),
        (bson!(127), "2bfe", ""),
        (bson!(128), "2c0100", ""),
        (bson!(i64::MIN), "1ff83fffffffffffff", "02"),
        (bson!(1.5), "2b0380000000000000", "01"),
        (bson!(0.1), "2afee6666666666668", "01"),
        (bson!(5e-324), "2a59a0000000000000", "01"),
        (bson!(1e100), "332964935a4b2986fa", "01"),
        (bson!(-0.0), "29", "03"),
        (dec("1.00"), "2b02", "7b"),
        (dec("1.0"), "2b02", "81fb"),
        (dec("1.1"), "2b0319999999999992", "81fb"),
        (dec("0.1"), "2afee6666666666666", "81fb"),
        (
            dec("36028797018963968.5"),
            "32010000000000000100b1a2bc2ec50000",
            "81fb",
        ),
    ] {
        assert_eq!(code(v.clone()), (key.into(), note.into()), "{v}");
        round_trip(v);
    }
}

#[test]
fn decimals_come_back_digit_for_digit() {
    let limits = [
        "9.999999999999999999999999999999999E+6144",
        "1E+6111",
        "1E-6176",
        "0E-6176",
        "-0E+6111",
        "0.000",
        "Infinity",
        "-Infinity",
        "9223372036854775807",
        "9223372036854775808",
        "-9223372036854775808",
        "9007199254740991.5",
        "9007199254740992.5",
        // The largest double, a little below it and above it.
        "1.797693134862315708145274237317043E+308",
        "1.797693134862315708145274237317044E+308",
        // Around 2^-1022 and 2^-1074.
        "2.225073858507201383090232717332404E-308",
        "2.225073858507201383090232717332405E-308",
        "4.940656458412465441765687928682213E-324",
        "4.940656458412465441765687928682214E-324",
        // Around 2^-255.
        "1.727233711018888925077270372560079E-77",
        "1.727233711018888925077270372560080E-77",
    ];
    for s in limits {
        round_trip(dec(s));
    }
    let mut next = random_numbers();
    for _ in 0..20_000 {
        let digits = next() % 34 + 1;
        let coefficient: String = (0..digits)
            .map(|i| char::from(b'0' + (next() % 10).max((i == 0) as u64) as u8))
            .collect();
        let exponent = next() as i64 % 700 - 350;
        round_trip(dec(&format!("{coefficient}E{exponent}")));
    }
}

#[test]
fn every_type_comes_back() {
    let scope = JavaScriptCodeWithScope {
        code: "f\0g".into(),
        scope: doc! {"x": [1, "s"]},
    };
    let regex = Regex {
        pattern: "^a".into(),
        options: "xi".into(),
    };
    for v in [
        Bson::MinKey,
        Bson::MaxKey,
        Bson::Undefined,
        Bson::Null,
        Bson::Boolean(true),
        Bson::Boolean(false),
        bson!("a\0b\0"),
        bson!(""),
        Bson::Symbol("s".into()),
        bson!({"a": {"b": [1, 2.5, []]}, "": {}, "c": true}),
        Bson::Binary(Binary {
            subtype: BinarySubtype::BinaryOld,
            bytes: b"x".to_vec(),
        }),
        Bson::Binary(Binary {
            subtype: BinarySubtype::Generic,
            bytes: vec![7; 255],
        }),
        Bson::ObjectId([9; 12].into()),
        Bson::DateTime(DateTime::MIN),
        Bson::Timestamp(Timestamp {
            time: 1,
            increment: u32::MAX,
        }),
        Bson::RegularExpression(regex),
        Bson::JavaScriptCode("f".into()),
        Bson::JavaScriptCodeWithScope(scope),
    ] {
        round_trip(v);
    }
}

#[test]
fn version_one_numbers() {
    let one = |v: Bson| hex(&write(&[v], KeyVersion::One, UP).0);
    assert_eq!(one(bson!(0.1)), "2a3fb999999999999a04");
    assert_eq!(one(bson!(-0.1)), "28404666666666666504");
    assert_eq!(one(bson!(128.5)), "2c010110000000000004");
    assert_eq!(one(bson!(f64::NEG_INFINITY)), "1f000fffffffffffff04");
    for v in [-0.0f64, 0.0, 1.5, -128.5, 5e-324, 1e300, 4503599627370497.5] {
        let (key, note) = write(&[bson!(v)], KeyVersion::One, UP);
        let back = read_fields(&key, KeyVersion::One, UP, &note, &Plain).unwrap();
        assert_eq!(back[0].as_f64().unwrap().to_bits(), v.to_bits());
    }
}

#[test]
fn version_one_refuses_decimals_at_any_depth() {
    let mut w = KeyWriter::new(KeyVersion::One, UP);
    let err = w.field(&bson!({"a": [dec("1")]}), &Plain).unwrap_err();
    assert_eq!(err, KeyError::DecimalInVersionOne);
    assert_eq!(
        err.to_string(),
        "Index version does not support NumberDecimal"
    );
}

#[test]
fn values_without_a_key() {
    let mut deep = bson!(1);
    for _ in 0..200 {
        deep = Bson::Array(vec![deep]);
    }
    round_trip(deep.clone());
    for v in [
        Bson::Array(vec![deep]),
        bson!({"a\0b": 1}),
        Bson::RegularExpression(Regex {
            pattern: "\0".into(),
            options: String::new(),
        }),
    ] {
        let mut w = KeyWriter::new(KeyVersion::Two, UP);
        let written = w.field(&v, &Plain);
        assert!(matches!(written, Err(KeyError::Unsupported(_))));
    }
}

#[test]
fn hostile_nesting_is_refused() {
    for unit in [&[0x50][..], &[0x46, 0x46, 0x00], &[0xaa, 0x00, 0xaa, 0x00]] {
        let mut key = unit.repeat(100_000);
        key.push(0x04);
        for dirs in [UP, Directions::new(&[-1])] {
            if dirs != UP {
                key.iter_mut().for_each(|b| *b = !*b);
            }
            let read = read_fields(&key, KeyVersion::Two, dirs, &[], &Plain);
            assert!(matches!(read, Err(KeyError::Malformed(_))));
            assert!(fields_len(&key, KeyVersion::Two, dirs).is_err());
        }
    }
}

/// Upper-cases text to compare it, and keeps strings that are not UTF-8 as documents.
struct Engine;

impl Text for Engine {
    fn string_bytes<'a>(&self, v: &'a Bson) -> Option<&'a [u8]> {
        match v {
            Bson::String(s) => Some(s.as_bytes()),
            Bson::Document(d) => d.get_binary_generic("\u{1}raw").ok().map(|b| &b[..]),
            _ => None,
        }
    }
    fn string_value(&self, bytes: Vec<u8>) -> Bson {
        match String::from_utf8(bytes) {
            Ok(s) => s.into(),
            Err(e) => {
                let bytes = e.into_bytes();
                let subtype = BinarySubtype::Generic;
                bson!({"\u{1}raw": Binary { subtype, bytes }})
            }
        }
    }
    fn collate(&self, text: &[u8]) -> Option<Vec<u8>> {
        Some(text.to_ascii_uppercase())
    }
}

#[test]
fn the_engine_supplies_text() {
    let raw = Engine.string_value(vec![0xff, b'a']);
    let mut w = KeyWriter::new(KeyVersion::Two, UP);
    w.field(&raw, &Engine).unwrap();
    w.field(&bson!({"k": ["b"]}), &Engine).unwrap();
    let code = Bson::JavaScriptCode("c".into());
    w.field(&code, &Engine).unwrap();
    assert_eq!(hex(w.fields()), "3cff410046506b00503c42000000a06300");
    let symbol = w.field(&Bson::Symbol("s".into()), &Engine);
    assert!(matches!(symbol, Err(KeyError::Unsupported(_))));
    assert_eq!(class_byte(&raw, &Engine), 0x3c);
    assert_eq!(class_byte(&raw, &Plain), 0x46);

    let key = unhex("3cff4100 04");
    let back = read_fields(&key, KeyVersion::Two, UP, &[], &Engine).unwrap();
    assert_eq!(back, [Engine.string_value(vec![0xff, b'A'])]);
    assert_eq!(read(&key, &[]).unwrap(), [bson!("\u{fffd}A")]);
}

#[test]
fn class_bytes_start_the_code() {
    for v in ladder() {
        let (key, _) = write(std::slice::from_ref(&v), KeyVersion::Two, UP);
        assert_eq!(class_byte(&v, &Plain), key[0], "{v}");
    }
}

#[test]
fn notes_pack_and_split() {
    let strings = |n: usize, last: Bson| {
        let mut items = vec![bson!("s"); n];
        items.push(last);
        write(&[Bson::Array(items)], KeyVersion::Two, UP).1
    };
    let symbol = || Bson::Symbol("s".into());
    assert_eq!(hex(&strings(6, symbol())), "40");
    assert_eq!(hex(&strings(7, symbol())), "8180");
    assert!(strings(1200, bson!("s")).is_empty());
    let mut long = strings(127 * 8, symbol());
    assert_eq!(hex(&long[..5]), "8080000000");
    assert_eq!(long.len(), 5 + 128);
    long.extend([1, 2, 3]);
    assert_eq!(note_len(&long), Ok(133));
    assert_eq!(note_len(&[]), Ok(0));
    assert_eq!(note_len(&[0x7f, 1]), Ok(1));
    for bad in [
        &[0x80][..],
        &[0x80, 1, 0, 0, 0],
        &[0x82, 1],
        &[0x80, 255, 255, 255, 255],
    ] {
        assert!(matches!(note_len(bad), Err(KeyError::Malformed(_))));
    }
}

#[test]
fn a_note_has_to_fit_its_key() {
    let key = unhex("2b02 04");
    assert_eq!(read(&key, &[]).unwrap(), [bson!(1)]);
    // More bits than an int has, a second byte, something after the note.
    for note in [&[0x04][..], &[0x82, 0, 0], &[0x02, 0x02]] {
        assert!(matches!(read(&key, note), Err(KeyError::Malformed(_))));
    }
    // Two strings of which the note covers the first eight bits only.
    let nine = unhex(&("3c00".repeat(9) + "04"));
    assert!(read(&nine, &[0x01]).is_err());
}

#[test]
fn ids_at_the_end() {
    for (id, expected) in [
        (0, "0000"),
        (1, "0008"),
        (1023, "1ff8"),
        (1024, "202001"),
        (262_143, ""),
        (262_144, "40200002"),
        (i64::MAX, "e3ffffffffffffffff"),
    ] {
        let mut w = KeyWriter::new(KeyVersion::Two, UP);
        w.field(&bson!(1), &Plain).unwrap();
        let (key, _) = w.finish_with_number(id).unwrap();
        if !expected.is_empty() {
            assert_eq!(hex(&key[3..]), expected);
        }
        assert_eq!(split_number_id(&key), Ok((&key[..3], id)));
        let mut more = key[3..].to_vec();
        more.push(0xff);
        assert_eq!(read_number_id(&more), Ok((id, key.len() - 3)));
    }
    for len in [1, 127, 128, 255, 16_383, 16_384, 3_000_000] {
        let id = vec![0x81; len];
        let w = KeyWriter::new(KeyVersion::Two, UP);
        let (key, _) = w.finish_with_bytes(&id).unwrap();
        assert_eq!(split_bytes_id(&key), Ok((&key[..1], &id[..])));
    }
    let w = || KeyWriter::new(KeyVersion::Two, UP);
    assert!(w().finish_with_number(-1).is_err());
    assert!(w().finish_with_bytes(&[]).is_err());
}

#[test]
fn damaged_ids() {
    // Empty, cut short, lengths that disagree, longer than needed, over 63 bits, no 04.
    for key in [
        "",
        "00",
        "040009",
        "04200001",
        "04e7ffffffffffffffff",
        "050008",
    ] {
        let split = split_number_id(&unhex(key)).unwrap_err();
        assert!(matches!(split, KeyError::Malformed(_)), "{key}");
    }
    // Empty, only marked groups, length 0, longer than the key, highest group 0, no 04.
    for key in ["", "ffffffffffff", "0400", "04617f", "046101 80", "056101"] {
        let split = split_bytes_id(&unhex(key)).unwrap_err();
        assert!(matches!(split, KeyError::Malformed(_)), "{key}");
    }
}

#[test]
fn edges_surround_the_entries_of_their_fields() {
    let fields = [bson!(5), bson!("x")];
    for dirs in [UP, Directions::new(&[-1, 1]), Directions::new(&[1, -1])] {
        let start = || {
            let mut w = KeyWriter::new(KeyVersion::Two, dirs);
            fields.iter().for_each(|v| w.field(v, &Plain).unwrap());
            w
        };
        let before = start().finish(Edge::Before).0;
        let after = start().finish(Edge::After).0;
        let entry = start().finish_with_number(i64::MAX).unwrap().0;
        assert!(before < entry && entry < after);
        for key in [&before, &after] {
            let back = read_fields(key, KeyVersion::Two, dirs, &[], &Plain).unwrap();
            assert_eq!(back, fields);
        }
    }
}

#[test]
fn the_end_byte_is_optional_and_last() {
    assert_eq!(read(&unhex("2b02"), &[]).unwrap(), [bson!(1)]);
    assert_eq!(read(&[], &[]).unwrap(), []);
    assert!(matches!(
        read(&unhex("2b020400"), &[]),
        Err(KeyError::Malformed(_))
    ));
    assert_eq!(fields_len(&unhex("2b02040008"), KeyVersion::Two, UP), Ok(3));
    assert!(fields_len(&unhex("2b02"), KeyVersion::Two, UP).is_err());
}

#[test]
fn repeated_names_are_not_lost_silently() {
    let key = unhex("46 1e6100 2b02 3c6100 3c7800 00 04");
    assert!(matches!(read(&key, &[]), Err(KeyError::Unsupported(_))));
    assert_eq!(fields_len(&key, KeyVersion::Two, UP), Ok(key.len()));
}

/// Values in strictly ascending order.
fn ladder() -> Vec<Bson> {
    let mut all = vec![Bson::MinKey, Bson::Undefined, Bson::Null, bson!(f64::NAN)];
    let positive = [
        dec("1E-6176"),
        dec("1E-400"),
        dec("4.9E-324"),
        bson!(5e-324),
        dec("5E-324"),
        dec("1E-320"),
        bson!(2.2250738585072014e-308),
        dec("1E-300"),
        dec("1E-78"),
        dec("0.09999999999999999"),
        dec("0.1"),
        bson!(0.1),
        dec("0.1000000000000000055511151231257828"),
        bson!(0.5),
        dec("0.9999999999999999999999999999999999"),
        bson!(1),
        dec("1.000000000000000000000000000000001"),
        dec("1.1"),
        bson!(1.1),
        bson!(1.5),
        dec("1.500000000000000000000000000000001"),
        bson!(2),
        bson!(127),
        bson!(127.5),
        bson!(128),
        dec("9007199254740991.5"),
        bson!(9007199254740992i64),
        dec("9007199254740992.5"),
        bson!(9007199254740993i64),
        bson!(i64::MAX),
        dec("9223372036854775807.5"),
        bson!(9223372036854775808.0),
        dec("9223372036854775809"),
        bson!(1e100),
        bson!(f64::MAX),
        dec("1.8E+308"),
        dec("9E+6144"),
        bson!(f64::INFINITY),
    ];
    let negate = |v: &Bson| match v {
        Bson::Int32(n) => bson!(-n),
        Bson::Int64(n) => bson!(-n),
        Bson::Double(d) => bson!(-d),
        Bson::Decimal128(d) => {
            let mut bytes = d.bytes();
            bytes[15] ^= 0x80;
            Bson::Decimal128(Decimal128::from_bytes(bytes))
        }
        _ => unreachable!(),
    };
    all.extend(positive.iter().rev().map(negate));
    all.push(bson!(0));
    all.extend(positive);
    let binary = |subtype: u8, bytes: &[u8]| {
        Bson::Binary(Binary {
            subtype: subtype.into(),
            bytes: bytes.to_vec(),
        })
    };
    all.extend([
        bson!(""),
        bson!("\0"),
        bson!("\0a"),
        bson!("\u{1}"),
        bson!("a"),
        bson!("a\0"),
        bson!("a\0b"),
        bson!("a\u{1}"),
        bson!("ab"),
        bson!("b"),
        bson!({}),
        bson!({"b": 1}),
        bson!({"b": 1, "c": 1}),
        bson!({"b": 2}),
        bson!({"a": "x"}),
        bson!([]),
        bson!([1]),
        bson!([1, 1]),
        bson!([2]),
        binary(0, b""),
        binary(0, b"b"),
        binary(5, b"a"),
        binary(0, b"aa"),
        binary(0, &[0; 254]),
        binary(0, &[0; 255]),
        Bson::ObjectId([0; 12].into()),
        Bson::ObjectId([1; 12].into()),
        bson!(false),
        bson!(true),
        Bson::DateTime(DateTime::from_millis(-1)),
        Bson::DateTime(DateTime::from_millis(0)),
        Bson::Timestamp(Timestamp {
            time: 1,
            increment: 2,
        }),
        Bson::Timestamp(Timestamp {
            time: 2,
            increment: 1,
        }),
        Bson::JavaScriptCode("a".into()),
        Bson::MaxKey,
    ]);
    all
}

#[test]
fn byte_order_is_value_order() {
    let ladder = ladder();
    for (dir, order) in [(1, Ordering::Less), (-1, Ordering::Greater)] {
        let dirs = Directions::new(&[dir, 1]);
        // A second field that runs the other way must not matter.
        let keys: Vec<_> = (ladder.iter().enumerate())
            .map(|(i, v)| {
                let second = bson!(-(i as i64));
                write(&[v.clone(), second], KeyVersion::Two, dirs).0
            })
            .collect();
        for i in 0..keys.len() {
            for j in i + 1..keys.len() {
                let found = keys[i].cmp(&keys[j]);
                assert_eq!(found, order, "{} and {}", ladder[i], ladder[j]);
            }
        }
    }
}

#[test]
fn equal_numbers_of_all_types_are_one_key() {
    for n in [0i64, 1, -1, 127, 128, 1 << 40, -(1 << 40)] {
        let keys = [
            code(bson!(n as f64)),
            code(dec(&n.to_string())),
            code(dec(&format!("{n}.000"))),
        ];
        assert!(keys.iter().all(|k| k.0 == code(bson!(n)).0));
    }
}

#[test]
fn neighbouring_decimals_stay_in_order() {
    let mut next = random_numbers();
    let mut check = |least: i64, span: u64| {
        let mut c = 10u128.pow(33) + next() as u128 * next() as u128 * next() as u128;
        c = c * 5 % (9 * 10u128.pow(33)) + 10u128.pow(33);
        let e = least + (next() % span) as i64;
        let key = |c: u128, sign: &str| {
            let v = dec(&format!("{sign}{c}E{e}"));
            write(&[v], KeyVersion::Two, UP).0
        };
        let (a, b) = (key(c, ""), key(c + 1, ""));
        assert!(a < b, "{c}E{e}");
        assert!(key(c, "-") > key(c + 1, "-"), "-{c}E{e}");
    };
    for _ in 0..20_000 {
        check(-370, 660);
        // Where doubles lose precision.
        check(-358, 18);
        // Where the integer part takes one byte or more.
        check(-34, 22);
    }
}

#[test]
fn random_numbers_never_panic() {
    let mut next = random_numbers();
    for _ in 0..500_000 {
        // Any bytes behind any class of number, under any note a number can have.
        let mut key = vec![0x1e + (next() % 0x16) as u8];
        key.extend((0..24).map(|_| next() as u8));
        let note = [0x83, next() as u8, next() as u8, next() as u8];
        for note in [&note[..], &note[1..2], &[0x81, note[1]], &[]] {
            for version in [KeyVersion::One, KeyVersion::Two] {
                for len in [2, 9, 10, 17, 18, 25] {
                    let fields = read_fields(&key[..len], version, UP, note, &Plain);
                    if let Ok(fields) = fields {
                        write(&fields, version, UP);
                    }
                }
            }
        }
    }
}

/// An engine with a value for every text: names that are not UTF-8 are escaped, and values are
/// kept as BSON in a document with one odd name.
struct Bytewise;

const HELD: &str = "\u{1}held";

fn held(kind: u8, bytes: Vec<u8>) -> Bson {
    let subtype = BinarySubtype::UserDefined(0x80 + kind);
    bson!({ HELD: Binary { subtype, bytes } })
}

fn held_parts(v: &Bson) -> Option<(u8, &[u8])> {
    match v.as_document()?.get(HELD)? {
        Bson::Binary(b) => Some((u8::from(b.subtype) - 0x80, &b.bytes)),
        _ => None,
    }
}

impl Text for Bytewise {
    fn string_bytes<'a>(&self, v: &'a Bson) -> Option<&'a [u8]> {
        match v {
            Bson::String(s) => Some(s.as_bytes()),
            _ => held_parts(v).filter(|p| p.0 == 2).map(|p| p.1),
        }
    }
    fn string_value(&self, bytes: Vec<u8>) -> Bson {
        String::from_utf8(bytes).map_or_else(|e| held(2, e.into_bytes()), Bson::String)
    }
    fn name_bytes<'a>(&self, name: &'a str) -> Option<Cow<'a, [u8]>> {
        let bytes: Cow<[u8]> = match name.strip_prefix("\u{1}name:") {
            Some(digits) => unhex(digits).into(),
            None => name.as_bytes().into(),
        };
        (!bytes.contains(&0)).then_some(bytes)
    }
    fn name_value(&self, bytes: Vec<u8>) -> Option<String> {
        let escaped = |e: std::string::FromUtf8Error| format!("\u{1}name:{}", hex(e.as_bytes()));
        Some(String::from_utf8(bytes).unwrap_or_else(escaped))
    }
    fn raw_value<'a>(&self, v: &'a Bson) -> Option<(u8, &'a [u8])> {
        held_parts(v).filter(|p| p.0 != 2)
    }
    fn from_raw_value(&self, bson_type: u8, bytes: Vec<u8>) -> Option<Bson> {
        Some(held(bson_type, bytes))
    }
}

/// The BSON of a value alone, regex options in the order they have.
fn payload(v: &Bson) -> Vec<u8> {
    let mut raw = Vec::new();
    raw::put_document(&mut raw, &doc! {"": v.clone()}).unwrap();
    raw[6..raw.len() - 1].to_vec()
}

#[test]
fn bson_agrees_with_the_bson_crate() {
    for v in texts() {
        // The crate sorts the options, which does not change their length.
        let theirs = crate::bsondoc::to_vec(&doc! {"": v.clone()}).unwrap();
        let ours = swap_options(&payload(&v), b"\0xi\0", b"\0ix\0");
        assert_eq!(ours, theirs[6..theirs.len() - 1]);
    }
}

fn swap_options(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    if let Some(at) = bytes.windows(from.len()).position(|w| w == from) {
        bytes[at..at + to.len()].copy_from_slice(to);
    }
    bytes
}

/// The values that hold text besides strings, all with the letter `q` in it.
fn texts() -> Vec<Bson> {
    let pointer = |namespace: &str| {
        let head = [&unhex("1a000000 0c00 03000000")[..], namespace.as_bytes()].concat();
        let raw = [&head[..], &[0], &[7; 12], &[0]].concat();
        let mut doc = crate::bsondoc::from_bytes(&raw).unwrap();
        doc.remove("").unwrap()
    };
    let scope = doc! {
        "a": [1, 2i64, -0.5, "s\0", {"b": true, "c": Bson::Null}, []],
        "d": dec("1.10"),
        "r": Regex { pattern: "p".into(), options: "xi".into() },
        "t": Timestamp { time: 1, increment: 2 },
        "u": DateTime::from_millis(-5),
        "o": bson::oid::ObjectId::from([3; 12]),
        "old": Binary { subtype: BinarySubtype::BinaryOld, bytes: vec![1] },
        "y": Bson::Symbol("sym".into()),
        "f": Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
            code: "g".into(),
            scope: doc! {"min": Bson::MinKey, "max": Bson::MaxKey, "un": Bson::Undefined},
        }),
        "p": pointer("ns"),
    };
    vec![
        Bson::RegularExpression(Regex {
            pattern: "aq".into(),
            options: "xi".into(),
        }),
        pointer("qx"),
        Bson::JavaScriptCode("q\0q".into()),
        Bson::Symbol("q\0".into()),
        Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
            code: "q()".into(),
            scope,
        }),
    ]
}

fn type_byte(v: &Bson) -> u8 {
    v.element_type() as u8
}

fn swap(bytes: &[u8], from: u8, to: u8) -> Vec<u8> {
    let swapped = |b: &u8| if *b == from { to } else { *b };
    bytes.iter().map(swapped).collect()
}

#[test]
fn raw_values_have_the_layout_of_ordinary_ones() {
    for v in texts() {
        let kind = type_byte(&v);
        let bytes = payload(&v);
        // The same bytes, whether `bson` holds them or the engine does.
        let mut plain = KeyWriter::new(KeyVersion::Two, UP);
        plain.field(&v, &Bytewise).unwrap();
        let mut raw = KeyWriter::new(KeyVersion::Two, UP);
        raw.field(&held(kind, bytes.clone()), &Bytewise).unwrap();
        let (key, note) = plain.finish(Edge::Exact);
        assert_eq!(raw.finish(Edge::Exact), (key.clone(), note), "{v}");

        // And with a byte that is not UTF-8 in the place of one letter.
        let odd = held(kind, swap(&bytes, b'q', 0xff));
        assert_eq!(class_byte(&odd, &Bytewise), key[0]);
        for dirs in [UP, Directions::new(&[-1])] {
            for whole in [odd.clone(), bson!([{"k": odd.clone()}, 1i64])] {
                let mut w = KeyWriter::new(KeyVersion::Two, dirs);
                w.field(&whole, &Bytewise).unwrap();
                if dirs == UP && whole == odd {
                    assert_eq!(w.fields(), swap(&key[..key.len() - 1], b'q', 0xff));
                }
                let (key, note) = w.finish(Edge::Exact);
                let back = read_fields(&key, KeyVersion::Two, dirs, &note, &Bytewise);
                assert_eq!(back.unwrap(), [whole]);
                // An engine without such values is told so.
                let back = read_fields(&key, KeyVersion::Two, dirs, &note, &Plain);
                assert!(matches!(back, Err(KeyError::Unsupported(_))));
                assert_eq!(fields_len(&key, KeyVersion::Two, dirs), Ok(key.len()));
            }
        }
    }
}

#[test]
fn names_that_are_not_utf8() {
    let v = bson!({"\u{1}name:ff61": 1, "b": {"\u{1}name:80": "x"}});
    let mut w = KeyWriter::new(KeyVersion::Two, UP);
    w.field(&v, &Bytewise).unwrap();
    assert_eq!(hex(w.fields()), "461eff61002b02466200463c80003c78000000");
    let key = w.finish(Edge::Exact).0;
    let back = read_fields(&key, KeyVersion::Two, UP, &[], &Bytewise);
    assert_eq!(back.unwrap(), [v]);
    assert!(matches!(read(&key, &[]), Err(KeyError::Unsupported(_))));
    // A name the engine has no bytes for.
    let mut w = KeyWriter::new(KeyVersion::Two, UP);
    let written = w.field(&bson!({"\u{1}name:6100": 1}), &Bytewise);
    assert!(matches!(written, Err(KeyError::Unsupported(_))));
}

#[test]
fn scopes_that_are_not_utf8() {
    let scoped = |code: &str| {
        let scope = doc! {"zz": "zz"};
        let code = code.to_string();
        payload(&Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
            code,
            scope,
        }))
    };
    let key = |bytes: &[u8]| {
        let mut w = KeyWriter::new(KeyVersion::Two, UP);
        w.field(&held(0x0f, swap(bytes, b'z', 0xff)), &Bytewise)
            .unwrap();
        w.finish(Edge::Exact).0
    };
    // Written either way; read back when the code itself is UTF-8.
    let fine = key(&scoped("f"));
    assert_eq!(hex(&fine), "aa66003cffff003cffff000004");
    let back = read_fields(&fine, KeyVersion::Two, UP, &[], &Bytewise).unwrap();
    assert_eq!(
        back,
        [Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
            code: "f".into(),
            scope: doc! {"\u{1}name:ffff": held(2, vec![0xff, 0xff])},
        })]
    );
    let both = read_fields(&key(&scoped("z")), KeyVersion::Two, UP, &[], &Bytewise);
    assert!(matches!(both, Err(KeyError::Unsupported(_))));
}

#[test]
fn damaged_raw_values_are_refused() {
    let write = |kind: u8, bytes: &[u8]| {
        let mut w = KeyWriter::new(KeyVersion::Two, UP);
        w.field(&held(kind, bytes.to_vec()), &Bytewise)
    };
    for v in texts() {
        let (kind, bytes) = (type_byte(&v), payload(&v));
        for len in 0..bytes.len() {
            let cut = write(kind, &bytes[..len]);
            assert!(matches!(cut, Err(KeyError::Unsupported(_))));
        }
        let longer = [&bytes[..], &[0]].concat();
        assert!(write(kind, &longer).is_err());
        for at in 0..bytes.len() {
            for byte in 0..=255 {
                let mut bytes = bytes.clone();
                bytes[at] = byte;
                let _ = write(kind, &bytes);
            }
        }
    }
    assert!(write(0x10, &[0; 4]).is_err());

    // A scope of documents in documents, first as deep as allowed, then without a bound.
    let nested = |levels: usize| {
        let mut doc = vec![5, 0, 0, 0, 0];
        for _ in 0..levels {
            let len = doc.len() as i32 + 7;
            doc = [&len.to_le_bytes()[..], &[3, 0], &doc, &[0]].concat();
        }
        let code = [2, 0, 0, 0, 0xff, 0];
        let len = (4 + code.len() + doc.len()) as i32;
        [&len.to_le_bytes()[..], &code, &doc].concat()
    };
    let mut w = KeyWriter::new(KeyVersion::Two, UP);
    let deep = held(0x0f, nested(199));
    w.field(&deep, &Bytewise).unwrap();
    let key = w.finish(Edge::Exact).0;
    let back = read_fields(&key, KeyVersion::Two, UP, &[], &Bytewise);
    assert_eq!(back.unwrap(), [deep]);
    assert!(write(0x0f, &nested(5_000)).is_err());
}
