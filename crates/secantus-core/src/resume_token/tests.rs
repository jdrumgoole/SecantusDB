use super::*;
use bson::{bson, doc, Binary, DateTime, JavaScriptCodeWithScope, Regex};

fn plain(_: &Bson) -> Option<String> {
    None
}

fn token(data: &str, note: &[u8]) -> Document {
    let bytes = note.to_vec();
    let subtype = BinarySubtype::Generic;
    doc! {"_data": data.replace(' ', ""), "_typeBits": Binary { subtype, bytes }}
}

/// The answer to a key in hex and its note.
fn answer(data: &str, note: &[u8]) -> Result<Token, Refused> {
    read(&token(data, note), &plain)
}

fn code(data: &str, note: &[u8]) -> i32 {
    answer(data, note).map_or_else(|e| e.code, |_| 0)
}

/// How a value is printed in a message.
fn printed(v: Bson) -> String {
    let message = read(&doc! {"_data": v}, &plain).unwrap_err().message;
    let start =
        "Bad resume token: _data of missing or of wrong type. Expected string, got {_data: ";
    message.strip_prefix(start).unwrap()[..]
        .strip_suffix('}')
        .unwrap()
        .into()
}

const MARK: &str = "82f000000000000001 2b04 29 29 6e 14 04";
const EVENT: &str = "82f000000000000001 2b04 2c0100 2b06 6f \
                     5a1004 11111111111111111111111111111111 4600 04";

#[test]
fn a_mark_and_an_event() {
    let mark = Token {
        time: Timestamp {
            time: 0xf000_0000,
            increment: 1,
        },
        version: 2,
        event: false,
        position: 0,
        from_invalidate: false,
        collection: None,
        identified: false,
        fragment: None,
    };
    assert_eq!(answer(MARK, &[]).as_ref(), Ok(&mark));
    let event = Token {
        event: true,
        position: 3,
        from_invalidate: true,
        collection: Some([0x11; 16]),
        identified: true,
        ..mark
    };
    assert_eq!(answer(EVENT, &[]).as_ref(), Ok(&event));
    let fragment = EVENT.replace("4600 04", "4600 2b04 04");
    assert_eq!(answer(&fragment, &[]).unwrap().fragment, Some(2));
}

#[test]
fn earlier_steps_hide_later_errors() {
    // Note, hex, bytes, meaning.
    assert_eq!(code("zz", &[0x81]), 15);
    assert_eq!(code("zz", &[]), 9);
    assert_eq!(code("82f000000000000001 2b06 3c61", &[]), 50816);
    assert_eq!(code("82f000000000000001 2b06 3c6100", &[]), 50795);
    assert_eq!(code("", &[]), 40649);
    let odd = read(&doc! {"_data": "2b0"}, &plain).unwrap_err();
    assert_eq!((odd.code, &*odd.name), (9, "FailedToParse"));
}

#[test]
fn errors_name_themselves() {
    let e = answer("2b2b", &[]).unwrap_err();
    assert_eq!((e.code, &*e.name), (15, "Overflow"));
    assert_eq!(
        e.message,
        "Invalid advance (1) past end of buffer[0] at offset: 0"
    );
    let e = answer("01", &[]).unwrap_err();
    assert_eq!(e.code, 15);
    let e = answer("11", &[]).unwrap_err();
    assert_eq!((e.code, &*e.name), (50811, "Location50811"));
    assert_eq!(e.message, "KeyString format error: Unknown type: 17");
}

#[test]
fn the_stream_has_its_say() {
    let check = |t: &Token, one, after, splits| for_stream(t, one, after, splits).err();
    let codes = |e: Option<Refused>| e.map_or(0, |e| e.code);
    let mut t = answer(EVENT, &[]).unwrap();
    assert_eq!(codes(check(&t, true, true, false)), 260);
    assert_eq!(codes(check(&t, true, false, false)), 0);
    t.fragment = Some(0);
    assert_eq!(codes(check(&t, true, false, false)), 280);
    assert_eq!(codes(check(&t, true, false, true)), 0);
    t.collection = None;
    assert_eq!(codes(check(&t, true, false, true)), 260);
    assert_eq!(codes(check(&t, false, false, true)), 0);
    t.version = 1;
    assert_eq!(codes(check(&t, false, false, true)), 50788);
    t.event = false;
    assert_eq!(codes(check(&t, false, false, true)), 6189505);
    let mark = answer(MARK, &[]).unwrap();
    assert_eq!(check(&mark, true, true, false), None);
}

#[test]
fn doubles_like_c() {
    for (d, text) in [
        (1.0, "1"),
        (-0.0, "-0"),
        (100_000.0, "100000"),
        (999_999.5, "1e+06"),
        (1_234_567.0, "1.23457e+06"),
        (0.0001, "0.0001"),
        (0.000_099_999_99, "0.0001"),
        (0.000_012_5, "1.25e-05"),
        (5e-324, "4.94066e-324"),
        (f64::NAN, "nan"),
        (f64::NEG_INFINITY, "-inf"),
    ] {
        assert_eq!(printed(bson!(d)), text);
    }
}

#[test]
fn values_the_cases_do_not_print() {
    assert_eq!(printed(Bson::Symbol("ab".into())), "Symbol(\"ab\")");
    assert_eq!(printed(Bson::Undefined), "undefined");
    assert_eq!(printed(Bson::DateTime(DateTime::MAX)), "illegal date");
    let mut raw = vec![26, 0, 0, 0, 0x0c, 0, 3, 0, 0, 0, b'a', b'b', 0];
    raw.extend([0x11; 12]);
    raw.push(0);
    let pointer = crate::bsondoc::from_bytes(&raw).unwrap();
    let id = "11".repeat(12);
    let pointer = pointer.get("").unwrap().clone();
    assert_eq!(printed(pointer), format!("DBRef(\"ab\", {id})"));
    // A coefficient of too many digits is zero.
    let long = bson::Decimal128::from_bytes(
        [[0xff; 14].as_slice(), &[0x41, 0x30]]
            .concat()
            .try_into()
            .unwrap(),
    );
    assert_eq!(printed(Bson::Decimal128(long)), "0");
    let scoped = Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
        code: "f".into(),
        scope: doc! {
            "a": [],
            "b": [1e16, 1e-5, 1e15],
            "r": Regex { pattern: "p".into(), options: "i".into() },
        },
    });
    let text = "CodeWScope(\"f\", { a: [], b: [ 1e+16, 1e-05, 1000000000000000.0 ], r: /p/i })";
    assert_eq!(printed(scoped), text);
}

#[test]
fn the_engine_prints_its_own_values() {
    let own = |v: &Bson| (*v == bson!({"raw": 1})).then(|| "own".to_string());
    let e = read(&doc! {"_data": [1, {"raw": 1}]}, &own).unwrap_err();
    assert!(e.message.ends_with("got {_data: [1, own]}"), "{e}");
}

#[test]
fn large_and_hostile_tokens() {
    let limit = 1 << 24;
    let e = read(&doc! {"_data": "z".repeat(limit)}, &plain).unwrap_err();
    assert_eq!((e.code, &*e.name), (10334, "BSONObjectTooLarge"));
    let size = limit - 2;
    for (unit, expected) in [
        // As many fields, containers and names as fit.
        ("0a", 50854),
        ("50", 15),
        ("4661", 50816),
        ("aa00616100", 15),
        ("2b", 50810),
        ("3c00ff", 50816),
    ] {
        let data = unit.repeat(size / unit.len());
        assert_eq!(code(&data[..data.len() & !1], &[]), expected, "{unit}");
    }
    // The longest claims a length can make.
    assert_eq!(code("5affffffffff00", &[]), 15);
    assert_eq!(code("96ffffffff", &[]), 15);
    assert_eq!(code("04", &[0x80, 0xff, 0xff, 0xff, 0xff]), 15);

    // Documents in documents, in a column.
    let mut nested = vec![0u8; 0];
    let levels = 300_000;
    for left in (0..levels).rev() {
        nested.extend((left * 7 + 5i32).to_le_bytes());
        if left > 0 {
            nested.extend([3, 0]);
        }
    }
    nested.extend(vec![0; levels as usize]);
    let column = [&[3, 0], &nested[..], &[0]].concat();
    assert!(column::is_sound(&column));
    assert!(!column::is_sound(&column[..column.len() - 2]));

    let mut deep = bson!(1);
    for _ in 0..240 {
        deep = bson!([deep]);
    }
    assert!(printed(deep).contains("[1]"));
}
