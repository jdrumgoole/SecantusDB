//! Documents as text: Extended JSON out, and back in.
//!
//! Two forms go out. A page that only shows a document uses the *relaxed*
//! form ([`relaxed_pretty`]): `{"n": 5}` reads better than
//! `{"n": {"$numberInt": "5"}}`. It does not say whether that 5 is a 32-bit
//! integer, a 64-bit one or a double that happens to be whole, so a
//! document read back from it could come back with other types than it
//! went out with.
//!
//! The editor therefore uses the *canonical* form ([`canonical_pretty`]),
//! which names every type, and [`parse_document`] is its inverse: a
//! document shown for editing and saved untouched is stored byte for byte
//! as it was. [`parse_document`] reads the relaxed form too, which is what
//! a person types: there a bare number is an `int32` when it fits, an
//! `int64` when it does not, and a double when it has a fraction or an
//! exponent.
//!
//! One kind of document has no Extended JSON at all: one that holds a
//! sub-document which itself looks like a type wrapper, such as
//! `{"a": {"$numberLong": "1"}}` stored as a real sub-document. Written
//! out and read back it would be the 64-bit integer 1. [`round_trips`]
//! finds those, and the editor refuses them rather than change them.

use bson::{Bson, Document};
use serde_json::Value;

/// `doc` in relaxed Extended JSON, indented, keys in the document's order.
pub fn relaxed_pretty(doc: &Document) -> Result<String, String> {
    serde_json::to_string_pretty(&Bson::Document(doc.clone()).into_relaxed_extjson())
        .map_err(|e| format!("a document could not be shown as JSON: {e}"))
}

/// `doc` in canonical Extended JSON, indented: every type named.
pub fn canonical_pretty(doc: &Document) -> Result<String, String> {
    serde_json::to_string_pretty(&Bson::Document(doc.clone()).into_canonical_extjson())
        .map_err(|e| format!("a document could not be shown as JSON: {e}"))
}

/// `doc` in canonical Extended JSON on one line: for a form's hidden field.
pub fn canonical_compact(doc: &Document) -> Result<String, String> {
    serde_json::to_string(&Bson::Document(doc.clone()).into_canonical_extjson())
        .map_err(|e| format!("a document could not be shown as JSON: {e}"))
}

/// `doc` in relaxed Extended JSON on one line: for a line of a summary.
pub fn relaxed_compact(doc: &Document) -> Result<String, String> {
    serde_json::to_string(&Bson::Document(doc.clone()).into_relaxed_extjson())
        .map_err(|e| format!("a document could not be shown as JSON: {e}"))
}

/// The documents the Extended JSON array `text` stands for: a pipeline's
/// stages. `what` names the array in the error, `each` one element of it.
pub fn parse_documents(text: &str, what: &str, each: &str) -> Result<Vec<Document>, String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|e| format!("{what} is not valid Extended JSON: {e}"))?;
    let Value::Array(items) = value else {
        return Err(format!("{what} must be a JSON array."));
    };
    items
        .into_iter()
        .enumerate()
        .map(|(i, item)| {
            if !item.is_object() {
                return Err(format!("{each} {i} must be a JSON object."));
            }
            match Bson::try_from(item) {
                Ok(Bson::Document(doc)) => Ok(doc),
                Ok(_) => Err(format!("{each} {i} must be a JSON object.")),
                Err(e) => Err(format!("{each} {i} is not valid Extended JSON: {e}")),
            }
        })
        .collect()
}

/// The document Extended JSON `text` (canonical or relaxed) stands for.
/// `what` names it in the error: "Document", "Options".
pub fn parse_document(text: &str, what: &str) -> Result<Document, String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|e| format!("{what} is not valid Extended JSON: {e}"))?;
    if !value.is_object() {
        return Err(format!("{what} must be a JSON object."));
    }
    match Bson::try_from(value) {
        Ok(Bson::Document(doc)) => Ok(doc),
        // An object that is one type wrapper (`{"$oid": "..."}`) is that
        // value, not a document.
        Ok(_) => Err(format!("{what} must be a JSON object.")),
        Err(e) => Err(format!("{what} is not valid Extended JSON: {e}")),
    }
}

/// Whether `a` and `b` are the same value as stored: the same types, the
/// same bits, and for documents the same fields in the same order. (The
/// `bson` crate's `==` takes two documents whose fields are in another
/// order for equal, and no NaN for equal to itself.)
pub fn same(a: &Bson, b: &Bson) -> bool {
    match (a, b) {
        (Bson::Document(a), Bson::Document(b)) => same_document(a, b),
        (Bson::Array(a), Bson::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Bson::Double(a), Bson::Double(b)) => a.to_bits() == b.to_bits(),
        (Bson::Decimal128(a), Bson::Decimal128(b)) => a.bytes() == b.bytes(),
        (Bson::JavaScriptCodeWithScope(a), Bson::JavaScriptCodeWithScope(b)) => {
            a.code == b.code && same_document(&a.scope, &b.scope)
        }
        (a, b) => a == b,
    }
}

/// [`same`], for two documents.
pub fn same_document(a: &Document, b: &Document) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|((ka, va), (kb, vb))| ka == kb && same(va, vb))
}

/// Whether `doc` written as canonical Extended JSON reads back as itself.
/// When it does not, the reason, for the page.
pub fn round_trips(doc: &Document) -> Result<(), String> {
    let text = canonical_compact(doc)?;
    match parse_document(&text, "Document") {
        Ok(back) if same_document(doc, &back) => Ok(()),
        Ok(_) => Err(
            "it holds a value that Extended JSON cannot write unambiguously (a sub-document \
             that is itself shaped like a type wrapper, such as {\"$numberLong\": \"1\"}, or a \
             value with more than one encoding), so saving it from here would change it"
                .to_string(),
        ),
        Err(e) => Err(format!("its Extended JSON does not read back ({e})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::spec::BinarySubtype;
    use bson::{doc, Binary, DateTime, Decimal128, Regex, Timestamp};

    /// One of every type a stored document can hold.
    fn every_type() -> Document {
        doc! {
            "_id": bson::oid::ObjectId::parse_str("5f1d7f3e9c1e4b0001a1b2c3").unwrap(),
            "int32": 5_i32,
            "int64_small": 5_i64,
            "int64_big": 9_007_199_254_740_993_i64,
            "double_whole": 5.0_f64,
            "double": 0.1_f64,
            "double_tiny": 5e-324_f64,
            "double_negative_zero": -0.0_f64,
            "nan": f64::NAN,
            "infinity": f64::INFINITY,
            "negative_infinity": f64::NEG_INFINITY,
            "decimal": "1234.5600".parse::<Decimal128>().unwrap(),
            "decimal_exponent": "1.0E+400".parse::<Decimal128>().unwrap(),
            "date": DateTime::from_millis(1_700_000_000_123),
            "date_before_1970": DateTime::from_millis(-1),
            "date_far": DateTime::from_millis(253_402_300_800_000),
            "binary": Binary { subtype: BinarySubtype::Generic, bytes: vec![0, 1, 2, 255] },
            "binary_empty": Binary { subtype: BinarySubtype::Generic, bytes: vec![] },
            "uuid": Binary { subtype: BinarySubtype::Uuid, bytes: (0..16).collect() },
            "binary_user": Binary { subtype: BinarySubtype::UserDefined(0x80), bytes: vec![7] },
            "string": "a \"quoted\" \u{e9}\u{1F600}\n",
            "empty_string": "",
            "bool": true,
            "null": Bson::Null,
            "array": [1_i32, 2_i64, 3.0_f64, "four", [5_i32], {"six": 6_i64}],
            "sub": {"z": 1_i32, "a": {"deep": 2_i64}},
            "regex": Regex { pattern: "^a.*$".to_string(), options: "im".to_string() },
            "timestamp": Timestamp { time: 1_700_000_000, increment: 7 },
            "min": Bson::MinKey,
            "max": Bson::MaxKey,
            "code": Bson::JavaScriptCode("function() { return 1; }".to_string()),
            "symbol": Bson::Symbol("sym".to_string()),
            "undefined": Bson::Undefined,
        }
    }

    #[test]
    fn the_canonical_form_reads_back_as_the_same_document() {
        let doc = every_type();
        for text in [
            canonical_pretty(&doc).unwrap(),
            canonical_compact(&doc).unwrap(),
        ] {
            let back = parse_document(&text, "Document").unwrap();
            for ((key, was), (back_key, is)) in doc.iter().zip(back.iter()) {
                assert_eq!(key, back_key);
                assert!(same(was, is), "{key}: {was:?} came back as {is:?}");
            }
            assert!(same_document(&doc, &back));
            // And byte for byte, as it would be stored.
            let (mut before, mut after) = (Vec::new(), Vec::new());
            doc.to_writer(&mut before).unwrap();
            back.to_writer(&mut after).unwrap();
            assert_eq!(before, after);
        }
        assert_eq!(round_trips(&doc), Ok(()));
    }

    #[test]
    fn the_relaxed_form_does_not_keep_the_types_which_is_why_the_editor_does_not_use_it() {
        let doc = doc! {"small": 5_i64, "whole": 5.0_f64};
        let back = parse_document(&relaxed_pretty(&doc).unwrap(), "Document").unwrap();
        assert_eq!(back.get("small"), Some(&Bson::Int32(5)));
        assert!(!same_document(&doc, &back));
    }

    #[test]
    fn what_a_person_types_is_read_as_a_driver_reads_it() {
        let typed = r#"{"n": 5, "big": 5000000000, "f": 1.5, "whole": 2.0, "e": 1e3,
                        "id": {"$oid": "5f1d7f3e9c1e4b0001a1b2c3"},
                        "when": {"$date": "2024-01-02T03:04:05.678Z"},
                        "price": {"$numberDecimal": "9.99"},
                        "long": {"$numberLong": "7"}, "nested": {"a": [1, {"b": null}]}}"#;
        let doc = parse_document(typed, "Document").unwrap();
        assert_eq!(doc.get("n"), Some(&Bson::Int32(5)));
        assert_eq!(doc.get("big"), Some(&Bson::Int64(5_000_000_000)));
        assert_eq!(doc.get("f"), Some(&Bson::Double(1.5)));
        assert_eq!(doc.get("whole"), Some(&Bson::Double(2.0)));
        assert_eq!(doc.get("e"), Some(&Bson::Double(1000.0)));
        assert!(matches!(doc.get("id"), Some(Bson::ObjectId(_))));
        assert_eq!(
            doc.get("when"),
            Some(&Bson::DateTime(DateTime::from_millis(1_704_164_645_678)))
        );
        assert_eq!(
            doc.get("price"),
            Some(&Bson::Decimal128("9.99".parse().unwrap()))
        );
        assert_eq!(doc.get("long"), Some(&Bson::Int64(7)));
        // In the order typed.
        let keys: Vec<&String> = doc.keys().collect();
        assert_eq!(
            keys,
            ["n", "big", "f", "whole", "e", "id", "when", "price", "long", "nested"]
        );
    }

    #[test]
    fn what_is_not_a_document_is_said_so() {
        assert!(parse_document("{nope", "Document")
            .unwrap_err()
            .starts_with("Document is not valid Extended JSON: "));
        for not_an_object in ["[1]", "5", "\"x\"", "null"] {
            assert_eq!(
                parse_document(not_an_object, "Options").unwrap_err(),
                "Options must be a JSON object."
            );
        }
        assert_eq!(
            parse_document(r#"{"$oid": "5f1d7f3e9c1e4b0001a1b2c3"}"#, "Document").unwrap_err(),
            "Document must be a JSON object."
        );
        assert!(
            parse_document(r#"{"a": {"$oid": "not-an-oid"}}"#, "Document")
                .unwrap_err()
                .starts_with("Document is not valid Extended JSON: ")
        );
        assert_eq!(parse_document("{}", "Document"), Ok(Document::new()));
    }

    #[test]
    fn same_is_exact_where_the_crates_equality_is_not() {
        assert!(same(&Bson::Double(f64::NAN), &Bson::Double(f64::NAN)));
        assert!(!same(&Bson::Double(0.0), &Bson::Double(-0.0)));
        assert!(!same(&Bson::Int32(1), &Bson::Int64(1)));
        assert!(!same(&Bson::Int32(1), &Bson::Double(1.0)));
        let (ab, ba) = (doc! {"a": 1, "b": 2}, doc! {"b": 2, "a": 1});
        assert!(!same_document(&ab, &ba));
        assert!(!same(
            &Bson::Document(doc! {"x": ab.clone()}),
            &Bson::Document(doc! {"x": ba})
        ));
        assert!(!same_document(&ab, &doc! {"a": 1}));
        assert!(same_document(&ab, &ab.clone()));
        let (short, long): (Decimal128, Decimal128) =
            ("1.0".parse().unwrap(), "1.00".parse().unwrap());
        assert!(!same(&Bson::Decimal128(short), &Bson::Decimal128(long)));
    }

    #[test]
    fn a_document_extended_json_cannot_write_is_found() {
        // A real sub-document, as a client that stored the wrapper by
        // mistake leaves it: text cannot tell it from the number.
        let wrapper = doc! {"_id": 1, "a": {"$numberLong": "1"}};
        let why = round_trips(&wrapper).unwrap_err();
        assert!(why.contains("cannot write unambiguously"), "{why}");
        let broken = doc! {"_id": 1, "a": {"$oid": "not an oid"}};
        assert!(round_trips(&broken).is_err());
        assert_eq!(
            round_trips(&doc! {"_id": 1, "a": {"numberLong": "1"}}),
            Ok(())
        );
    }
}
