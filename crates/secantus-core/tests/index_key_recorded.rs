//! Every key in `cases.jsonl`, written from its values and read back to them, and damaged
//! copies of the keys, which must be refused or misread but never panic.
//!
//! Set `CASES` to use another file, `TIMING=1` to print the speed of writing simple keys.

mod recorded;

use bson::oid::ObjectId;
use bson::spec::BinarySubtype;
use bson::{Array, Binary, Bson, Document, JavaScriptCodeWithScope, Regex};
use recorded::{from_json, parse_json};
use secantus_core::index_key::*;
use serde_json::Value as Json;
use std::collections::BTreeMap;

/// The one field of a document that stands for a string that is not UTF-8.
const RAW: &str = "\u{1}raw";

struct Engine {
    /// What the strings of this case become in its collated index, in the order they are met.
    /// `None` where the index is not collated.
    collated: Option<Vec<(Vec<u8>, Vec<u8>)>>,
}

impl Text for Engine {
    fn string_bytes<'a>(&self, v: &'a Bson) -> Option<&'a [u8]> {
        match v {
            Bson::String(s) => Some(s.as_bytes()),
            Bson::Document(d) => d.get_binary_generic(RAW).ok().map(|b| &b[..]),
            _ => None,
        }
    }

    fn string_value(&self, bytes: Vec<u8>) -> Bson {
        match String::from_utf8(bytes) {
            Ok(s) => Bson::String(s),
            Err(e) => {
                let raw = Binary {
                    subtype: BinarySubtype::Generic,
                    bytes: e.into_bytes(),
                };
                let mut doc = Document::new();
                doc.insert(RAW, raw);
                Bson::Document(doc)
            }
        }
    }

    fn collate(&self, text: &[u8]) -> Option<Vec<u8>> {
        let pairs = self.collated.as_ref()?;
        let found = pairs.iter().find(|(from, _)| from == text);
        Some(found.expect("a comparison string was recorded").1.clone())
    }
}

type Skip = &'static str;

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

/// Reads BSON where the `bson` crate would refuse or change it.
struct Payload<'a>(&'a [u8]);

impl<'a> Payload<'a> {
    fn take(&mut self, n: usize) -> &'a [u8] {
        let (taken, rest) = self.0.split_at(n);
        self.0 = rest;
        taken
    }

    fn len(&mut self) -> usize {
        i32::from_le_bytes(self.take(4).try_into().unwrap()) as usize
    }

    fn name(&mut self) -> Result<String, Skip> {
        let n = self.0.iter().position(|b| *b == 0).unwrap();
        let name = self.take(n + 1)[..n].to_vec();
        String::from_utf8(name).map_err(|_| "a name or regex is not UTF-8")
    }

    fn text(&mut self) -> &'a [u8] {
        let n = self.len();
        &self.take(n)[..n - 1]
    }

    fn elements(&mut self) -> Result<Vec<(String, Bson)>, Skip> {
        self.len();
        let mut all = Vec::new();
        loop {
            let kind = self.take(1)[0];
            if kind == 0 {
                return Ok(all);
            }
            all.push((self.name()?, self.value(kind)?));
        }
    }

    fn document(&mut self) -> Result<Document, Skip> {
        let all = self.elements()?;
        let count = all.len();
        let doc: Document = all.into_iter().collect();
        if doc.len() < count {
            return Err("a document has a repeated name, which `bson` cannot hold");
        }
        Ok(doc)
    }

    fn value(&mut self, kind: u8) -> Result<Bson, Skip> {
        let utf8 =
            |b: &[u8]| String::from_utf8(b.to_vec()).map_err(|_| "code or symbol is not UTF-8");
        Ok(match kind {
            0x02 => Engine { collated: None }.string_value(self.text().to_vec()),
            0x03 => Bson::Document(self.document()?),
            0x04 => {
                let items: Array = self.elements()?.into_iter().map(|(_, v)| v).collect();
                Bson::Array(items)
            }
            0x05 => {
                let n = self.len();
                let subtype = BinarySubtype::from(self.take(1)[0]);
                let mut bytes = self.take(n);
                if subtype == BinarySubtype::BinaryOld {
                    if n < 4 || bytes[..4] != (n as u32 - 4).to_le_bytes() {
                        return Err("old binary without inner length, which `bson` cannot hold");
                    }
                    bytes = &bytes[4..];
                }
                let bytes = bytes.to_vec();
                Bson::Binary(Binary { subtype, bytes })
            }
            0x0b => Bson::RegularExpression(Regex {
                pattern: self.name()?,
                options: self.name()?,
            }),
            0x0d => Bson::JavaScriptCode(utf8(self.text())?),
            0x0e => Bson::Symbol(utf8(self.text())?),
            0x0f => {
                self.len();
                let code = utf8(self.text())?;
                let scope = self.document()?;
                Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope { code, scope })
            }
            0x07 => Bson::ObjectId(ObjectId::from_bytes(self.take(12).try_into().unwrap())),
            // The rest are of fixed size (or a pointer) and safe with `bson` itself.
            _ => {
                let n = match kind {
                    0x06 | 0x0a | 0x7f | 0xff => 0,
                    0x08 => 1,
                    0x10 => 4,
                    0x01 | 0x09 | 0x11 | 0x12 => 8,
                    0x13 => 16,
                    0x0c => 4 + u32::from_le_bytes(self.0[..4].try_into().unwrap()) as usize + 12,
                    _ => panic!("type {kind:#x}"),
                };
                let mut raw = (n as i32 + 7).to_le_bytes().to_vec();
                raw.extend([kind, 0]);
                raw.extend(self.take(n));
                raw.push(0);
                let mut doc = Document::from_reader(&raw[..]).unwrap();
                doc.remove("").unwrap()
            }
        })
    }
}

/// A `[type, hex payload]` pair.
fn from_payload(pair: &Json) -> Result<Bson, Skip> {
    let raw = unhex(pair[1].as_str().unwrap());
    let mut payload = Payload(&raw);
    let v = payload.value(pair[0].as_u64().unwrap() as u8)?;
    assert!(payload.0.is_empty());
    Ok(v)
}

/// All strings in a value, in order.
fn strings(v: &Bson, out: &mut Vec<Vec<u8>>) {
    let plain = Engine { collated: None };
    if let Some(s) = plain.string_bytes(v) {
        return out.push(s.to_vec());
    }
    match v {
        Bson::Array(items) => items.iter().for_each(|v| strings(v, out)),
        Bson::Document(d) => d.values().for_each(|v| strings(v, out)),
        Bson::JavaScriptCodeWithScope(c) => c.scope.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

/// What a key can give back of a value: SPEC 13.6.
fn readable(v: &Bson) -> Bson {
    match v {
        Bson::Double(d) if d.is_nan() => Bson::Double(f64::NAN),
        Bson::Decimal128(d) => {
            let raw = u128::from_le_bytes(d.bytes());
            let (sign, top) = (raw >> 127 << 127, raw >> 122 & 0x1f);
            let long_form = raw >> 125 & 3 == 3;
            let digits = raw & ((1 << 113) - 1);
            let raw = if top == 0x1f {
                0x7c << 120
            } else if top == 0x1e {
                raw
            } else if long_form {
                sign | (raw >> 111 & 0x3fff) << 113
            } else if digits >= 10u128.pow(34) {
                raw - digits
            } else {
                raw
            };
            Bson::Decimal128(bson::Decimal128::from_bytes(raw.to_le_bytes()))
        }
        Bson::Array(items) => Bson::Array(items.iter().map(readable).collect()),
        Bson::Document(d) => {
            Bson::Document(d.iter().map(|(k, v)| (k.clone(), readable(v))).collect())
        }
        Bson::JavaScriptCodeWithScope(c) => {
            let fields = c.scope.iter().map(|(k, v)| (k.clone(), readable(v)));
            Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
                code: c.code.clone(),
                scope: fields.collect(),
            })
        }
        Bson::DbPointer(_) => {
            let mut doc = Document::new();
            doc.insert("", v.clone());
            let raw = bson::to_vec(&doc).unwrap();
            let end = raw.len() - 14;
            let namespace = raw[10..end].split(|b| *b == 0).next().unwrap();
            let mut kept = (namespace.len() as u32 + 1).to_le_bytes().to_vec();
            kept.extend(namespace);
            kept.push(0);
            kept.extend(&raw[end + 1..end + 13]);
            Payload(&kept).value(0x0c).unwrap()
        }
        _ => v.clone(),
    }
}

/// With the types and signs that `==` between values does not look at.
fn same(a: &[Bson], b: &[Bson]) -> bool {
    a == b && format!("{a:?}") == format!("{b:?}")
        || a.iter().chain(b).any(|v| format!("{v:?}").contains("NaN"))
            && format!("{a:?}") == format!("{b:?}")
}

struct Case {
    id: String,
    version: KeyVersion,
    dirs: Directions,
    key: Vec<u8>,
    value: Vec<u8>,
    raw: Json,
}

fn cases() -> impl Iterator<Item = Case> {
    let here = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/mongod_recorded/index_keys.jsonl"
    )
    .to_string();
    let all = std::fs::read_to_string(std::env::var("CASES").unwrap_or(here)).unwrap();
    let lines: Vec<String> = all.lines().map(str::to_string).collect();
    lines.into_iter().map(|line| {
        let raw = parse_json(&line);
        let index = raw["index"].as_object().unwrap();
        let mut dirs: Vec<i32> = index.values().map(|d| d.as_i64().unwrap() as i32).collect();
        // Every field of a resume token is ascending, and there are more than the one named.
        if index.contains_key("resumeToken") {
            dirs.clear();
        }
        Case {
            id: raw["id"].as_str().unwrap().into(),
            version: match raw["version"].as_u64().unwrap() {
                1 => KeyVersion::One,
                2 => KeyVersion::Two,
                other => panic!("version {other}"),
            },
            dirs: Directions::new(&dirs),
            key: unhex(raw["key"].as_str().unwrap()),
            value: unhex(raw["value"].as_str().unwrap()),
            raw,
        }
    })
}

impl Case {
    fn values(&self, exact: &str, json: &str) -> Result<Vec<Bson>, Skip> {
        match self.raw.get(exact) {
            Some(pairs) => pairs.as_array().unwrap().iter().map(from_payload).collect(),
            None => Ok((self.raw[json].as_array().unwrap().iter())
                .map(from_json)
                .collect()),
        }
    }

    /// The engine for writing, and the values that reading gives in a collated index.
    fn engine(&self, values: &[Bson]) -> Result<(Engine, Option<Vec<Bson>>), Skip> {
        let Some(computed) = self.raw.get("computed") else {
            return Ok((Engine { collated: None }, None));
        };
        let pairs = computed.as_array().unwrap();
        let computed: Vec<Bson> = pairs.iter().map(from_payload).collect::<Result<_, _>>()?;
        let (mut from, mut to) = (Vec::new(), Vec::new());
        values.iter().for_each(|v| strings(v, &mut from));
        computed.iter().for_each(|v| strings(v, &mut to));
        assert_eq!(from.len(), to.len(), "{}", self.id);
        let collated = Some(from.into_iter().zip(to).collect());
        Ok((Engine { collated }, Some(computed)))
    }

    /// Write and read the case; what is wrong with it, if anything.
    fn check(&self) -> Result<Result<(), String>, Skip> {
        let values = self.values("bson", "values")?;
        let (engine, computed) = self.engine(&values)?;
        let mut w = KeyWriter::new(self.version, self.dirs);
        for v in &values {
            if let Err(e) = w.field(v, &engine) {
                return Ok(Err(format!("write: {e}")));
            }
        }
        let is_id = self.raw["index"].get("_id").is_some();
        let is_table = self.raw["index"].get("clustered").is_some();
        let number = self.raw["recordId"].as_i64();
        let clustered = self
            .raw
            .get("clusteredBson")
            .map(from_payload)
            .transpose()?;

        let mut stored_id = 0;
        let (key, note) = if is_table {
            let fields = w.fields().to_vec();
            // The note is not stored with these; take the one written to read them back.
            (fields, w.finish(Edge::Exact).1)
        } else if let Some(id) = &clustered {
            let mut inner = KeyWriter::new(KeyVersion::Two, Directions::ASCENDING);
            inner.field(id, &engine).unwrap();
            w.finish_with_bytes(inner.fields()).unwrap()
        } else if let (Some(number), false) = (number, is_id) {
            w.finish_with_number(number).unwrap()
        } else {
            if is_id {
                let (id, len) = read_number_id(&self.value).unwrap();
                assert_eq!(Some(id), number, "{}", self.id);
                stored_id = len;
            }
            w.finish(Edge::Exact)
        };
        let stored = if is_table {
            &note
        } else {
            &self.value[stored_id..]
        };
        if key != self.key || note != stored {
            return Ok(Err(format!("wrote {key:02x?} {note:02x?}")));
        }
        assert_eq!(note_len(stored), Ok(stored.len()));

        let fields = if is_table {
            &self.key[..]
        } else {
            let len = fields_len(&self.key, self.version, self.dirs).unwrap();
            let (fields, id) = self.key.split_at(len);
            if clustered.is_some() {
                assert_eq!(split_bytes_id(&self.key).unwrap().0, fields, "{}", self.id);
            } else if !id.is_empty() {
                let split = split_number_id(&self.key).unwrap();
                assert_eq!(split, (fields, number.unwrap()), "{}", self.id);
            }
            fields
        };
        let plain = Engine { collated: None };
        let expected: Vec<Bson> = (computed.as_ref().unwrap_or(&values).iter())
            .map(readable)
            .collect();
        Ok(
            match read_fields(fields, self.version, self.dirs, stored, &plain) {
                Ok(back) if same(&back, &expected) => Ok(()),
                other => Err(format!("read {other:?}, not {expected:?}")),
            },
        )
    }
}

#[test]
fn recorded_keys_both_ways() {
    let (mut good, mut bad) = (0, Vec::new());
    let mut skipped: BTreeMap<Skip, Vec<String>> = BTreeMap::new();
    let mut total = 0;
    for case in cases() {
        total += 1;
        match case.check() {
            Ok(Ok(())) => good += 1,
            Ok(Err(why)) => bad.push(format!("{}: {why:.600}", case.id)),
            Err(why) => skipped.entry(why).or_default().push(case.id),
        }
    }
    println!(
        "{total} cases: {good} written and read, {} wrong",
        bad.len()
    );
    for (why, ids) in &skipped {
        println!("skipped {}: {why}: {ids:?}", ids.len());
    }
    let sample = bad[..bad.len().min(20)].join("\n");
    assert!(bad.is_empty(), "{} wrong, such as\n{sample}", bad.len());
    let skips: usize = skipped.values().map(Vec::len).sum();
    assert_eq!((good, skips), (total, 0));
}

#[test]
fn damaged_keys_never_panic() {
    let engine = Engine { collated: None };
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below as u64) as usize
    };
    let mut read = 0;
    for case in cases() {
        let mut attempt = |key: &[u8], note: &[u8]| {
            let _ = split_number_id(key);
            let _ = split_bytes_id(key);
            let _ = read_number_id(key);
            let _ = note_len(key);
            for dirs in [case.dirs, Directions::new(&[-1, 1, -1])] {
                for version in [KeyVersion::One, KeyVersion::Two] {
                    let len = fields_len(key, version, dirs).unwrap_or(key.len());
                    let fields = read_fields(&key[..len], version, dirs, note, &engine);
                    let Ok(fields) = fields else { continue };
                    read += 1;
                    // What was read is a value like any other: it can be written.
                    let mut w = KeyWriter::new(version, dirs);
                    for v in &fields {
                        w.field(v, &engine).unwrap();
                    }
                    w.finish(Edge::Exact);
                }
            }
        };
        let rounds = if case.key.len() > 5_000 { 2 } else { 12 };
        for _ in 0..rounds {
            attempt(&case.key[..random(case.key.len() + 1)], &case.value);
            attempt(&case.key, &case.value[..random(case.value.len() + 1)]);
            let mut key = case.key.clone();
            for _ in 0..=random(3) {
                let at = random(key.len());
                key[at] = if random(2) == 0 {
                    random(256) as u8
                } else {
                    key[at] ^ 1 << random(8)
                };
            }
            attempt(&key, &case.value);
            let mut note = case.value.clone();
            if !note.is_empty() {
                let at = random(note.len());
                note[at] = random(256) as u8;
            }
            attempt(&case.key, &note);
        }
    }
    println!("{read} damaged keys still read as some value");
}
