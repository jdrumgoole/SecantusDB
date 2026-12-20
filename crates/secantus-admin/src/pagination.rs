//! Skip-ID pagination for the collection viewer (`pagination.py`).
//!
//! Results are sorted by `_id`, ascending or descending, and each page
//! carries a token naming the last `_id` it showed; the next page asks for
//! `_id` greater (or less) than it. Nothing is held on the server between
//! pages: no cursor, no idle timeout.
//!
//! Its limits, as the Python console had them:
//!
//! * the filter must not name `_id`, whose clause the page's own would
//!   overwrite;
//! * the `_id` must be of a type a token can carry: ObjectId, a 32- or
//!   64-bit integer, a string, Decimal128 or binary data. A token for any
//!   other is an error, said on the page.
//!
//! The same token names one document in the document view's URL.

use base64::Engine as _;
use bson::{Bson, Document};

/// A token that does not decode, or an `_id` no token can carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenError(pub String);

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn malformed() -> TokenError {
    TokenError("malformed page cursor".to_string())
}

/// The tag and text a token carries for `id`.
fn serialize(id: &Bson) -> Result<(&'static str, String), TokenError> {
    Ok(match id {
        Bson::ObjectId(oid) => ("oid", oid.to_hex()),
        Bson::Int32(n) => ("int", n.to_string()),
        Bson::Int64(n) => ("int", n.to_string()),
        Bson::String(s) => ("str", s.clone()),
        // The exact text: "1.50" does not become "1.5".
        Bson::Decimal128(d) => ("dec", d.to_string()),
        // The subtype is part of the value.
        Bson::Binary(b) => (
            "bin",
            format!(
                "{:02x}:{}",
                u8::from(b.subtype),
                base64::engine::general_purpose::STANDARD.encode(&b.bytes)
            ),
        ),
        other => {
            return Err(TokenError(format!(
                "unsupported _id type for pagination: {:?}",
                other.element_type()
            )))
        }
    })
}

fn deserialize(tag: &str, text: &str) -> Result<Bson, TokenError> {
    Ok(match tag {
        "oid" => Bson::ObjectId(bson::oid::ObjectId::parse_str(text).map_err(|_| malformed())?),
        "int" => {
            let n: i64 = text.parse().map_err(|_| malformed())?;
            // As a driver sends an integer: 32 bits when it fits.
            match i32::try_from(n) {
                Ok(small) => Bson::Int32(small),
                Err(_) => Bson::Int64(n),
            }
        }
        "str" => Bson::String(text.to_string()),
        "dec" => Bson::Decimal128(text.parse().map_err(|_| malformed())?),
        // A token the Python console made for a `uuid.UUID`.
        "uuid" => Bson::Binary(bson::Binary::from_uuid(
            bson::Uuid::parse_str(text).map_err(|_| malformed())?,
        )),
        "bin" => {
            let (subtype, payload) = text.split_once(':').ok_or_else(malformed)?;
            let subtype = u8::from_str_radix(subtype, 16).map_err(|_| malformed())?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(payload)
                .map_err(|_| malformed())?;
            Bson::Binary(bson::Binary {
                subtype: subtype.into(),
                bytes,
            })
        }
        other => return Err(TokenError(format!("unknown cursor type: {other}"))),
    })
}

/// The URL-safe token for `id`: a page's resume point, or one document's
/// name in a URL.
pub fn encode_id(id: &Bson) -> Result<String, TokenError> {
    let (tag, text) = serialize(id)?;
    let payload = serde_json::json!({"after": text, "type": tag}).to_string();
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload))
}

/// The `_id` a token names. Any token that is not one this module made is
/// an error, never a panic: it arrives in a URL anyone can edit.
pub fn decode_id(token: &str) -> Result<Bson, TokenError> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token.trim_end_matches('='))
        .map_err(|_| malformed())?;
    let payload: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| malformed())?;
    let tag = payload
        .get("type")
        .and_then(|t| t.as_str())
        .ok_or_else(malformed)?;
    let text = match payload.get("after") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => return Err(malformed()),
    };
    deserialize(tag, &text)
}

/// `filter` with the page's own `_id` clause: after `cursor` in the
/// direction of the sort. A filter that names `_id` is refused.
pub fn page_filter(
    filter: &Document,
    cursor: Option<&Bson>,
    descending: bool,
) -> Result<Document, TokenError> {
    if filter.contains_key("_id") {
        return Err(TokenError(
            "filter must not include _id when using skip-ID pagination".to_string(),
        ));
    }
    let mut out = filter.clone();
    if let Some(after) = cursor {
        let op = if descending { "$lt" } else { "$gt" };
        let mut clause = Document::new();
        clause.insert(op, after.clone());
        out.insert("_id", clause);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn round_trip(id: Bson) {
        let token = encode_id(&id).unwrap();
        assert!(
            token
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
            "{token} is URL-safe"
        );
        assert_eq!(decode_id(&token).unwrap(), id, "{token}");
    }

    #[test]
    fn every_supported_id_type_round_trips() {
        round_trip(Bson::ObjectId(bson::oid::ObjectId::new()));
        round_trip(Bson::Int32(7));
        round_trip(Bson::Int32(-7));
        round_trip(Bson::Int64(i64::MAX));
        round_trip(Bson::String("a/b?c#d <script>".to_string()));
        round_trip(Bson::String(String::new()));
        round_trip(Bson::Decimal128("1.50".parse().unwrap()));
        round_trip(Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: vec![0, 1, 2, 255],
        }));
        round_trip(Bson::Binary(bson::Binary::from_uuid(bson::Uuid::new())));
    }

    #[test]
    fn a_64_bit_id_that_fits_32_comes_back_as_32() {
        // Equal to the stored value in every comparison the server makes.
        let token = encode_id(&Bson::Int64(5)).unwrap();
        assert_eq!(decode_id(&token).unwrap(), Bson::Int32(5));
    }

    #[test]
    fn the_token_is_the_python_consoles() {
        // base64url of {"after":"5","type":"int"}, as `encode_cursor` made it.
        assert_eq!(
            encode_id(&Bson::Int32(5)).unwrap(),
            "eyJhZnRlciI6IjUiLCJ0eXBlIjoiaW50In0"
        );
        assert_eq!(
            decode_id("eyJhZnRlciI6IjUiLCJ0eXBlIjoiaW50In0=").unwrap(),
            Bson::Int32(5)
        );
    }

    #[test]
    fn an_id_no_token_can_carry_is_an_error() {
        for id in [
            Bson::Double(1.5),
            Bson::Boolean(true),
            Bson::Null,
            Bson::Document(doc! {"a": 1}),
            Bson::Array(vec![Bson::Int32(1)]),
        ] {
            let err = encode_id(&id).unwrap_err();
            assert!(err.0.contains("unsupported _id type"), "{err}");
        }
    }

    #[test]
    fn a_token_that_is_not_ours_is_an_error_not_a_panic() {
        let b64 = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        for token in [
            "".to_string(),
            "!!!".to_string(),
            b64("not json"),
            b64("[1, 2]"),
            b64(r#"{"type": "oid"}"#),
            b64(r#"{"after": "x"}"#),
            b64(r#"{"after": "zz", "type": "oid"}"#),
            b64(r#"{"after": "1.5", "type": "int"}"#),
            b64(r#"{"after": "abc", "type": "dec"}"#),
            b64(r#"{"after": "nocolon", "type": "bin"}"#),
            b64(r#"{"after": "zz:AAAA", "type": "bin"}"#),
            b64(r#"{"after": "00:***", "type": "bin"}"#),
            b64(r#"{"after": "x", "type": "uuid"}"#),
            b64(r#"{"after": "x", "type": "nope"}"#),
            b64(r#"{"after": null, "type": "str"}"#),
        ] {
            assert!(decode_id(&token).is_err(), "{token:?}");
        }
    }

    #[test]
    fn the_page_clause_follows_the_sort() {
        let f = doc! {"x": 1};
        assert_eq!(page_filter(&f, None, false).unwrap(), f);
        assert_eq!(
            page_filter(&f, Some(&Bson::Int32(5)), false).unwrap(),
            doc! {"x": 1, "_id": {"$gt": 5}}
        );
        assert_eq!(
            page_filter(&f, Some(&Bson::Int32(5)), true).unwrap(),
            doc! {"x": 1, "_id": {"$lt": 5}}
        );
    }

    #[test]
    fn a_filter_on_id_is_refused() {
        let err = page_filter(&doc! {"_id": 1}, None, false).unwrap_err();
        assert!(err.0.contains("must not include _id"));
    }
}
