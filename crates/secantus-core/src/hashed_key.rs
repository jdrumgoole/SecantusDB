//! The number a hashed index holds for a value: the first eight bytes of an MD5 over the value's
//! canonical feed, read as a little-endian signed integer.

use std::borrow::Cow;

use bson::spec::BinarySubtype;
use bson::{Bson, Document};
use md5::{Digest, Md5};

/// Text that the engine holds in its own way: strings and names that are not UTF-8, and others.
pub trait Text {
    /// The bytes of a string value, also of one that is not UTF-8 (which the engine keeps in a
    /// `Bson` variant of its own). `None` when `v` is not a string.
    fn string_bytes<'a>(&self, v: &'a Bson) -> Option<&'a [u8]> {
        match v {
            Bson::String(s) => Some(s.as_bytes()),
            _ => None,
        }
    }

    /// The bytes of a field name; the engine escapes some.
    fn name_bytes<'a>(&self, name: &'a str) -> Cow<'a, [u8]> {
        Cow::Borrowed(name.as_bytes())
    }

    /// A regex, code, symbol, code with scope or DBPointer the engine holds as its BSON type byte
    /// and raw payload, because a part of it is not UTF-8.
    fn raw_value<'a>(&self, _v: &'a Bson) -> Option<(u8, &'a [u8])> {
        None
    }

    /// The string's sort key in an index with a collation, without ICU's final zero byte; `None`
    /// without a collation.
    fn collate(&self, _s: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

/// Values as the `bson` crate has them, no collation.
pub struct Plain;

impl Text for Plain {}

/// The number an index holds for a field's value; a missing field is `None`.
///
/// An index with a collation refuses symbols (outside a code's scope), and every hashed index
/// refuses an array as the value itself. The caller checks both; here they get a number like any
/// other value.
pub fn index_number(v: Option<&Bson>, text: &impl Text) -> i64 {
    number(v, text, Mode::Stored { collate: true })
}

/// What `$toHashedIndexKey` gives for a value (`None`: missing).
pub fn operator_number(v: Option<&Bson>, text: &impl Text) -> i64 {
    number(v, text, Mode::Rebuilt)
}

/// A number as the hash takes it: `None` when `v` is not a number.
///
/// A double loses its fraction; a decimal is rounded to the nearest integer, a tie to the even one.
pub fn whole_number(v: &Bson) -> Option<i64> {
    match v {
        Bson::Int32(n) => Some(i64::from(*n)),
        Bson::Int64(n) => Some(*n),
        Bson::Double(n) => Some(whole_double(*n)),
        Bson::Decimal128(n) => Some(whole_decimal(n.bytes())),
        _ => None,
    }
}

/// The path at which a key part of a hashed index meets an array in a document, if it does.
///
/// Of several key parts, the caller asks for each in the order of the index.
pub fn array_on_path(doc: &Document, path: &str) -> Option<String> {
    let mut doc = doc;
    let mut start = 0;
    loop {
        let end = path[start..].find('.').map_or(path.len(), |i| start + i);
        match doc.get(&path[start..end])? {
            Bson::Array(_) => return Some(path[..end].to_owned()),
            Bson::Document(inner) if end < path.len() => doc = inner,
            _ => return None,
        }
        start = end + 1;
    }
}

/// BSON type bytes of the values that can be held raw, or that a raw scope can hold.
mod kind {
    pub const DOUBLE: u8 = 0x01;
    pub const STRING: u8 = 0x02;
    pub const DOCUMENT: u8 = 0x03;
    pub const ARRAY: u8 = 0x04;
    pub const BINARY: u8 = 0x05;
    pub const UNDEFINED: u8 = 0x06;
    pub const OBJECT_ID: u8 = 0x07;
    pub const BOOL: u8 = 0x08;
    pub const DATE: u8 = 0x09;
    pub const NULL: u8 = 0x0A;
    pub const REGEX: u8 = 0x0B;
    pub const POINTER: u8 = 0x0C;
    pub const CODE: u8 = 0x0D;
    pub const SYMBOL: u8 = 0x0E;
    pub const SCOPED_CODE: u8 = 0x0F;
    pub const INT: u8 = 0x10;
    pub const TIMESTAMP: u8 = 0x11;
    pub const LONG: u8 = 0x12;
    pub const DECIMAL: u8 = 0x13;
    pub const MAX_KEY: u8 = 0x7F;
    pub const MIN_KEY: u8 = 0xFF;
}

/// The group fed before a value; types of one group can share a number.
fn group(kind: u8) -> i32 {
    match kind {
        kind::MIN_KEY => -1,
        kind::UNDEFINED => 0,
        kind::NULL => 5,
        kind::DOUBLE | kind::INT | kind::LONG | kind::DECIMAL => 10,
        kind::STRING | kind::SYMBOL => 15,
        kind::DOCUMENT => 20,
        kind::ARRAY => 25,
        kind::BINARY => 30,
        kind::OBJECT_ID => 35,
        kind::BOOL => 40,
        kind::DATE => 45,
        kind::TIMESTAMP => 47,
        kind::REGEX => 50,
        kind::POINTER => 55,
        kind::CODE => 60,
        kind::SCOPED_CODE => 65,
        kind::MAX_KEY => 127,
        _ => 0,
    }
}

#[derive(Clone, Copy)]
enum Mode {
    /// The value as stored; its strings are collated when the index has a collation.
    Stored { collate: bool },
    /// The value as the operator rebuilds it: a DBPointer's string ends at its first NUL. This
    /// holds for the value and through arrays, not inside documents. No collation.
    Rebuilt,
}

fn number(v: Option<&Bson>, text: &impl Text, mode: Mode) -> i64 {
    let mut feed = Feed {
        md5: Md5::new(),
        text,
    };
    feed.int(0);
    feed.value(v.unwrap_or(&Bson::Null), None, mode);
    let digest = feed.md5.finalize();
    let mut first = [0; 8];
    first.copy_from_slice(&digest[..8]);
    i64::from_le_bytes(first)
}

struct Feed<'t, T> {
    md5: Md5,
    text: &'t T,
}

impl<T: Text> Feed<'_, T> {
    fn int(&mut self, n: i32) {
        self.md5.update(n.to_le_bytes());
    }

    fn long(&mut self, n: i64) {
        self.md5.update(n.to_le_bytes());
    }

    /// The group, and for a member its name.
    fn head(&mut self, kind: u8, name: Option<&[u8]>) {
        self.int(group(kind));
        if let Some(name) = name {
            self.terminated(name);
        }
    }

    fn terminated(&mut self, s: &[u8]) {
        self.md5.update(s);
        self.md5.update([0]);
    }

    /// A BSON string: its length with the final zero byte, the bytes, the zero byte.
    fn string(&mut self, s: &[u8]) {
        // BSON lengths are 32 bits wide.
        self.int(s.len() as i32 + 1);
        self.terminated(s);
    }

    fn value(&mut self, v: &Bson, name: Option<&[u8]>, mode: Mode) {
        if let Some(s) = self.text.string_bytes(v) {
            self.head(kind::STRING, name);
            let key = match mode {
                Mode::Stored { collate: true } => self.text.collate(s),
                _ => None,
            };
            return self.string(key.as_deref().unwrap_or(s));
        }
        if let Some((kind, payload)) = self.text.raw_value(v) {
            return self.raw(kind, payload, name, mode);
        }
        if let Some(n) = whole_number(v) {
            self.head(kind::LONG, name);
            return self.long(n);
        }
        match v {
            Bson::Document(doc) => {
                self.head(kind::DOCUMENT, name);
                let mode = match mode {
                    Mode::Rebuilt => Mode::Stored { collate: false },
                    stored => stored,
                };
                self.members(doc, mode);
            }
            Bson::Array(items) => {
                self.head(kind::ARRAY, name);
                for (i, item) in items.iter().enumerate() {
                    self.value(item, Some(i.to_string().as_bytes()), mode);
                }
                self.int(0);
            }
            Bson::Binary(b) => {
                self.head(kind::BINARY, name);
                let len = b.bytes.len() as i32;
                // The payload of subtype 2 starts with a length of its own.
                if b.subtype == BinarySubtype::BinaryOld {
                    self.int(len.wrapping_add(4));
                    self.md5.update([b.subtype.into()]);
                    self.int(len);
                } else {
                    self.int(len);
                    self.md5.update([b.subtype.into()]);
                }
                self.md5.update(&b.bytes);
            }
            Bson::ObjectId(id) => {
                self.head(kind::OBJECT_ID, name);
                self.md5.update(id.bytes());
            }
            Bson::Boolean(b) => {
                self.head(kind::BOOL, name);
                self.md5.update([u8::from(*b)]);
            }
            Bson::DateTime(d) => {
                self.head(kind::DATE, name);
                self.long(d.timestamp_millis());
            }
            Bson::Timestamp(t) => {
                self.head(kind::TIMESTAMP, name);
                self.md5.update(t.increment.to_le_bytes());
                self.md5.update(t.time.to_le_bytes());
            }
            Bson::RegularExpression(r) => {
                self.head(kind::REGEX, name);
                self.terminated(r.pattern.as_bytes());
                self.terminated(r.options.as_bytes());
            }
            Bson::JavaScriptCode(code) => {
                self.head(kind::CODE, name);
                self.string(code.as_bytes());
            }
            Bson::Symbol(s) => {
                self.head(kind::SYMBOL, name);
                self.string(s.as_bytes());
            }
            Bson::JavaScriptCodeWithScope(c) => {
                self.head(kind::SCOPED_CODE, name);
                self.terminated(c.code.as_bytes());
                self.members(&c.scope, Mode::Stored { collate: false });
            }
            Bson::DbPointer(_) => {
                let payload = pointer_payload(v);
                self.raw(kind::POINTER, &payload, name, mode);
            }
            Bson::Null => self.head(kind::NULL, name),
            Bson::Undefined => self.head(kind::UNDEFINED, name),
            Bson::MinKey => self.head(kind::MIN_KEY, name),
            Bson::MaxKey => self.head(kind::MAX_KEY, name),
            // Taken above: a string the engine's `Text` did not claim, and numbers.
            Bson::String(s) => {
                self.head(kind::STRING, name);
                self.string(s.as_bytes());
            }
            Bson::Double(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Decimal128(_) => {}
        }
    }

    fn members(&mut self, doc: &Document, mode: Mode) {
        for (name, v) in doc {
            let name = self.text.name_bytes(name);
            self.value(v, Some(&name), mode);
        }
        self.int(0);
    }

    /// A value given by its type byte and payload.
    fn raw(&mut self, kind: u8, payload: &[u8], name: Option<&[u8]>, mode: Mode) {
        self.head(kind, name);
        match kind {
            kind::INT => self.long(split(payload).map_or(0, |(n, _)| i32::from_le_bytes(n).into())),
            kind::LONG => self.long(split(payload).map_or(0, |(n, _)| i64::from_le_bytes(n))),
            kind::DOUBLE => {
                self.long(split(payload).map_or(0, |(n, _)| whole_double(f64::from_le_bytes(n))));
            }
            kind::DECIMAL => self.long(split(payload).map_or(0, |(n, _)| whole_decimal(n))),
            kind::DOCUMENT | kind::ARRAY => self.raw_members(payload),
            kind::SCOPED_CODE => {
                // The whole length, then the code as a string, then the scope.
                if let Some((code, scope)) = payload.get(4..).and_then(split_string) {
                    self.terminated(code);
                    self.raw_members(scope);
                }
            }
            kind::POINTER => match (mode, split_string(payload)) {
                (Mode::Rebuilt, Some((namespace, id))) => {
                    self.string(namespace.split(|b| *b == 0).next().unwrap_or_default());
                    self.md5.update(id);
                }
                _ => self.md5.update(payload),
            },
            _ => self.md5.update(payload),
        }
    }

    /// The members of a BSON document given by its bytes; a scope, so nothing in it is collated.
    /// They end where the bytes stop being BSON.
    fn raw_members(&mut self, doc: &[u8]) {
        let mut rest = doc.get(4..).unwrap_or_default();
        let mode = Mode::Stored { collate: false };
        while let Some((member, next)) = split_member(rest) {
            self.raw(member.kind, member.payload, Some(member.name), mode);
            rest = next;
        }
        self.int(0);
    }
}

/// The payload of a DBPointer. The crate gives no access to its parts, so it is cut out of a
/// written `{"": pointer}`: after the length, the type byte and the empty name, before the end.
fn pointer_payload(v: &Bson) -> Vec<u8> {
    let mut doc = Document::new();
    doc.insert("", v.clone());
    match crate::bsondoc::to_vec(&doc) {
        Ok(bytes) => bytes.get(6..bytes.len() - 1).unwrap_or_default().to_vec(),
        // A write to memory fails only for a value that no BSON document can hold.
        Err(_) => Vec::new(),
    }
}

fn split<const N: usize>(bytes: &[u8]) -> Option<([u8; N], &[u8])> {
    let (first, rest) = bytes.split_first_chunk::<N>()?;
    Some((*first, rest))
}

fn read_len(bytes: &[u8]) -> Option<usize> {
    let (len, _) = split(bytes)?;
    usize::try_from(i32::from_le_bytes(len)).ok()
}

/// A BSON string without its length and final zero byte, and what follows it.
fn split_string(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let len = read_len(bytes)?;
    let (s, rest) = bytes.get(4..)?.split_at_checked(len)?;
    Some((s.split_last()?.1, rest))
}

struct Member<'a> {
    kind: u8,
    name: &'a [u8],
    payload: &'a [u8],
}

/// A document's next member, and what follows it.
fn split_member(bytes: &[u8]) -> Option<(Member<'_>, &[u8])> {
    let (kind, rest) = bytes.split_first()?;
    if *kind == 0 {
        return None;
    }
    let name_len = zero_at(rest)?;
    let (name, rest) = (&rest[..name_len], &rest[name_len + 1..]);
    let len = match *kind {
        kind::MIN_KEY | kind::UNDEFINED | kind::NULL | kind::MAX_KEY => 0,
        kind::BOOL => 1,
        kind::INT => 4,
        kind::DOUBLE | kind::DATE | kind::TIMESTAMP | kind::LONG => 8,
        kind::OBJECT_ID => 12,
        kind::DECIMAL => 16,
        kind::STRING | kind::SYMBOL | kind::CODE => read_len(rest)?.checked_add(4)?,
        kind::BINARY => read_len(rest)?.checked_add(5)?,
        kind::POINTER => read_len(rest)?.checked_add(16)?,
        kind::DOCUMENT | kind::ARRAY | kind::SCOPED_CODE => read_len(rest)?,
        kind::REGEX => {
            let pattern = zero_at(rest)? + 1;
            pattern + zero_at(&rest[pattern..])? + 1
        }
        _ => return None,
    };
    let (payload, rest) = rest.split_at_checked(len)?;
    let kind = *kind;
    Some((
        Member {
            kind,
            name,
            payload,
        },
        rest,
    ))
}

fn zero_at(bytes: &[u8]) -> Option<usize> {
    bytes.iter().position(|b| *b == 0)
}

/// A double without its fraction, held to the range of a long. NaN is 0. Exactly 2^63 is the
/// smallest long, though every larger double is the largest.
fn whole_double(n: f64) -> i64 {
    const TWO_TO_63: f64 = 9_223_372_036_854_775_808.0;
    if n == TWO_TO_63 {
        i64::MIN
    } else {
        n as i64
    }
}

/// A decimal (IEEE 754 decimal128, binary integer significand, little-endian) rounded to the
/// nearest integer, a tie to the even one, and held to the range of a long. NaN is 0.
fn whole_decimal(bytes: [u8; 16]) -> i64 {
    const MAX_COEFFICIENT: u128 = 10u128.pow(34) - 1;
    const EXPONENT_BIAS: i32 = 6176;

    let bits = u128::from_le_bytes(bytes);
    let negative = bits >> 127 == 1;
    let limit = if negative { i64::MIN } else { i64::MAX };
    match (bits >> 122) & 0x1F {
        0x1F => return 0,
        0x1E => return limit,
        // The second form holds only coefficients that are too large, which count as zero.
        0x18.. => return 0,
        _ => {}
    }
    let coefficient = bits & ((1 << 113) - 1);
    if coefficient == 0 || coefficient > MAX_COEFFICIENT {
        return 0;
    }
    let exponent = ((bits >> 113) & 0x3FFF) as i32 - EXPONENT_BIAS;
    let scale = 10u128.checked_pow(exponent.unsigned_abs());
    let whole = if exponent >= 0 {
        scale.and_then(|scale| coefficient.checked_mul(scale))
    } else {
        // A divisor beyond the range leaves less than a half.
        Some(scale.map_or(0, |scale| {
            let (whole, rest) = (coefficient / scale, coefficient % scale);
            let half = scale / 2;
            whole + u128::from(rest > half || (rest == half && whole % 2 == 1))
        }))
    };
    match whole.and_then(|whole| i128::try_from(whole).ok()) {
        Some(whole) => i64::try_from(if negative { -whole } else { whole }).unwrap_or(limit),
        None => limit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{doc, Decimal128, JavaScriptCodeWithScope};

    /// Holds a binary of subtype 0x80 as a raw value (type byte first), and collates to "K" + text.
    struct Held;

    impl Text for Held {
        fn raw_value<'a>(&self, v: &'a Bson) -> Option<(u8, &'a [u8])> {
            match v {
                Bson::Binary(b) if u8::from(b.subtype) == 0x80 => b
                    .bytes
                    .split_first()
                    .map(|(kind, payload)| (*kind, payload)),
                _ => None,
            }
        }
        fn collate(&self, s: &[u8]) -> Option<Vec<u8>> {
            Some([b"K", s].concat())
        }
    }

    fn held(kind: u8, payload: &[u8]) -> Bson {
        Bson::Binary(bson::Binary {
            subtype: BinarySubtype::UserDefined(0x80),
            bytes: [&[kind], payload].concat(),
        })
    }

    fn payload(v: impl Into<Bson>) -> Vec<u8> {
        let bytes = bson::to_vec(&doc! {"": v.into()}).unwrap();
        bytes[6..bytes.len() - 1].to_vec()
    }

    fn dec(s: &str) -> Option<i64> {
        whole_number(&Bson::Decimal128(s.parse::<Decimal128>().unwrap()))
    }

    #[test]
    fn worked_examples() {
        let scoped = JavaScriptCodeWithScope {
            code: "a\0b".into(),
            scope: doc! {"q": null},
        };
        for (v, want) in [
            (Bson::Null, 2338878944348059895),
            ("a".into(), 2780795045148116090),
            (1.5.into(), 5902408780260971510),
            (Bson::Decimal128("1.5".parse().unwrap()), 848411777775835583),
            (doc! {"a": 1}.into(), -8705610352600103477),
            (vec![1].into(), 2057342063119257436),
            (scoped.into(), 2680561511127526607),
        ] {
            assert_eq!(index_number(Some(&v), &Plain), want, "{v}");
            assert_eq!(operator_number(Some(&v), &Plain), want, "{v}");
        }
        assert_eq!(index_number(None, &Plain), 2338878944348059895);
        assert_eq!(operator_number(None, &Plain), 2338878944348059895);
    }

    #[test]
    fn doubles() {
        for (n, want) in [
            (-1.9, -1),
            (-0.5, 0),
            (f64::NAN, 0),
            (f64::INFINITY, i64::MAX),
            (f64::NEG_INFINITY, i64::MIN),
            (2f64.powi(63), i64::MIN),
            (2f64.powi(63).next_up(), i64::MAX),
            (2f64.powi(63).next_down(), 9223372036854774784),
            (-(2f64.powi(63)), i64::MIN),
        ] {
            assert_eq!(whole_number(&Bson::Double(n)), Some(want), "{n}");
        }
        assert_eq!(whole_number(&Bson::Null), None);
    }

    #[test]
    fn decimals() {
        for (s, want) in [
            ("0.5", 0),
            ("0.51", 1),
            ("1.5", 2),
            ("2.5", 2),
            ("-2.5", -2),
            ("0.9999999999999999999999999999999999", 1),
            ("9999999999999999999999999999999999E-35", 0),
            ("9223372036854775806.5", i64::MAX - 1),
            ("9223372036854775808", i64::MAX),
            ("-9223372036854775808", i64::MIN),
            ("-1E+6000", i64::MIN),
            ("0E+6000", 0),
            ("1E-6000", 0),
            ("NaN", 0),
            ("Infinity", i64::MAX),
            ("-Infinity", i64::MIN),
        ] {
            assert_eq!(dec(s), Some(want), "{s}");
        }
        // The second form, and a coefficient of 10^34.
        assert_eq!(whole_decimal((0x6Cu128 << 120).to_le_bytes()), 0);
        let bits = (6176u128 << 113) | 10u128.pow(34);
        assert_eq!(whole_decimal(bits.to_le_bytes()), 0);
    }

    #[test]
    fn paths() {
        let doc = doc! {"a": {"b": [{"c": 1}], "0": 1}, "d": [1], "e": {"f": {"g": [1]}}, "": []};
        for (path, want) in [
            ("a.b", Some("a.b")),
            ("a.b.c", Some("a.b")),
            ("a.b.0", Some("a.b")),
            ("a.0", None),
            ("a.0.x", None),
            ("d", Some("d")),
            ("d.0", Some("d")),
            ("e.f", None),
            ("e.f.g", Some("e.f.g")),
            ("missing.b", None),
            ("", Some("")),
            ("a.", None),
        ] {
            assert_eq!(array_on_path(&doc, path).as_deref(), want, "{path}");
        }
    }

    #[test]
    fn raw_values_equal_plain_ones() {
        let scoped = JavaScriptCodeWithScope {
            code: "x".into(),
            scope: doc! {
                "a": 1, "b": 2i64, "c": 2.5, "d": Bson::Decimal128("2.5".parse().unwrap()),
                "e": "s", "f": [1, {"g": null}], "h": true, "i": bson::DateTime::from_millis(7),
                "j": bson::oid::ObjectId::from_bytes([1; 12]), "k": Bson::MinKey, "l": Bson::MaxKey,
                "m": Bson::Timestamp(bson::Timestamp { time: 1, increment: 2 }),
                "n": bson::Regex { pattern: "p".into(), options: "i".into() },
                "o": bson::Binary { subtype: BinarySubtype::BinaryOld, bytes: vec![1, 2] },
                "p": Bson::Symbol("s".into()), "q": Bson::JavaScriptCode("c".into()),
                "r": JavaScriptCodeWithScope { code: "y".into(), scope: doc! {"z": 1} },
                "s": Bson::Undefined, "t": 3,
            },
        };
        let plain = Bson::from(scoped);
        let raw = held(0x0F, &payload(plain.clone()));
        assert_eq!(
            index_number(Some(&raw), &Held),
            index_number(Some(&plain), &Plain)
        );
    }

    #[test]
    fn collation_reaches_strings_only() {
        let collated = |v: Bson| index_number(Some(&v), &Held);
        let plain = |v: Bson| index_number(Some(&v), &Plain);
        assert_eq!(collated("a".into()), plain("Ka".into()));
        assert_eq!(
            collated(doc! {"a": ["b"]}.into()),
            plain(doc! {"a": ["Kb"]}.into())
        );
        for v in [
            Bson::JavaScriptCode("a".into()),
            JavaScriptCodeWithScope {
                code: "a".into(),
                scope: doc! {"s": "a"},
            }
            .into(),
        ] {
            assert_eq!(collated(v.clone()), plain(v));
        }
        let v = Bson::from("a");
        assert_eq!(
            operator_number(Some(&v), &Held),
            operator_number(Some(&v), &Plain)
        );
    }

    #[test]
    fn operator_cuts_pointers_outside_documents() {
        let pointer = |s: &[u8]| {
            let len = (s.len() as i32 + 1).to_le_bytes();
            held(0x0C, &[&len[..], s, &[0], &[1; 12]].concat())
        };
        let op = |v: Bson| operator_number(Some(&v), &Held);
        let (whole, cut) = (pointer(b"a\0b"), pointer(b"a"));
        assert_eq!(op(whole.clone()), op(cut.clone()));
        let nested = |v: &Bson| Bson::Array(vec![Bson::Array(vec![v.clone()])]);
        assert_eq!(op(nested(&whole)), op(nested(&cut)));
        assert_ne!(
            op(doc! {"d": whole.clone()}.into()),
            op(doc! {"d": cut.clone()}.into())
        );
        assert_ne!(
            index_number(Some(&whole), &Held),
            index_number(Some(&cut), &Held)
        );
    }

    #[test]
    fn broken_payloads_do_not_panic() {
        let whole = payload(JavaScriptCodeWithScope {
            code: "x".into(),
            scope: doc! {"a": "s", "b": [1.5], "c": bson::Regex { pattern: "p".into(), options: "i".into() }},
        });
        for kind in 0..=255 {
            for len in 0..=whole.len() {
                for fill in [0x00, 0x7F, 0xFF] {
                    let mut bytes = whole.clone();
                    if let Some(b) = bytes.get_mut(len) {
                        *b = fill;
                    }
                    for v in [held(kind, &whole[..len]), held(kind, &bytes)] {
                        index_number(Some(&v), &Held);
                        operator_number(Some(&v), &Held);
                    }
                }
            }
        }
    }
}
